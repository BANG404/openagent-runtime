use opentelemetry::global;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::KeyValue;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_langfuse::ExporterBuilder;
use opentelemetry_otlp::{LogExporter, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::runtime::Tokio;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::Resource;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use tracing::{Event, Subscriber};
use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{
    filter::{dynamic_filter_fn, LevelFilter, Targets},
    fmt::{format::Writer, FmtContext, FormatEvent, FormatFields},
    layer::SubscriberExt,
    registry::LookupSpan,
    util::SubscriberInitExt,
    Layer,
};

const DEFAULT_LOGS_ENDPOINT: &str = "https://openagentlogs.ibat.ac.cn/v1/logs";
const DIAGNOSTIC_TARGET: &str = "openagent::diagnostics";
const RETAINED_LOCAL_LOG_FILES: usize = 15;

static TRACER_PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();
static LOGGER_PROVIDER: OnceLock<SdkLoggerProvider> = OnceLock::new();
static LOCAL_LOG_GUARD: OnceLock<Mutex<Option<WorkerGuard>>> = OnceLock::new();
static TRACING_INITIALIZED: OnceLock<()> = OnceLock::new();
static PANIC_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();
static DIAGNOSTIC_LOG_COLLECTION_ENABLED: AtomicBool = AtomicBool::new(true);

/// Formats application events without rendering their enclosing span. Agent spans
/// contain prompts, completions, and tool definitions that belong in Langfuse and
/// the Inspector, not in local application logs or the development terminal.
struct AppEventFormatter;

impl<S, N> FormatEvent<S, N> for AppEventFormatter
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
    N: for<'writer> FormatFields<'writer> + 'static,
{
    fn format_event(
        &self,
        context: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        write!(writer, "{} ", event.metadata().level())?;
        context
            .field_format()
            .format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

fn application_filter() -> Targets {
    Targets::new()
        .with_target("openagent", LevelFilter::INFO)
        .with_target("openagent_lib", LevelFilter::INFO)
}

pub fn set_diagnostic_log_collection_enabled(enabled: bool) {
    DIAGNOSTIC_LOG_COLLECTION_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn diagnostic_log_collection_enabled() -> bool {
    DIAGNOSTIC_LOG_COLLECTION_ENABLED.load(Ordering::Relaxed)
}

pub fn init_tracing() {
    init_tracing_with_service_version(env!("CARGO_PKG_VERSION"));
}

pub fn init_tracing_with_service_version(service_version: &str) {
    if TRACING_INITIALIZED.get().is_some() {
        return;
    }

    let _ = dotenvy::dotenv();
    let (local_writer, local_guard, local_error) = match build_local_log_writer() {
        Ok((writer, guard)) => (Some(writer), Some(guard), None),
        Err(error) => (None, None, Some(error.to_string())),
    };

    let public_key_present = std::env::var("LANGFUSE_PUBLIC_KEY").is_ok();
    let secret_key_present = std::env::var("LANGFUSE_SECRET_KEY").is_ok();
    let langfuse_result = if public_key_present && secret_key_present {
        build_langfuse_provider(service_version).map(Some)
    } else {
        Ok(None)
    };
    let (trace_provider, langfuse_error) = match langfuse_result {
        Ok(provider) => (provider, None),
        Err(error) => (None, Some(error.to_string())),
    };

    let (logger_provider, remote_logs_error) = match build_logger_provider(service_version) {
        Ok(provider) => (provider, None),
        Err(error) => (None, Some(error.to_string())),
    };

    let tracer = trace_provider
        .as_ref()
        .map(|provider| provider.tracer("openagent"));
    let trace_layer = tracer.map(|tracer| {
        tracing_opentelemetry::layer()
            .with_tracer(tracer)
            .with_filter(
                Targets::new()
                    .with_target("openagent", LevelFilter::INFO)
                    .with_target("openagent_lib", LevelFilter::INFO)
                    .with_target("rig_core", LevelFilter::INFO)
                    .with_target("rig", LevelFilter::INFO),
            )
    });
    let remote_logs_layer = logger_provider.as_ref().map(|provider| {
        OpenTelemetryTracingBridge::new(provider).with_filter(dynamic_filter_fn(
            |metadata, _context| {
                metadata.is_event()
                    && metadata.target() == DIAGNOSTIC_TARGET
                    && DIAGNOSTIC_LOG_COLLECTION_ENABLED.load(Ordering::Relaxed)
            },
        ))
    });
    let local_layer = local_writer.map(|writer| {
        tracing_subscriber::fmt::layer()
            .json()
            .flatten_event(true)
            .with_current_span(false)
            .with_span_list(false)
            .with_ansi(false)
            .with_writer(writer)
            .with_filter(application_filter())
    });

    let initialized = tracing_subscriber::registry()
        .with(trace_layer)
        .with(remote_logs_layer)
        .with(local_layer)
        .with(
            tracing_subscriber::fmt::layer()
                .event_format(AppEventFormatter)
                .with_ansi(false)
                .with_filter(application_filter()),
        )
        .try_init();
    if initialized.is_err() {
        return;
    }

    if let Some(provider) = trace_provider {
        global::set_tracer_provider(provider.clone());
        let _ = TRACER_PROVIDER.set(provider);
    }
    if let Some(provider) = logger_provider {
        let _ = LOGGER_PROVIDER.set(provider);
    }
    if let Some(guard) = local_guard {
        let _ = LOCAL_LOG_GUARD.set(Mutex::new(Some(guard)));
    }
    let _ = TRACING_INITIALIZED.set(());
    install_panic_hook();

    tracing::info!(
        target: "openagent::app",
        parent: None,
        local_logs = LOCAL_LOG_GUARD.get().is_some(),
        remote_diagnostics = LOGGER_PROVIDER.get().is_some(),
        diagnostic_collection_enabled = diagnostic_log_collection_enabled(),
        langfuse_tracing = TRACER_PROVIDER.get().is_some(),
        "application logging initialized"
    );
    if let Some(error) = local_error {
        tracing::warn!(target: "openagent::app", parent: None, error, "local log file unavailable");
    }
    if let Some(error) = langfuse_error {
        tracing::warn!(target: "openagent::app", parent: None, error, "Langfuse unavailable");
    }
    if let Some(error) = remote_logs_error {
        tracing::warn!(target: "openagent::app", parent: None, error, "remote diagnostic logs unavailable");
    }
}

/// Flush pending telemetry and local log buffers while the host runtime is alive.
pub fn shutdown_tracing() {
    if let Some(provider) = LOGGER_PROVIDER.get() {
        if let Err(error) = provider.shutdown() {
            tracing::error!(
                target: "openagent::app",
                parent: None,
                error = %error,
                "diagnostic log shutdown failed"
            );
        }
    }
    if let Some(provider) = TRACER_PROVIDER.get() {
        if let Err(error) = provider.shutdown() {
            tracing::error!(
                target: "openagent::app",
                parent: None,
                error = %error,
                "tracing shutdown failed"
            );
        }
    }
    if let Some(guard) = LOCAL_LOG_GUARD.get() {
        if let Ok(mut guard) = guard.lock() {
            drop(guard.take());
        }
    }
}

fn build_local_log_writer() -> Result<(NonBlocking, WorkerGuard), Box<dyn std::error::Error>> {
    let log_dir = crate::config::config_dir().join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("openagent")
        .filename_suffix("jsonl")
        .max_log_files(RETAINED_LOCAL_LOG_FILES)
        .build(log_dir)?;
    Ok(tracing_appender::non_blocking(appender))
}

fn build_logger_provider(
    service_version: &str,
) -> Result<Option<SdkLoggerProvider>, Box<dyn std::error::Error>> {
    let Some(token) = log_ingest_token() else {
        return Ok(None);
    };
    let endpoint = std::env::var("OPENAGENT_LOGS_ENDPOINT")
        .unwrap_or_else(|_| DEFAULT_LOGS_ENDPOINT.to_string());
    let exporter = build_log_exporter(endpoint, &token)?;
    let provider = SdkLoggerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(application_resource(service_version))
        .build();
    Ok(Some(provider))
}

fn build_log_exporter(
    endpoint: String,
    token: &str,
) -> Result<LogExporter, Box<dyn std::error::Error>> {
    let mut headers = HashMap::new();
    headers.insert("authorization".to_string(), format!("Bearer {token}"));
    // Reqwest's blocking client also creates a runtime during construction.
    // Desktop startup runs inside Tokio; construct it outside that context.
    let exporter = std::thread::spawn(move || {
        LogExporter::builder()
            .with_http()
            .with_http_client(reqwest::blocking::Client::new())
            .with_endpoint(endpoint)
            .with_headers(headers)
            .build()
    })
    .join()
    .map_err(|_| "diagnostic HTTP client initialization failed")??;
    Ok(exporter)
}

pub(crate) fn log_ingest_token() -> Option<String> {
    std::env::var("OPENAGENT_LOGS_INGEST_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty())
        .or_else(|| {
            option_env!("OPENAGENT_LOGS_INGEST_TOKEN")
                .map(str::to_string)
                .filter(|token| !token.trim().is_empty())
        })
}

fn build_langfuse_provider(
    service_version: &str,
) -> Result<SdkTracerProvider, Box<dyn std::error::Error>> {
    if std::env::var("LANGFUSE_HOST").is_err() {
        if let Ok(base_url) = std::env::var("LANGFUSE_BASE_URL") {
            unsafe { std::env::set_var("LANGFUSE_HOST", base_url) };
        }
    }

    let exporter = ExporterBuilder::from_env()?.build()?;
    let batch_processor = BatchSpanProcessor::builder(exporter, Tokio).build();
    Ok(SdkTracerProvider::builder()
        .with_span_processor(batch_processor)
        .with_resource(application_resource(service_version))
        .build())
}

fn application_resource(service_version: &str) -> Resource {
    Resource::builder()
        .with_attributes(vec![
            KeyValue::new("service.name", "openagent"),
            KeyValue::new("service.version", service_version.to_string()),
            KeyValue::new("os.type", std::env::consts::OS),
            KeyValue::new("host.arch", std::env::consts::ARCH),
        ])
        .build()
}

fn install_panic_hook() {
    PANIC_HOOK_INSTALLED.get_or_init(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            let thread_name = std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_string();
            let location = panic_info
                .location()
                .map(|location| format!("{}:{}", location.file(), location.line()))
                .unwrap_or_else(|| "unknown".to_string());
            tracing::error!(
                target: DIAGNOSTIC_TARGET,
                parent: None,
                event_name = "process_panic",
                thread_name,
                code_location = location,
                "OpenAgent process panicked"
            );
            previous(panic_info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone)]
    struct BufferWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for BufferWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'writer> MakeWriter<'writer> for BufferWriter {
        type Writer = Self;

        fn make_writer(&'writer self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn console_output_omits_agent_span_fields_and_external_events() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .event_format(AppEventFormatter)
                .with_writer(BufferWriter(bytes.clone()))
                .with_ansi(false)
                .with_filter(application_filter()),
        );

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                target: "openagent_lib",
                "agent_run",
                gen_ai.prompt = "SECRET_AGENT_PROMPT"
            );
            let _guard = span.enter();
            tracing::info!(
                target: "openagent::app",
                agent = "memory_flash_agent",
                trigger = "chat",
                "agent triggered"
            );
            tracing::info!(
                target: "rig",
                payload = "SECRET_RIG_TRAJECTORY",
                "external agent event"
            );
        });

        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(output.contains("agent triggered"));
        assert!(output.contains("memory_flash_agent"));
        assert!(output.contains("trigger=\"chat\""));
        assert!(!output.contains("SECRET_AGENT_PROMPT"));
        assert!(!output.contains("SECRET_RIG_TRAJECTORY"));
    }

    #[test]
    fn diagnostic_collection_flag_changes_without_reinitializing() {
        set_diagnostic_log_collection_enabled(false);
        assert!(!diagnostic_log_collection_enabled());
        set_diagnostic_log_collection_enabled(true);
        assert!(diagnostic_log_collection_enabled());
    }

    #[tokio::test]
    async fn diagnostic_log_exporter_initializes_inside_async_runtime() {
        let exporter = build_log_exporter(
            "http://127.0.0.1:9/v1/logs".to_string(),
            "test-ingest-token",
        )
        .expect("initialize diagnostic exporter during asynchronous startup");
        let provider = SdkLoggerProvider::builder()
            .with_batch_exporter(exporter)
            .build();
        provider.shutdown().expect("stop empty diagnostic exporter");
    }

    #[test]
    fn diagnostic_log_exporter_runs_on_the_batch_processor_thread() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test log collector");
        let endpoint = format!("http://{}/v1/logs", listener.local_addr().unwrap());
        let collector = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept diagnostic export");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let read = stream.read(&mut buffer).expect("read diagnostic export");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                let Some(header_end) = request.windows(4).position(|part| part == b"\r\n\r\n")
                else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if request.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .expect("respond to diagnostic export");
            request
        });

        let exporter =
            build_log_exporter(endpoint, "test-ingest-token").expect("build log exporter");
        let provider = SdkLoggerProvider::builder()
            .with_batch_exporter(exporter)
            .build();
        let enabled = Arc::new(AtomicBool::new(true));
        let event_enabled = enabled.clone();
        let subscriber = tracing_subscriber::registry().with(
            OpenTelemetryTracingBridge::new(&provider).with_filter(dynamic_filter_fn(
                move |metadata, _context| {
                    metadata.is_event()
                        && metadata.target() == DIAGNOSTIC_TARGET
                        && event_enabled.load(Ordering::Relaxed)
                },
            )),
        );
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("agent_run", prompt = "SECRET_PROMPT");
            let _guard = span.enter();
            crate::commands::report_frontend_diagnostic(
                "frontend_uncaught_error",
                "window",
                "TypeError",
            );
            crate::commands::report_frontend_diagnostic(
                "SECRET_EVENT",
                "SECRET_WORKSPACE",
                "SECRET_ERROR",
            );
            enabled.store(false, Ordering::Relaxed);
            crate::commands::report_frontend_diagnostic(
                "frontend_uncaught_error",
                "window",
                "RangeError",
            );
            enabled.store(true, Ordering::Relaxed);
            crate::commands::report_frontend_diagnostic(
                "frontend_uncaught_error",
                "window",
                "SyntaxError",
            );
            tracing::error!(target: "rig", "SECRET_MODEL_OUTPUT");
        });

        provider.force_flush().expect("export diagnostic log");
        provider.shutdown().expect("shut down log provider");
        let request = collector.join().expect("join test log collector");
        let output = String::from_utf8_lossy(&request);
        assert!(output.contains("authorization: Bearer test-ingest-token"));
        for expected in [
            "frontend_uncaught_error",
            "window",
            "TypeError",
            "unknown_event",
            "unknown_component",
            "unknown_error_type",
        ] {
            assert!(
                output.contains(expected),
                "missing diagnostic field: {expected}"
            );
        }
        assert!(!output.contains("SECRET_"));
        assert!(!output.contains("RangeError"));
        assert!(output.contains("SyntaxError"));
    }
}
