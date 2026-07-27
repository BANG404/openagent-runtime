use super::*;

#[tauri::command]
pub async fn get_settings(state: State<'_, AppState>) -> Result<Config, String> {
    Ok(state.config.lock().await.clone())
}

#[tauri::command]
pub async fn save_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    config: Config,
) -> Result<(), String> {
    let mut normalized = config;
    normalize_config(&mut normalized);
    config::save_config(&normalized).map_err(|e| e.to_string())?;
    *state.config.lock().await = normalized;
    let workspace = state.current_workspace.lock().await.clone();
    super::memory_drafts_agents::spawn_skill_category_persistence(
        app,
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

#[tauri::command]
pub async fn set_default_chat_model(
    state: State<'_, AppState>,
    binding: DefaultModelBinding,
) -> Result<DefaultModelBinding, String> {
    let mut config = state.config.lock().await;
    let next = config_with_default_chat_model(config.clone(), binding);
    config::save_config(&next).map_err(|e| e.to_string())?;
    let saved_binding = next.defaults.chat_model.clone();
    *config = next;
    Ok(saved_binding)
}

#[tauri::command]
pub async fn save_workspace_prefs(
    state: State<'_, AppState>,
    workspace: String,
    recent_workspaces: Vec<RecentWorkspace>,
) -> Result<(), String> {
    let mut config = state.config.lock().await;
    config.workspace = workspace;
    config.recent_workspaces = recent_workspaces;
    config::save_config(&config).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn set_active_conversation(
    state: State<'_, AppState>,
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

#[tauri::command]
pub async fn get_active_conv_id(
    state: State<'_, AppState>,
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
}

pub(super) fn build_openai_models_url(base_url: &str) -> String {
    format!(
        "{}/models",
        crate::config::normalize_openai_base_url(base_url)
    )
}

pub(super) async fn probe_provider(
    app: &AppHandle,
    provider: &ProviderConfig,
) -> Result<ProviderProbeResult, String> {
    if provider.api_key.trim().is_empty() {
        return Err(t(app, "api_key_required"));
    }

    let client = reqwest::Client::new();
    match provider.provider.as_str() {
        "anthropic" => {
            let response = client
                .get("https://api.anthropic.com/v1/models")
                .header("x-api-key", provider.api_key.trim())
                .header("anthropic-version", "2023-06-01")
                .send()
                .await
                .map_err(|e| e.to_string())?;

            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(format!("Anthropic request failed ({status}): {body}"));
            }

            let payload: AnthropicModelList = response.json().await.map_err(|e| e.to_string())?;
            let models = payload
                .data
                .into_iter()
                .map(|item| item.id)
                .collect::<Vec<_>>();
            Ok(ProviderProbeResult {
                ok: true,
                message: t(app, "connection_successful"),
                models,
            })
        }
        "openai" => {
            let url = build_openai_models_url(&provider.base_url);
            let response = client
                .get(url)
                .bearer_auth(provider.api_key.trim())
                .send()
                .await
                .map_err(|e| e.to_string())?;

            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(format!("Provider request failed ({status}): {body}"));
            }

            let payload: OpenAiModelList = response.json().await.map_err(|e| e.to_string())?;
            let models = payload
                .data
                .into_iter()
                .map(|item| item.id)
                .collect::<Vec<_>>();
            Ok(ProviderProbeResult {
                ok: true,
                message: t(app, "connection_successful"),
                models,
            })
        }
        other => Err(format!("Unsupported provider type: {other}")),
    }
}

#[tauri::command]
pub async fn test_provider_connection(
    app: AppHandle,
    request: ProviderProbeRequest,
) -> Result<ProviderProbeResult, String> {
    probe_provider(&app, &request.provider).await
}

#[tauri::command]
pub async fn fetch_provider_models(
    app: AppHandle,
    request: ProviderProbeRequest,
) -> Result<Vec<String>, String> {
    let result = probe_provider(&app, &request.provider).await?;
    Ok(result.models)
}
