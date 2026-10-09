use super::{
    session::{active, Chunk},
    ModelHttpRequest, ModelHttpResponse, ModelIoSession, RecordedHttpError, ReplayError,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use rig::{
    http_client::{
        Error, HttpClientExt, LazyBody, MultipartForm, Request, ReqwestClient, Response,
        Result as HttpResult, StreamingResponse,
    },
    wasm_compat::WasmCompatSend,
};
use serde_json::json;
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

#[derive(Clone, Debug, Default)]
pub(crate) struct ModelHttpClient {
    inner: ReqwestClient,
}

fn replay_error(error: ReplayError) -> Error {
    Error::Instance(Box::new(error))
}
fn encode_error(session: &ModelIoSession, error: &Error) -> Option<RecordedHttpError> {
    let value = match error {
        Error::InvalidStatusCode(status) => RecordedHttpError {
            category: "status".into(),
            status: Some(status.as_u16()),
            body: None,
        },
        Error::InvalidStatusCodeWithMessage(status, body) => RecordedHttpError {
            category: "status".into(),
            status: Some(status.as_u16()),
            body: Some(body.clone()),
        },
        Error::StreamEnded => RecordedHttpError {
            category: "stream-ended".into(),
            status: None,
            body: None,
        },
        Error::NoHeaders => RecordedHttpError {
            category: "no-headers".into(),
            status: None,
            body: None,
        },
        _ => {
            session.invalidate("unsupported-http-error");
            return None;
        }
    };
    if let Err(error) = super::contract::validate_error(&value) {
        session.invalidate(error.code);
        return None;
    }
    Some(value)
}
fn decode_error(error: RecordedHttpError) -> HttpResult<Error> {
    super::contract::validate_error(&error).map_err(replay_error)?;
    Ok(match error.category.as_str() {
        "status" => {
            let status = http::StatusCode::from_u16(error.status.expect("validated status"))
                .map_err(|_| replay_error(ReplayError::new("invalid_case", "http-status")))?;
            match error.body {
                Some(body) => Error::InvalidStatusCodeWithMessage(status, body),
                None => Error::InvalidStatusCode(status),
            }
        }
        "stream-ended" => Error::StreamEnded,
        "no-headers" => Error::NoHeaders,
        _ => unreachable!("validated category"),
    })
}

struct Observation {
    session: ModelIoSession,
    id: String,
    closed: bool,
}
impl Observation {
    fn begin(session: ModelIoSession, request: &ModelHttpRequest) -> Self {
        let id = session.capture_begin(request);
        Self {
            session,
            id,
            closed: false,
        }
    }
    fn event(&self, event: &str, data: serde_json::Value) {
        self.session.record(
            "event.deliver",
            &self.id,
            json!({"event":event,"data":data}),
        );
    }
    fn close(&mut self) {
        self.closed = true;
        self.session.close_capture(&self.id);
    }
    fn reject(&mut self, error: &Error) {
        if let Some(error) = encode_error(&self.session, error) {
            self.session.record(
                "request.reject",
                &self.id,
                serde_json::to_value(error).expect("HTTP error"),
            );
        }
        self.close();
    }
    fn response<B>(&self, response: &Response<B>) {
        let content_type = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        self.session.record(
            "request.resolve",
            &self.id,
            json!({"output":ModelHttpResponse { status:response.status().as_u16(), content_type }}),
        );
    }
    fn chunk(&self, bytes: &Bytes) {
        self.event("model.http.chunk", json!({"base64":STANDARD.encode(bytes)}));
    }
}
impl Drop for Observation {
    fn drop(&mut self) {
        if !self.closed {
            self.event("model.http.abandoned", json!({}));
            self.close();
        }
    }
}
struct ObservedStream {
    inner: rig::http_client::sse::BoxedStream,
    observation: Observation,
}
impl Stream for ObservedStream {
    type Item = HttpResult<Bytes>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let result = self.inner.as_mut().poll_next(cx);
        match &result {
            Poll::Ready(Some(Ok(bytes))) => self.observation.chunk(bytes),
            Poll::Ready(Some(Err(error))) => {
                if let Some(error) = encode_error(&self.observation.session, error) {
                    self.observation.event(
                        "model.http.error",
                        serde_json::to_value(error).expect("HTTP error"),
                    );
                }
                self.observation.close();
            }
            Poll::Ready(None) => {
                if !self.observation.closed {
                    self.observation.event("model.http.end", json!({}));
                    self.observation.close();
                }
            }
            Poll::Pending => {}
        }
        result
    }
}

fn input(request: &Request<Bytes>, streaming: bool) -> Result<ModelHttpRequest, ReplayError> {
    if request.uri().query().is_some() {
        return Err(ReplayError::new("unsupported", "model-http-query"));
    }
    let body = std::str::from_utf8(request.body())
        .map_err(|_| ReplayError::new("unsupported", "model-request-body"))?
        .to_owned();
    Ok(ModelHttpRequest {
        method: request.method().to_string(),
        path: request.uri().path().to_owned(),
        streaming,
        body,
    })
}
async fn scripted(
    session: ModelIoSession,
    request: ModelHttpRequest,
) -> HttpResult<StreamingResponse> {
    let reply = session.begin_replay(&request).map_err(replay_error)?;
    let response = reply
        .response
        .await
        .map_err(|_| replay_error(ReplayError::new("runner_failed", "http-scheduler-closed")))?
        .map_err(|error| decode_error(error).unwrap_or_else(|error| error))?;
    let mut builder = Response::builder().status(response.status);
    if let Some(content_type) = response.content_type {
        builder = builder.header(http::header::CONTENT_TYPE, content_type);
    }
    let body: rig::http_client::sse::BoxedStream = Box::pin(futures::stream::unfold(
        reply.chunks,
        |mut chunks| async move {
            match chunks.recv().await {
                Some(Chunk::Bytes(bytes)) => Some((Ok(bytes), chunks)),
                Some(Chunk::Error(error)) => Some((
                    Err(decode_error(error).unwrap_or_else(|error| error)),
                    chunks,
                )),
                Some(Chunk::End) => None,
                None => None,
            }
        },
    ));
    builder.body(body).map_err(Error::Protocol)
}

impl HttpClientExt for ModelHttpClient {
    fn send<T, U>(
        &self,
        request: Request<T>,
    ) -> impl Future<Output = HttpResult<Response<LazyBody<U>>>> + WasmCompatSend + 'static
    where
        T: Into<Bytes> + WasmCompatSend,
        U: From<Bytes> + WasmCompatSend + 'static,
    {
        let (parts, body) = request.into_parts();
        let request = Request::from_parts(parts, body.into());
        let inner = self.inner.clone();
        let session = active();
        async move {
            let Some(session) = session else {
                return inner.send(request).await;
            };
            let request_input = match input(&request, false) {
                Ok(input) => input,
                Err(error) => {
                    if session.replaying() {
                        return Err(replay_error(error));
                    }
                    session.invalidate(error.code);
                    return inner.send(request).await;
                }
            };
            if session.replaying() {
                let response = scripted(session, request_input).await?;
                let (parts, mut chunks) = response.into_parts();
                let body: LazyBody<U> = Box::pin(async move {
                    let mut bytes = Vec::new();
                    while let Some(chunk) = chunks.next().await {
                        bytes.extend(chunk?);
                    }
                    Ok(U::from(Bytes::from(bytes)))
                });
                return Ok(Response::from_parts(parts, body));
            }
            let mut observation = Observation::begin(session, &request_input);
            let response = match inner.send::<_, Bytes>(request).await {
                Ok(response) => response,
                Err(error) => {
                    observation.reject(&error);
                    return Err(error);
                }
            };
            observation.response(&response);
            let (parts, body) = response.into_parts();
            let body: LazyBody<U> = Box::pin(async move {
                match body.await {
                    Ok(bytes) => {
                        observation.chunk(&bytes);
                        observation.event("model.http.end", json!({}));
                        observation.close();
                        Ok(U::from(bytes))
                    }
                    Err(error) => {
                        if let Some(encoded) = encode_error(&observation.session, &error) {
                            observation.event(
                                "model.http.error",
                                serde_json::to_value(encoded).expect("HTTP error"),
                            );
                        }
                        observation.close();
                        Err(error)
                    }
                }
            });
            Ok(Response::from_parts(parts, body))
        }
    }
    fn send_multipart<U>(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = HttpResult<Response<LazyBody<U>>>> + WasmCompatSend + 'static
    where
        U: From<Bytes> + WasmCompatSend + 'static,
    {
        let inner = self.inner.clone();
        let session = active();
        async move {
            if let Some(session) = session {
                if session.replaying() {
                    return Err(replay_error(ReplayError::new(
                        "unsupported",
                        "model-multipart",
                    )));
                }
                session.invalidate("model-multipart");
            }
            inner.send_multipart(request).await
        }
    }
    fn send_streaming<T>(
        &self,
        request: Request<T>,
    ) -> impl Future<Output = HttpResult<StreamingResponse>> + WasmCompatSend
    where
        T: Into<Bytes> + WasmCompatSend,
    {
        let (parts, body) = request.into_parts();
        let request = Request::from_parts(parts, body.into());
        let inner = self.inner.clone();
        let session = active();
        async move {
            let Some(session) = session else {
                return inner.send_streaming(request).await;
            };
            let request_input = match input(&request, true) {
                Ok(input) => input,
                Err(error) => {
                    if session.replaying() {
                        return Err(replay_error(error));
                    }
                    session.invalidate(error.code);
                    return inner.send_streaming(request).await;
                }
            };
            if session.replaying() {
                return scripted(session, request_input).await;
            }
            let mut observation = Observation::begin(session, &request_input);
            let response = match inner.send_streaming(request).await {
                Ok(response) => response,
                Err(error) => {
                    observation.reject(&error);
                    return Err(error);
                }
            };
            observation.response(&response);
            let (parts, inner) = response.into_parts();
            let body: rig::http_client::sse::BoxedStream =
                Box::pin(ObservedStream { inner, observation });
            Ok(Response::from_parts(parts, body))
        }
    }
}
