//! Scripted transport fixtures. Rig owns decoding, accumulation and agent turns.
#![allow(dead_code)]
use futures::{stream::BoxStream, StreamExt};
use rig::{
    completion::{CompletionRequest, CompletionResponse, Usage},
    driver::{Exchange, Opened, Opening, Transport},
    error::ProviderError,
    message::{AssistantContent, Origin},
    operation::Finish,
    test_utils::{MockFrame, MockScript, MockStreamEvent},
    wire::Mode,
};
use std::marker::PhantomData;

pub use async_trait::async_trait as fixture_backend;

pub fn encoded_body<W>(wire: &W, request: CompletionRequest) -> serde_json::Value
where
    W: rig::wire::Wire<Op = rig::operation::Completion, Payload = rig::wire::Encoded>,
{
    use rig::wire::Operation;
    let request = rig::operation::Completion::prepare(request, &wire.describe())
        .expect("valid provider request");
    let encoded = wire
        .encode(request, Mode::Unary)
        .expect("provider request encodes");
    let rig::wire::Body::Bytes(bytes) = encoded.request.into_body() else {
        panic!("expected JSON provider request");
    };
    serde_json::from_slice(&bytes).unwrap()
}

pub fn responses_body(request: CompletionRequest) -> serde_json::Value {
    let model = rig::providers::openai::OpenAIConfig::new("test-key")
        .client()
        .responses("gpt-4.1");
    encoded_body(&model.wire, request)
}

#[fixture_backend]
pub trait FixtureBackend: Clone + Send + Sync + 'static {
    async fn completion(
        &self,
        model: &str,
        request: CompletionRequest,
    ) -> Result<FixtureCompletionResponse<FixtureResponse>, ProviderError>;
    async fn stream(
        &self,
        model: &str,
        request: CompletionRequest,
    ) -> Result<FixtureStreamResponse<FixtureResponse>, ProviderError>;
}

#[derive(Clone)]
struct FixtureTransport<T> {
    backend: T,
    model: String,
}
impl<T: FixtureBackend> Transport<MockScript> for FixtureTransport<T> {
    fn send(&self, request: CompletionRequest, exchange: Exchange) -> Opening<MockFrame> {
        let Self { backend, model } = self.clone();
        Opening::new(async move {
            match exchange.mode {
                Mode::Unary => {
                    let response = backend.completion(&model, request).await?;
                    let mut origin = Origin::new("mock.script", "fixture", model);
                    origin.response_id = response.message_id;
                    let response = CompletionResponse::new(
                        response.choice,
                        response.usage,
                        origin,
                        response.raw_response.raw,
                    );
                    Ok(Opened::new(futures::stream::iter([Ok(
                        MockFrame::Response(Box::new(response)),
                    )])))
                }
                Mode::Streaming => {
                    let response = backend.stream(&model, request).await?;
                    Ok(Opened::new(response.events.map(|event| {
                        event.map(|event| {
                            MockFrame::Event(match event {
                                FixtureStreamChoice::Message(text) => MockStreamEvent::Text(text),
                                FixtureStreamChoice::ToolCall(call) => MockStreamEvent::ToolCall {
                                    id: call.id,
                                    name: call.name,
                                    arguments: call.arguments,
                                    call_id: call.call_id,
                                },
                                FixtureStreamChoice::FinalResponse(response) => {
                                    MockStreamEvent::FinalResponse(Finish {
                                        usage: response.usage,
                                        ..Default::default()
                                    })
                                }
                            })
                        })
                    })))
                }
            }
        })
    }
}

pub fn fixture_model<T: FixtureBackend>(
    backend: T,
    model: &str,
) -> rig::DynModel<rig::operation::Completion> {
    rig::Model::new(
        MockScript::new("fixture").with_id(model),
        FixtureTransport {
            backend,
            model: model.into(),
        },
    )
    .erase()
}

macro_rules! fixture_model_backend {
    ($backend:ty) => {
        impl ModelBackend for $backend {
            fn completion_model(
                &self,
                model: &str,
            ) -> Result<rig::DynModel<rig::operation::Completion>, ModelError> {
                Ok(fixture_model(self.clone(), model))
            }
        }
    };
}
pub(crate) use fixture_model_backend;

pub struct FixtureCompletionResponse<R> {
    pub choice: Vec<AssistantContent>,
    pub usage: Usage,
    pub raw_response: R,
    pub message_id: Option<String>,
}
pub struct FixtureContent;
impl FixtureContent {
    pub fn one(content: AssistantContent) -> Vec<AssistantContent> {
        vec![content]
    }
}
pub struct FixtureResponse {
    raw: serde_json::Value,
    usage: Usage,
}
impl FixtureResponse {
    pub fn new(raw: serde_json::Value, usage: Usage) -> Self {
        Self { raw, usage }
    }
    pub fn without_usage(raw: serde_json::Value) -> Self {
        Self::new(raw, Usage::default())
    }
}
pub enum FixtureStreamChoice {
    Message(String),
    ToolCall(FixtureToolCall),
    FinalResponse(FixtureResponse),
}
pub struct FixtureStreamResponse<R> {
    events: BoxStream<'static, Result<FixtureStreamChoice, ProviderError>>,
    marker: PhantomData<R>,
}
impl<R> FixtureStreamResponse<R> {
    pub fn stream(events: BoxStream<'static, Result<FixtureStreamChoice, ProviderError>>) -> Self {
        Self {
            events,
            marker: PhantomData,
        }
    }
}
pub struct FixtureToolCall {
    pub id: String,
    pub internal_call_id: String,
    pub call_id: Option<String>,
    pub name: String,
    pub arguments: serde_json::Value,
    pub signature: Option<String>,
    pub additional_params: Option<serde_json::Value>,
}
impl FixtureToolCall {
    pub fn new(id: String, name: String, arguments: serde_json::Value) -> Self {
        Self {
            internal_call_id: id.clone(),
            id,
            call_id: None,
            name,
            arguments,
            signature: None,
            additional_params: None,
        }
    }
}
