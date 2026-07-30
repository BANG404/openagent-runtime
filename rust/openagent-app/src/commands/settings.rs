use super::*;

pub async fn get_settings(state: &AppState) -> Result<Config, String> {
    Ok(state.config.lock().await.clone())
}

pub async fn save_settings(state: &AppState, config: Config) -> Result<(), String> {
    let mut normalized = config;
    normalize_config(&mut normalized);
    config::save_config(&normalized).map_err(|e| e.to_string())?;
    *state.config.lock().await = normalized;
    let workspace = state.current_workspace.lock().await.clone();
    super::memory_drafts_agents::spawn_skill_category_persistence(
        state.events.clone(),
        state.config.clone(),
        workspace,
    );
    super::skills_files_mcp::refresh_mcp_servers(state).await
}

fn config_with_default_chat_model(mut config: Config, binding: DefaultModelBinding) -> Config {
    config.defaults.chat_model = binding;
    normalize_config(&mut config);
    config
}

fn chatgpt_auth_file_in(config_dir: &std::path::Path) -> std::path::PathBuf {
    config_dir.join("chatgpt").join("auth.json")
}

fn chatgpt_auth_file() -> Result<std::path::PathBuf, String> {
    #[cfg(target_os = "windows")]
    let config_dir = std::env::var_os("APPDATA").map(std::path::PathBuf::from);
    #[cfg(not(target_os = "windows"))]
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config"))
        });

    config_dir
        .map(|path| chatgpt_auth_file_in(&path))
        .ok_or_else(|| "Unable to resolve the ChatGPT OAuth credential path".to_string())
}

pub async fn get_chatgpt_auth_status() -> Result<bool, String> {
    let path = chatgpt_auth_file()?;
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    let record: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok(["access_token", "refresh_token"].into_iter().any(|key| {
        record
            .get(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| !value.is_empty())
    }))
}

/// Remove only Rig's local ChatGPT OAuth cache. This does not touch manually
/// configured access tokens or any Codex CLI credentials.
pub async fn logout_chatgpt() -> Result<bool, String> {
    let path = chatgpt_auth_file()?;
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

pub async fn set_default_chat_model(
    state: &AppState,
    binding: DefaultModelBinding,
) -> Result<DefaultModelBinding, String> {
    let mut config = state.config.lock().await;
    let next = config_with_default_chat_model(config.clone(), binding);
    config::save_config(&next).map_err(|e| e.to_string())?;
    let saved_binding = next.defaults.chat_model.clone();
    *config = next;
    Ok(saved_binding)
}

pub async fn save_workspace_prefs(
    state: &AppState,
    workspace: String,
    recent_workspaces: Vec<RecentWorkspace>,
) -> Result<(), String> {
    let mut config = state.config.lock().await;
    config.workspace = workspace;
    config.recent_workspaces = recent_workspaces;
    config::save_config(&config).map_err(|e| e.to_string())
}

pub async fn set_active_conversation(
    state: &AppState,
    conv_id: Option<String>,
    workspace: String,
) -> Result<(), String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        cm.set_active_conversation(workspace, conv_id)
            .await
            .map_err(|e| e.to_string())
    } else {
        Ok(())
    }
}

pub async fn get_active_conv_id(
    state: &AppState,
    workspace: String,
) -> Result<Option<String>, String> {
    let mem = state.conversation_memory.lock().await;
    if let Some(ref cm) = *mem {
        cm.get_active_conv_id(workspace)
            .await
            .map_err(|e| e.to_string())
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chatgpt_auth_file_matches_rig_cache_layout() {
        assert_eq!(
            chatgpt_auth_file_in(std::path::Path::new("config-root")),
            std::path::Path::new("config-root")
                .join("chatgpt")
                .join("auth.json")
        );
    }

    #[test]
    fn default_chat_model_update_keeps_other_defaults() {
        let mut config = Config::default();
        config.providers = vec![ProviderConfig {
            id: "provider-a".into(),
            name: "Provider A".into(),
            provider: "openai".into(),
            api_key: "test-key".into(),
            base_url: "https://example.com/v1".into(),
            enabled: true,
            models: vec!["chat-a".into(), "chat-b".into()],
            model_context_compaction_thresholds: Default::default(),
        }];
        config.defaults.chat_model = DefaultModelBinding {
            provider_id: "provider-a".into(),
            model: "chat-a".into(),
        };
        config.defaults.flash_model = config.defaults.chat_model.clone();

        let updated = config_with_default_chat_model(
            config,
            DefaultModelBinding {
                provider_id: "provider-a".into(),
                model: "chat-b".into(),
            },
        );

        assert_eq!(
            updated.defaults.chat_model,
            DefaultModelBinding {
                provider_id: "provider-a".into(),
                model: "chat-b".into(),
            }
        );
        assert_eq!(
            updated.defaults.flash_model,
            DefaultModelBinding {
                provider_id: "provider-a".into(),
                model: "chat-a".into(),
            }
        );
    }

    fn provider_config(provider: &str, base_url: &str) -> ProviderConfig {
        ProviderConfig {
            id: "provider-a".into(),
            name: "Provider A".into(),
            provider: provider.into(),
            api_key: "test-key".into(),
            base_url: base_url.into(),
            enabled: true,
            models: Vec::new(),
            model_context_compaction_thresholds: Default::default(),
        }
    }

    #[test]
    fn provider_model_urls_follow_native_dialects() {
        assert_eq!(
            build_provider_models_url(&provider_config("gemini", "")),
            "https://generativelanguage.googleapis.com/v1beta/models"
        );
        assert_eq!(
            build_provider_models_url(&provider_config("ollama", "http://localhost:11434/")),
            "http://localhost:11434/api/tags"
        );
        assert_eq!(
            build_provider_models_url(&provider_config("openrouter", "")),
            "https://openrouter.ai/api/v1/models"
        );
    }

    #[test]
    fn model_catalog_parser_accepts_openai_gemini_and_ollama_shapes() {
        let payload = serde_json::json!({
            "models": [
                { "name": "models/gemini-2.5-pro" },
                { "name": "llama3.2:latest" },
                { "id": "gpt-5" }
            ]
        });
        assert_eq!(
            collect_model_ids(&payload),
            vec!["gemini-2.5-pro", "gpt-5", "llama3.2:latest"]
        );
    }
}

fn provider_base_url(provider: &ProviderConfig) -> String {
    let configured = provider.base_url.trim();
    let base = if configured.is_empty() {
        crate::config::provider_default_base_url(&provider.provider)
    } else {
        configured
    };
    base.trim_end_matches('/').to_string()
}

pub(super) fn build_provider_models_url(provider: &ProviderConfig) -> String {
    let base = provider_base_url(provider);
    match provider.provider.as_str() {
        "anthropic" if base.ends_with("/v1") => format!("{base}/models"),
        "anthropic" => format!("{base}/v1/models"),
        "gemini" if base.ends_with("/v1beta") => format!("{base}/models"),
        "gemini" => format!("{base}/v1beta/models"),
        "ollama" => format!("{base}/api/tags"),
        "mistral" | "cohere" | "xai" | "together" | "hyperbolic" | "mira"
            if base.ends_with("/v1") =>
        {
            format!("{base}/models")
        }
        "mistral" | "cohere" | "xai" | "together" | "hyperbolic" | "mira" => {
            format!("{base}/v1/models")
        }
        _ => format!("{base}/models"),
    }
}

fn collect_model_ids(payload: &serde_json::Value) -> Vec<String> {
    let entries = payload
        .get("data")
        .or_else(|| payload.get("models"))
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut models = entries
        .iter()
        .filter_map(|item| {
            item.get("id")
                .or_else(|| item.get("name"))
                .and_then(serde_json::Value::as_str)
        })
        .map(|model| model.strip_prefix("models/").unwrap_or(model).to_string())
        .filter(|model| !model.trim().is_empty())
        .collect::<Vec<_>>();
    models.sort();
    models.dedup();
    models
}

fn provider_probe_result(
    runtime: &OpenAgentRuntime,
    provider: &ProviderConfig,
    discovered: impl IntoIterator<Item = String>,
) -> ProviderProbeResult {
    let mut models = provider.models.clone();
    models.extend(discovered);
    models.retain(|model| !model.trim().is_empty());
    models.sort();
    models.dedup();
    ProviderProbeResult {
        ok: true,
        message: t(runtime, "connection_successful"),
        models,
    }
}

pub(super) async fn probe_provider(
    runtime: &OpenAgentRuntime,
    provider: &ProviderConfig,
) -> Result<ProviderProbeResult, String> {
    if !crate::config::SUPPORTED_PROVIDER_TYPES.contains(&provider.provider.as_str()) {
        return Err(format!("Unsupported provider type: {}", provider.provider));
    }
    if crate::config::provider_requires_api_key(&provider.provider)
        && provider.api_key.trim().is_empty()
    {
        return Err(t(runtime, "api_key_required"));
    }

    if matches!(
        provider.provider.as_str(),
        "azure" | "perplexity" | "huggingface"
    ) {
        if provider.provider == "azure" && provider.base_url.trim().is_empty() {
            return Err("Azure OpenAI requires its resource endpoint URL".to_string());
        }
        if provider.models.is_empty() {
            return Err(format!(
                "{} does not expose a compatible model catalog; add a model name first",
                crate::config::provider_display_name(&provider.provider)
            ));
        }
        let mut result = provider_probe_result(runtime, provider, []);
        result.message = "Provider configuration accepted; model names are managed manually".into();
        return Ok(result);
    }

    if provider.provider == "chatgpt" {
        let builder = rig::providers::chatgpt::Client::builder();
        let builder = if provider.base_url.trim().is_empty() {
            builder
        } else {
            builder.base_url(provider.base_url.trim())
        };
        let client = if provider.api_key.trim().is_empty() {
            let events = runtime.state().events.clone();
            builder
                .oauth()
                .on_device_code(move |prompt| {
                    if let Err(error) = super::providers::emit_provider_auth_device_code(
                        &events,
                        &prompt.verification_uri,
                        &prompt.user_code,
                    ) {
                        tracing::warn!(%error, "failed to emit provider auth device code");
                    }
                })
                .build()
        } else {
            builder.api_key(provider.api_key.as_str()).build()
        }
        .map_err(|error| error.to_string())?;
        client
            .authorize()
            .await
            .map_err(|error| error.to_string())?;

        let models = [
            rig::providers::chatgpt::GPT_5_4,
            rig::providers::chatgpt::GPT_5_4_PRO,
            rig::providers::chatgpt::GPT_5_3_CODEX,
            rig::providers::chatgpt::GPT_5_3_CODEX_SPARK,
            rig::providers::chatgpt::GPT_5_3_INSTANT,
            rig::providers::chatgpt::GPT_5_3_CHAT_LATEST,
        ]
        .into_iter()
        .map(str::to_string);
        return Ok(provider_probe_result(runtime, provider, models));
    }

    let client = reqwest::Client::new();
    let url = build_provider_models_url(provider);
    let response = match provider.provider.as_str() {
        "anthropic" => client
            .get(url)
            .header("x-api-key", provider.api_key.trim())
            .header("anthropic-version", "2023-06-01")
            .send()
            .await
            .map_err(|e| e.to_string())?,
        "gemini" => client
            .get(url)
            .query(&[("key", provider.api_key.trim())])
            .send()
            .await
            .map_err(|e| e.to_string())?,
        "llamafile" => client.get(url).send().await.map_err(|e| e.to_string())?,
        _ => {
            let request = client.get(url);
            let request = if provider.api_key.trim().is_empty() {
                request
            } else {
                request.bearer_auth(provider.api_key.trim())
            };
            request.send().await.map_err(|e| e.to_string())?
        }
    };

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(format!("Provider request failed ({status}): {body}"));
    }

    let payload: serde_json::Value = response.json().await.map_err(|e| e.to_string())?;
    let models = collect_model_ids(&payload);
    if models.is_empty() && provider.models.is_empty() {
        return Err("Provider returned no models; add a model name manually".to_string());
    }
    Ok(provider_probe_result(runtime, provider, models))
}

pub async fn test_provider_connection(
    runtime: &OpenAgentRuntime,
    request: ProviderProbeRequest,
) -> Result<ProviderProbeResult, String> {
    probe_provider(runtime, &request.provider).await
}

pub async fn fetch_provider_models(
    runtime: &OpenAgentRuntime,
    request: ProviderProbeRequest,
) -> Result<Vec<String>, String> {
    let result = probe_provider(runtime, &request.provider).await?;
    Ok(result.models)
}
