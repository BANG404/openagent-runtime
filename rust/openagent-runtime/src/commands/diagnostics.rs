//! Privacy-filtered frontend diagnostics owned by the Runtime.

fn diagnostic_event_name(value: &str) -> &'static str {
    match value {
        "frontend_uncaught_error" => "frontend_uncaught_error",
        "frontend_unhandled_rejection" => "frontend_unhandled_rejection",
        "settings_save_failed" => "settings_save_failed",
        "startup_bootstrap_failed" => "startup_bootstrap_failed",
        "startup_restore_failed" => "startup_restore_failed",
        "startup_event_delivery_failed" => "startup_event_delivery_failed",
        _ => "unknown_event",
    }
}

fn diagnostic_component(value: &str) -> &'static str {
    match value {
        "window" => "window",
        "SettingsView" => "SettingsView",
        "page-shell" => "page-shell",
        _ => "unknown_component",
    }
}

fn diagnostic_error_type(value: &str) -> &'static str {
    match value {
        "Error" => "Error",
        "EvalError" => "EvalError",
        "RangeError" => "RangeError",
        "ReferenceError" => "ReferenceError",
        "SyntaxError" => "SyntaxError",
        "TypeError" => "TypeError",
        "URIError" => "URIError",
        "AggregateError" => "AggregateError",
        "AbortError" => "AbortError",
        "NetworkError" => "NetworkError",
        "NotAllowedError" => "NotAllowedError",
        "NotFoundError" => "NotFoundError",
        "NotReadableError" => "NotReadableError",
        "NotSupportedError" => "NotSupportedError",
        "OperationError" => "OperationError",
        "QuotaExceededError" => "QuotaExceededError",
        "SecurityError" => "SecurityError",
        "TimeoutError" => "TimeoutError",
        "UnknownError" => "UnknownError",
        "bigint" => "bigint",
        "boolean" => "boolean",
        "function" => "function",
        "number" => "number",
        "object" => "object",
        "string" => "string",
        "symbol" => "symbol",
        "undefined" => "undefined",
        _ => "unknown_error_type",
    }
}

/// Record a bounded frontend event locally and through the diagnostic OTLP layer.
/// Raw messages, stacks and user-supplied field values never enter the event.
pub fn report_frontend_diagnostic(event_name: &str, component: &str, error_kind: &str) {
    tracing::error!(
        target: "openagent::diagnostics",
        parent: None,
        event_name = diagnostic_event_name(event_name),
        code_namespace = diagnostic_component(component),
        error_type = diagnostic_error_type(error_kind),
        "frontend operation failed"
    );
}
