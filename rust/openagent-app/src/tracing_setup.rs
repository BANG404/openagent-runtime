use opentelemetry::global;
use opentelemetry::KeyValue;
use opentelemetry_langfuse::ExporterBuilder;
use opentelemetry_sdk::runtime::Tokio;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::Resource;
use std::sync::OnceLock;
use tracing::{Event, Subscriber};
use tracing_subscriber::{
    filter::{LevelFilter, Targets},
    fmt::{format::Writer, FmtContext, FormatEvent, FormatFields},
    layer::SubscriberExt,
    registry::LookupSpan,
    util::SubscriberInitExt,
    Layer,
};

// Holds a reference so shutdown() can be called while the Tokio runtime is still alive.
static TRACER_PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();

/// Formats application events without rendering their enclosing span. Agent spans
/// contain prompts, completions, and tool definitions that belong in Langfuse and
/// the Inspector, not in the development terminal.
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

fn console_filter() -> Targets {
    Targets::new()
        .with_target("openagent", LevelFilter::INFO)
        .with_target("openagent_lib", LevelFilter::INFO)
}

pub fn init_tracing() {
    let _ = dotenvy::dotenv();

    let public_key_present = std::env::var("LANGFUSE_PUBLIC_KEY").is_ok();
    let secret_key_present = std::env::var("LANGFUSE_SECRET_KEY").is_ok();
    let has_keys = public_key_present && secret_key_present;

    let langfuse_error = if has_keys {
        match try_init_langfuse() {
            Ok(()) => return,
            Err(error) => Some(error.to_string()),
        }
    } else {
        None
    };

    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .event_format(AppEventFormatter)
                .with_ansi(false)
                .with_filter(console_filter()),
        )
        .try_init();
    if let Some(error) = langfuse_error {
        tracing::warn!(
            target: "openagent::app",
            parent: None,
            error,
            "Langfuse unavailable; console logging active"
        );
    } else {
        tracing::info!(
            target: "openagent::app",
            parent: None,
            "console logging active"
        );
    }
}

/// Flush pending spans and shut down the exporter. Call this after `tauri::Builder::run()`
/// returns but before the process exits, so the Tokio runtime is still available for the
/// final HTTP export.
pub fn shutdown_tracing() {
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
}

fn try_init_langfuse() -> Result<(), Box<dyn std::error::Error>> {
    // LANGFUSE_BASE_URL is an alias for LANGFUSE_HOST (which ExporterBuilder::from_env reads)
    if std::env::var("LANGFUSE_HOST").is_err() {
        if let Ok(base_url) = std::env::var("LANGFUSE_BASE_URL") {
            unsafe { std::env::set_var("LANGFUSE_HOST", base_url) };
        }
    }

    let exporter = ExporterBuilder::from_env()?.build()?;
    let batch_processor = BatchSpanProcessor::builder(exporter, Tokio).build();

    let provider: SdkTracerProvider = SdkTracerProvider::builder()
        .with_span_processor(batch_processor)
        .with_resource(
            Resource::builder()
                .with_attributes(vec![KeyValue::new("service.name", "openagent")])
                .build(),
        )
        .build();

    // Keep a clone before moving into the global so shutdown_tracing() can flush later.
    // SdkTracerProvider wraps Arc internally, so this is a cheap shared-ownership clone.
    let _ = TRACER_PROVIDER.set(provider.clone());

    global::set_tracer_provider(provider);
    let tracer = global::tracer("openagent");

    // Forward openagent spans plus rig's built-in agent/tool/chat spans to Langfuse.
    // rig_core covers invoke_agent and execute_tool; rig covers rig::agent_chat (chat_streaming).
    let langfuse_filter = Targets::new()
        .with_target("openagent", LevelFilter::INFO)
        .with_target("openagent_lib", LevelFilter::INFO)
        .with_target("rig_core", LevelFilter::INFO)
        .with_target("rig", LevelFilter::INFO);
    tracing_subscriber::registry()
        .with(
            tracing_opentelemetry::layer()
                .with_tracer(tracer)
                .with_filter(langfuse_filter),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .event_format(AppEventFormatter)
                .with_ansi(false)
                .with_filter(console_filter()),
        )
        .try_init()?;
    tracing::info!(
        target: "openagent::app",
        parent: None,
        "console logging and Langfuse tracing active"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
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
                .with_filter(console_filter()),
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
}
