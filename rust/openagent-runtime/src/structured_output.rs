use rig::agent::{AgentHook, StepEventKind, ToolResultAction, ToolResultEvent};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

/// Prompt hook that captures a validated structured response returned through a
/// dedicated tool call. Flash tasks use this instead of parsing free-form model
/// text, so the same mechanism can be reused by approval classification.
pub(crate) struct CaptureStructuredToolHook<T> {
    tool_name: &'static str,
    captured: Arc<Mutex<Option<String>>>,
    validate: fn(&T) -> Result<(), String>,
    _marker: PhantomData<T>,
}

impl<T> CaptureStructuredToolHook<T> {
    pub(crate) fn new(
        tool_name: &'static str,
        captured: Arc<Mutex<Option<String>>>,
        validate: fn(&T) -> Result<(), String>,
    ) -> Self {
        Self {
            tool_name,
            captured,
            validate,
            _marker: PhantomData,
        }
    }
}

impl<T> Clone for CaptureStructuredToolHook<T> {
    fn clone(&self) -> Self {
        Self {
            tool_name: self.tool_name,
            captured: self.captured.clone(),
            validate: self.validate,
            _marker: PhantomData,
        }
    }
}

impl<T> AgentHook for CaptureStructuredToolHook<T>
where
    T: serde::de::DeserializeOwned + Send + Sync + 'static,
{
    async fn on_tool_result(
        &self,
        _ctx: &rig::agent::HookContext,
        event: ToolResultEvent<'_>,
    ) -> ToolResultAction {
        if event.tool_name != self.tool_name {
            return ToolResultAction::keep();
        }
        let result = event.presentation.render();
        let parsed = serde_json::from_str::<T>(&result).map_err(|error| error.to_string());
        match parsed.and_then(|value| (self.validate)(&value).map(|_| value)) {
            Ok(_) => {
                if let Ok(mut captured) = self.captured.lock() {
                    *captured = Some(result);
                }
                ToolResultAction::stop("structured tool output captured")
            }
            Err(error) => {
                tracing::debug!(
                    tool_name = event.tool_name,
                    error = %error,
                    "structured capture tool result did not validate"
                );
                ToolResultAction::keep()
            }
        }
    }

    fn observes(&self, kind: StepEventKind) -> bool {
        matches!(kind, StepEventKind::ToolResult)
    }
}

macro_rules! structured_capture_tool {
    ($visibility:vis $tool:ident, $name:literal, $args:ty, $description:literal, $validate:path) => {
        #[derive(Clone, Copy)]
        $visibility struct $tool;

        impl rig::tool::Tool for $tool {
            const NAME: &'static str = $name;
            type Error = crate::tools::ToolCallError;
            type Args = $args;
            type Output = String;

            fn description(&self) -> String {
                $description.to_string()
            }

            fn parameters(&self) -> serde_json::Value {
                crate::tools::complete_tool_schema(
                    serde_json::to_value(schemars::schema_for!($args))
                        .unwrap_or_else(|_| serde_json::json!({ "type": "object" })),
                )
            }

            async fn call(
                &self,
                _context: &mut rig::tool::ToolContext,
                args: Self::Args,
            ) -> Result<String, Self::Error> {
                $validate(&args).map_err(crate::tools::ToolCallError)?;
                serde_json::to_string(&args)
                    .map_err(|error| crate::tools::ToolCallError(error.to_string()))
            }
        }
    };
}

pub(crate) use structured_capture_tool;
