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
        ModelError, ModelRequest, ModelResponse, ModelStreamChoice, ModelStreamResponse,
    };
    use futures::stream;
    use rig::message::{ToolCall, ToolFunction};

    struct StructuredBackend;

    #[model_backend]
    impl ModelBackend for StructuredBackend {
        async fn completion(
            &self,
            _model: &str,
            request: ModelRequest,
        ) -> Result<ModelCompletionResponse<ModelResponse>, ModelError> {
            assert!(request
                .tools
                .iter()
                .any(|tool| tool.name == "submit_title_response"));
            Ok(ModelCompletionResponse {
                choice: ModelContent::one(ModelAssistantContent::ToolCall(ToolCall::new(
                    "benchmark-call".to_string(),
                    ToolFunction::new(
                        "submit_title_response".to_string(),
                        serde_json::json!({ "title": "Benchmark runtime path" }),
                    ),
                ))),
                usage: crate::model::ModelUsage::new(),
                raw_response: ModelResponse::without_usage(serde_json::json!({ "mock": true })),
                message_id: None,
            })
        }

        async fn stream(
            &self,
            _model: &str,
            request: ModelRequest,
        ) -> Result<ModelStreamResponse<ModelResponse>, ModelError> {
            assert!(request
                .tools
                .iter()
                .any(|tool| tool.name == "submit_title_response"));
            Ok(ModelStreamResponse::stream(Box::pin(stream::iter([
                Ok(ModelStreamChoice::ToolCall(
                    crate::model::ModelToolCall::new(
                        "benchmark-call".to_string(),
                        "submit_title_response".to_string(),
                        serde_json::json!({ "title": "Benchmark runtime path" }),
                    ),
                )),
                Ok(ModelStreamChoice::FinalResponse(
                    ModelResponse::without_usage(serde_json::json!({ "mock": true })),
                )),
            ]))))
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
        let runtime = OpenAgentRuntime::builder(benchmark_config())
            .model_backend("benchmark-provider", StructuredBackend)
            .build()
            .expect("benchmark runtime")
            .runtime;
        let observation = runtime
            .run_flash_benchmark(FlashBenchmarkTask::Title {
                messages: vec![BenchmarkMessage {
                    role: BenchmarkMessageRole::User,
                    text: "Build the benchmark".to_string(),
                }],
            })
            .await
            .expect("structured benchmark output");

        assert_eq!(
            observation.output,
            serde_json::json!({ "title": "Benchmark runtime path" })
        );
    }
}
