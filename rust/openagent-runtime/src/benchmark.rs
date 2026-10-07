//! Explicit, side-effect-free model benchmark entry points.
//!
//! These types let the private benchmark package exercise the same Flash
//! prompts, structured tools, provider adapters, retry policy, and registered
//! model backends as product execution. Benchmark calls do not persist task
//! traces or mutate product memory, titles, skills, or scheduled hooks.

use crate::state::OpenAgentRuntime;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchmarkMessageRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkMessage {
    pub role: BenchmarkMessageRole,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkMemory {
    pub id: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkSkill {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default = "default_skill_scope")]
    pub scope: String,
}

fn default_skill_scope() -> String {
    "global".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "task", rename_all = "snake_case")]
pub enum FlashBenchmarkTask {
    Title {
        messages: Vec<BenchmarkMessage>,
    },
    MemoryQueryRewrite {
        message: String,
    },
    MemoryMaintenance {
        messages: Vec<BenchmarkMessage>,
        #[serde(default)]
        workspace_path: Option<String>,
        #[serde(default)]
        global_user_memory: String,
        #[serde(default)]
        project_user_memory: String,
        #[serde(default)]
        global_agent_memories: Vec<BenchmarkMemory>,
        #[serde(default)]
        project_agent_memories: Vec<BenchmarkMemory>,
    },
    SkillCategory {
        skills: Vec<BenchmarkSkill>,
    },
    McpServerCategory {
        server_id: String,
        server_name: String,
        tools: Vec<String>,
        resources: Vec<String>,
        fingerprint: String,
    },
    FollowUpSuggestions {
        user_messages: Vec<String>,
    },
    NewConversationSuggestions {
        titles: Vec<String>,
    },
    Hook {
        messages: Vec<BenchmarkMessage>,
        #[serde(default)]
        workspace_path: Option<String>,
    },
    ToolApproval {
        tool_name: String,
        arguments: Value,
    },
    ContextCompaction {
        transcript: String,
        #[serde(default)]
        additional_prompt: String,
        #[serde(default = "default_summary_tokens")]
        max_summary_tokens: usize,
    },
}

fn default_summary_tokens() -> usize {
    2_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlashBenchmarkObservation {
    pub output: Value,
    pub latency_ms: u64,
}

impl OpenAgentRuntime {
    /// Run one isolated Flash benchmark task without applying its output to
    /// product state or writing the ordinary Inspector task trace.
    pub async fn run_flash_benchmark(
        &self,
        task: FlashBenchmarkTask,
    ) -> Result<FlashBenchmarkObservation, String> {
        let config = self.state().config.lock().await.clone();
        let started = Instant::now();
        let output = crate::model::scope_model_backends(
            self.state().model_backends.clone(),
            crate::commands::run_flash_benchmark_task(&config, task),
        )
        .await?;
        Ok(FlashBenchmarkObservation {
            output,
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, DefaultModelBinding, ProviderConfig};
    use crate::model::{
        model_backend, ModelAssistantContent, ModelBackend, ModelCompletionResponse, ModelContent,
        ModelError, ModelRequest, ModelResponse, ModelStreamResponse,
    };
    use rig::message::{ToolCall, ToolFunction};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct ScriptedStructuredBackend {
        outputs: Mutex<VecDeque<ModelAssistantContent>>,
        models: Arc<Mutex<Vec<String>>>,
    }

    #[model_backend]
    impl ModelBackend for ScriptedStructuredBackend {
        async fn completion(
            &self,
            model: &str,
            request: ModelRequest,
        ) -> Result<ModelCompletionResponse<ModelResponse>, ModelError> {
            assert_eq!(request.tools.len(), 1);
            assert_eq!(request.tools[0].name, "submit");
            assert_eq!(request.tools[0].parameters["type"], "object");
            assert_eq!(request.tools[0].parameters["additionalProperties"], false);
            assert_eq!(
                request.tool_choice,
                Some(rig::message::ToolChoice::Required)
            );
            self.models.lock().unwrap().push(model.to_string());
            let content = self
                .outputs
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra model request");
            Ok(ModelCompletionResponse {
                choice: ModelContent::one(content),
                usage: crate::model::ModelUsage::new(),
                raw_response: ModelResponse::without_usage(serde_json::json!({})),
                message_id: None,
            })
        }

        async fn stream(
            &self,
            _model: &str,
            _request: ModelRequest,
        ) -> Result<ModelStreamResponse<ModelResponse>, ModelError> {
            panic!("structured extraction must use Rig's completion path")
        }
    }

    fn submission(value: Value) -> ModelAssistantContent {
        ModelAssistantContent::ToolCall(ToolCall::new(
            "structured-call".to_string(),
            ToolFunction::new("submit".to_string(), value),
        ))
    }

    fn scripted_runtime(
        config: Config,
        outputs: Vec<ModelAssistantContent>,
    ) -> (Arc<OpenAgentRuntime>, Arc<Mutex<Vec<String>>>) {
        let models = Arc::new(Mutex::new(Vec::new()));
        let backend = ScriptedStructuredBackend {
            outputs: Mutex::new(outputs.into()),
            models: models.clone(),
        };
        let runtime = OpenAgentRuntime::builder(config)
            .model_backend("benchmark-provider", backend)
            .build()
            .expect("benchmark runtime")
            .runtime;
        (runtime, models)
    }

    fn title_task() -> FlashBenchmarkTask {
        FlashBenchmarkTask::Title {
            messages: vec![BenchmarkMessage {
                role: BenchmarkMessageRole::User,
                text: "Build the benchmark".to_string(),
            }],
        }
    }

    fn benchmark_config() -> Config {
        let mut config = Config::default();
        config.providers = vec![ProviderConfig {
            id: "benchmark-provider".to_string(),
            name: "Benchmark provider".to_string(),
            provider: "host".to_string(),
            api_key: String::new(),
            base_url: String::new(),
            openai_api_mode: crate::config::OpenAiApiMode::default(),
            enabled: true,
            models: vec!["benchmark-model".to_string()],
            model_context_compaction_thresholds: Default::default(),
            model_reasoning_efforts: Default::default(),
            model_reasoning_effort_enabled: Default::default(),
            model_vision_enabled: Default::default(),
        }];
        let binding = DefaultModelBinding {
            provider_id: "benchmark-provider".to_string(),
            model: "benchmark-model".to_string(),
        };
        config.defaults.chat_model = binding.clone();
        config.defaults.flash_model = binding;
        config.model_retry.retry_count = 0;
        config
    }

    #[tokio::test]
    async fn flash_benchmark_uses_the_registered_structured_runtime_path() {
        let (runtime, _) = scripted_runtime(
            benchmark_config(),
            vec![submission(
                serde_json::json!({ "title": "Benchmark runtime path" }),
            )],
        );
        let observation = runtime
            .run_flash_benchmark(title_task())
            .await
            .expect("structured benchmark output");

        assert_eq!(
            observation.output,
            serde_json::json!({ "title": "Benchmark runtime path" })
        );
    }

    #[tokio::test]
    async fn structured_extraction_retries_invalid_results_then_uses_flash_fallback() {
        let mut config = benchmark_config();
        config.model_retry.retry_count = 1;
        config.model_retry.retry_delay_ms = 0;
        config.providers[0]
            .models
            .push("fallback-model".to_string());
        config.model_retry.flash_queue = vec![DefaultModelBinding {
            provider_id: "benchmark-provider".to_string(),
            model: "fallback-model".to_string(),
        }];
        let (runtime, models) = scripted_runtime(
            config,
            vec![
                ModelAssistantContent::text(r#"{"title":"Free-form JSON is not a submission"}"#),
                submission(serde_json::json!({ "title": "   " })),
                submission(serde_json::json!({ "wrong_field": "schema mismatch" })),
                submission(serde_json::json!({ "title": "Recovered title" })),
            ],
        );

        let observation = runtime
            .run_flash_benchmark(title_task())
            .await
            .expect("fallback output");
        assert_eq!(
            observation.output,
            serde_json::json!({ "title": "Recovered title" })
        );
        assert_eq!(
            *models.lock().unwrap(),
            [
                "benchmark-model",
                "benchmark-model",
                "fallback-model",
                "fallback-model"
            ]
        );
    }

    #[tokio::test]
    async fn structured_extraction_does_not_add_unconfigured_retries_or_accept_json_text() {
        let (runtime, models) = scripted_runtime(
            benchmark_config(),
            vec![ModelAssistantContent::text(
                r#"{"title":"Unsubmitted title"}"#,
            )],
        );
        let error = runtime
            .run_flash_benchmark(title_task())
            .await
            .expect_err("missing submit");
        assert_eq!(error, "structured extraction returned no data");
        assert_eq!(models.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn structured_compaction_retries_until_the_summary_fits_its_budget() {
        let mut config = benchmark_config();
        config.model_retry.retry_count = 1;
        config.model_retry.retry_delay_ms = 0;
        let (runtime, models) = scripted_runtime(
            config,
            vec![
                submission(serde_json::json!({ "summary": "x".repeat(100) })),
                submission(serde_json::json!({ "summary": "Keep it." })),
            ],
        );
        let observation = runtime
            .run_flash_benchmark(FlashBenchmarkTask::ContextCompaction {
                transcript: "Preserve current work.".to_string(),
                additional_prompt: String::new(),
                max_summary_tokens: 10,
            })
            .await
            .expect("bounded summary");
        assert_eq!(
            observation.output,
            serde_json::json!({ "summary": "Keep it." })
        );
        assert_eq!(models.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn structured_extraction_rejects_invented_response_fields() {
        let (runtime, models) = scripted_runtime(
            benchmark_config(),
            vec![submission(serde_json::json!({
                "title": "Valid title", "invented": "unexpected field"
            }))],
        );
        assert!(runtime.run_flash_benchmark(title_task()).await.is_err());
        assert_eq!(models.lock().unwrap().len(), 1);
    }
}
