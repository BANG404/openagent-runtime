//! Public settings are canonical; only provider projection belongs here.
pub use openagent_config::*;

pub(crate) trait AgentGenerationOptions {
    fn generation_options(&self) -> rig::completion::GenerationOptions;
}

impl AgentGenerationOptions for AgentConfig {
    /// Keep model-independent generation settings typed; Rig's selected wire
    /// renders the correct provider dialect and rejects unsupported settings.
    fn generation_options(&self) -> rig::completion::GenerationOptions {
        use rig::completion::{CacheRetention, Effort, GenerationOptions};
        let mut options = GenerationOptions::new();
        if self.provider == "anthropic" {
            options = options.cache(CacheRetention::Short);
        }
        if self.provider == "chatgpt" || self.supports_reasoning_effort {
            if let Some(effort) = self.reasoning_effort {
                options = options.reasoning(match effort {
                    ReasoningEffort::Low => Effort::Low,
                    ReasoningEffort::Medium => Effort::Medium,
                    ReasoningEffort::High => Effort::High,
                    ReasoningEffort::Xhigh => Effort::XHigh,
                    ReasoningEffort::Max => Effort::Max,
                });
            }
        }
        options
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_effort_uses_the_configured_provider_dialect() {
        let mut agent = AgentConfig {
            provider_id: "provider".into(),
            provider: "chatgpt".into(),
            model: "gpt-5.6".into(),
            api_key: String::new(),
            base_url: String::new(),
            openai_api_mode: OpenAiApiMode::default(),
            reasoning_effort: Some(ReasoningEffort::Xhigh),
            supports_reasoning_effort: true,
            supports_vision: false,
        };

        let expected =
            rig::completion::GenerationOptions::new().reasoning(rig::completion::Effort::XHigh);
        assert_eq!(agent.generation_options(), expected);
        agent.provider = "openai".into();
        agent.supports_reasoning_effort = false;
        assert_eq!(
            agent.generation_options(),
            rig::completion::GenerationOptions::new()
        );

        agent.supports_reasoning_effort = true;
        assert_eq!(agent.generation_options(), expected);

        agent.openai_api_mode = OpenAiApiMode::ChatCompletions;
        let request =
            rig::completion::CompletionRequest::new("hello").options(agent.generation_options());
        let client = rig::providers::openai::OpenAIConfig::new("test-key").client();
        let responses =
            crate::model_fixture::encoded_body(&client.responses("gpt-5.6").wire, request.clone());
        let chat = crate::model_fixture::encoded_body(&client.chat("gpt-5.6").wire, request);
        assert_eq!(responses["reasoning"]["effort"], "xhigh");
        assert_eq!(chat["reasoning_effort"], "xhigh");
    }
}
