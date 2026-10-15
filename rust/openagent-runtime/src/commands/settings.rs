use super::*;

pub async fn get_settings(state: &AppState) -> Result<Config, String> {
    Ok(state.config.lock().await.clone())
}

pub(super) async fn update_config<R: Send + 'static>(
    state: &AppState,
    update: impl FnOnce(&mut Config) -> Result<R, String> + Send + 'static,
) -> Result<(Config, R), String> {
    let _persistence = state.config_persistence_lock.lock().await;
    let fallback = state.config.lock().await.clone();
    let (next, result) =
        tokio::task::spawn_blocking(move || config::update_config(fallback, update))
            .await
            .map_err(|error| format!("configuration writer task failed: {error}"))??;
    *state.config.lock().await = next.clone();
    Ok((next, result))
}

fn merge_config_value(
    base: Option<&serde_json::Value>,
    current: Option<&serde_json::Value>,
    incoming: Option<&serde_json::Value>,
    path: &str,
    conflicts: &mut Vec<String>,
) -> Option<serde_json::Value> {
    if incoming == base {
        return current.cloned();
    }
    if current == base || incoming == current {
        return incoming.cloned();
    }

    if let (
        Some(serde_json::Value::Object(base)),
        Some(serde_json::Value::Object(current)),
        Some(serde_json::Value::Object(incoming)),
    ) = (base, current, incoming)
    {
        let keys = base
            .keys()
            .chain(current.keys())
            .chain(incoming.keys())
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        let mut merged = serde_json::Map::new();
        for key in keys {
            let child_path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            if let Some(value) = merge_config_value(
                base.get(&key),
                current.get(&key),
                incoming.get(&key),
                &child_path,
                conflicts,
            ) {
                merged.insert(key, value);
            }
        }
        return Some(serde_json::Value::Object(merged));
    }

    conflicts.push(path.to_string());
    current.cloned()
}

fn merge_config(base: &Config, current: &Config, incoming: &Config) -> Result<Config, String> {
    let base = serde_json::to_value(base).map_err(|error| error.to_string())?;
    let current = serde_json::to_value(current).map_err(|error| error.to_string())?;
    let incoming = serde_json::to_value(incoming).map_err(|error| error.to_string())?;
    let mut conflicts = Vec::new();
    let merged = merge_config_value(
        Some(&base),
        Some(&current),
        Some(&incoming),
        "",
        &mut conflicts,
    )
    .expect("the root configuration is always present");
    if !conflicts.is_empty() {
        return Err(format!(
            "SETTINGS_CONFLICT: configuration changed externally at {}",
            conflicts.join(", ")
        ));
    }
    serde_json::from_value(merged).map_err(|error| error.to_string())
}

fn presentation_only_change(previous: &Config, next: &Config) -> bool {
    if previous.language == next.language
        && previous.theme == next.theme
        && previous.theme_plugin == next.theme_plugin
        && previous.theme_overrides == next.theme_overrides
    {
        return false;
    }
    let mut comparable = previous.clone();
    comparable.language.clone_from(&next.language);
    comparable.theme.clone_from(&next.theme);
    comparable.theme_plugin.clone_from(&next.theme_plugin);
    comparable.theme_overrides.clone_from(&next.theme_overrides);
    matches!((serde_json::to_value(&comparable), serde_json::to_value(next)), (Ok(previous), Ok(next)) if previous == next)
}

/// Report only schema-owned top-level field names, never values or user map keys.
fn changed_config_fields(previous: &Config, next: &Config) -> Vec<String> {
    let (Ok(serde_json::Value::Object(previous)), Ok(serde_json::Value::Object(next))) =
        (serde_json::to_value(previous), serde_json::to_value(next))
    else {
        return Vec::new();
    };
    next.keys()
        .filter(|key| previous.get(*key) != next.get(*key))
        .cloned()
        .collect()
}

pub async fn save_settings(
    state: &AppState,
    config: Config,
    base_config: Option<Config>,
) -> Result<Config, String> {
    let (saved, (presentation_only, changed_fields)) = update_config(state, move |current| {
        let previous = current.clone();
        let mut incoming = config;
        normalize_config(&mut incoming);
        *current = match base_config {
            Some(mut base) => {
                normalize_config(&mut base);
                merge_config(&base, current, &incoming)?
            }
            None => incoming,
        };
        Ok((
            presentation_only_change(&previous, current),
            changed_config_fields(&previous, current),
        ))
    })
    .await?;
    super::remote_gateway::refresh_remote_gateway_listener().await?;
    crate::tracing_setup::set_diagnostic_log_collection_enabled(
        saved.diagnostic_log_collection_enabled,
    );
    if presentation_only || changed_fields.is_empty() {
        tracing::info!(
            source = "settings_save",
            ?changed_fields,
            "MCP refresh skipped for unchanged or presentation-only configuration"
        );
        return Ok(saved);
    }
    super::skills_files_mcp::refresh_mcp_servers_with_context(
        state,
        "settings_save",
        &changed_fields,
    )
    .await?;
    super::agent_plugins::refresh_plugin_automation_hooks(state).await?;
    Ok(saved)
}

pub async fn watch_config(runtime: Arc<OpenAgentRuntime>) {
    let path = config::config_path();
    let mut last_observed = tokio::fs::read(&path).await.ok();
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(750));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        interval.tick().await;
        let observed = match tokio::fs::read(&path).await {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if last_observed.take().is_some() {
                    tracing::warn!(
                        target: "openagent::diagnostics",
                        event_name = "config_reload_failed",
                        error_kind = "missing",
                        "configuration reload failed"
                    );
                    let _ = runtime.state().events.emit(
                        "settings-reload-failed",
                        serde_json::json!({ "reason": "missing" }),
                    );
                }
                continue;
            }
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "failed to inspect configuration");
                tracing::warn!(
                    target: "openagent::diagnostics",
                    event_name = "config_reload_failed",
                    error_kind = "inspect",
                    "configuration reload failed"
                );
                continue;
            }
        };
        if last_observed.as_ref() == Some(&observed) {
            continue;
        }
        last_observed = Some(observed.clone());

        let _persistence = runtime.state().config_persistence_lock.lock().await;
        let content = match tokio::fs::read_to_string(&path).await {
            Ok(content) => content,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "failed to read changed configuration");
                tracing::warn!(
                    target: "openagent::diagnostics",
                    event_name = "config_reload_failed",
                    error_kind = "read",
                    "configuration reload failed"
                );
                continue;
            }
        };
        let mut reloaded: Config = match toml::from_str(&content) {
            Ok(config) => config,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "rejected invalid changed configuration");
                tracing::warn!(
                    target: "openagent::diagnostics",
                    event_name = "config_reload_failed",
                    error_kind = "invalid",
                    "configuration reload failed"
                );
                let _ = runtime.state().events.emit(
                    "settings-reload-failed",
                    serde_json::json!({ "reason": "invalid" }),
                );
                continue;
            }
        };
        normalize_config(&mut reloaded);
        let current = runtime.state().config.lock().await.clone();
        if serde_json::to_value(&current).ok() == serde_json::to_value(&reloaded).ok() {
            continue;
        }
        crate::tracing_setup::set_diagnostic_log_collection_enabled(
            reloaded.diagnostic_log_collection_enabled,
        );
        *runtime.state().config.lock().await = reloaded.clone();
        drop(_persistence);
        if let Err(error) = super::remote_gateway::refresh_remote_gateway_listener().await {
            tracing::warn!(%error, "failed to reconfigure remote gateway after configuration reload");
        }

        if presentation_only_change(&current, &reloaded) {
            tracing::info!(
                source = "config_watch", changed_fields = ?changed_config_fields(&current, &reloaded),
                "MCP refresh skipped for presentation-only configuration change"
            );
            let _ = runtime.state().events.emit("settings-changed", ());
            continue;
        }

        super::memory_drafts_agents::spawn_mcp_catalog_refresh(
            runtime.state().runtime_handle.clone(),
            runtime.state().model_backends.clone(),
        );
        if let Err(error) = super::skills_files_mcp::refresh_mcp_servers_with_context(
            runtime.state(),
            "config_watch",
            &changed_config_fields(&current, &reloaded),
        )
        .await
        {
            tracing::warn!(%error, "failed to refresh MCP servers after configuration reload");
        }
        if let Err(error) =
            super::agent_plugins::refresh_plugin_automation_hooks(runtime.state()).await
        {
            tracing::warn!(
                %error,
                "failed to refresh plugin automation hooks after configuration reload"
            );
        }
        // Do not project configuration values through the shared runtime event
        // bus: it can feed non-Tauri transports and the config contains secrets.
        let _ = runtime.state().events.emit("settings-changed", ());
    }
}

fn config_with_default_chat_model(mut config: Config, binding: DefaultModelBinding) -> Config {
    config.defaults.chat_model = binding;
    normalize_config(&mut config);
    config
}

fn config_with_model_reasoning_effort(
    mut config: Config,
    provider_id: &str,
    model: &str,
    effort: ReasoningEffort,
) -> Result<Config, String> {
    let provider = config
        .providers
        .iter_mut()
        .find(|provider| provider.id == provider_id && provider.enabled)
        .ok_or_else(|| "Selected model provider is unavailable".to_string())?;
    if !provider.models.iter().any(|configured| configured == model) {
        return Err("Selected model is unavailable".to_string());
    }
    if provider.provider != "chatgpt"
        && !provider
            .model_reasoning_effort_enabled
            .get(model)
            .copied()
            .unwrap_or(false)
    {
        return Err("Reasoning effort is not enabled for the selected model".to_string());
    }
    provider
        .model_reasoning_efforts
        .insert(model.to_string(), effort);
    normalize_config(&mut config);
    Ok(config)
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
    let (_, saved_binding) = update_config(state, move |config| {
        *config = config_with_default_chat_model(config.clone(), binding);
        Ok(config.defaults.chat_model.clone())
    })
    .await?;
    Ok(saved_binding)
}

pub async fn set_model_reasoning_effort(
    state: &AppState,
    provider_id: String,
    model: String,
    effort: ReasoningEffort,
) -> Result<ReasoningEffort, String> {
    let (_, saved_effort) = update_config(state, move |config| {
        *config = config_with_model_reasoning_effort(config.clone(), &provider_id, &model, effort)?;
        Ok(effort)
    })
    .await?;
    Ok(saved_effort)
}

pub async fn save_workspace_prefs(
    state: &AppState,
    workspace: String,
    recent_workspaces: Vec<RecentWorkspace>,
) -> Result<(), String> {
    update_config(state, move |config| {
        config.workspace = workspace;
        config.recent_workspaces = recent_workspaces;
        Ok(())
    })
    .await?;
    Ok(())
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
    #[test]
    fn refresh_diagnostics_report_field_names_without_configuration_values() {
        let previous = Config::default();
        let mut next = previous.clone();
        next.agent_plugins_enabled
            .insert("private-plugin-name".into(), false);
        next.agent_plugins_host_access
            .insert("private-plugin-name".into(), true);
        let fields = changed_config_fields(&previous, &next);
        assert_eq!(
            fields,
            vec!["agent_plugins_enabled", "agent_plugins_host_access"]
        );
        let diagnostics = serde_json::to_string(&fields).unwrap();
        assert!(!diagnostics.contains("private-plugin-name"));
        assert!(!diagnostics.contains("false"));
        assert!(!diagnostics.contains("true"));
        assert!(changed_config_fields(&next, &next).is_empty());
    }

    #[test]
    fn presentation_changes_preserve_connections_but_process_changes_refresh() {
        let previous = Config::default();
        let mut next = previous.clone();
        next.language = if previous.language == "en" {
            "zh"
        } else {
            "en"
        }
        .into();
        assert!(presentation_only_change(&previous, &next));
        next.theme = "dark".into();
        assert!(presentation_only_change(&previous, &next));
        next.theme_plugin = "sample-theme".into();
        next.theme_overrides.light.accent = Some("#AABBCC".into());
        next.theme_overrides.opaque_background = true;
        assert!(presentation_only_change(&previous, &next));
        next.agent_plugins_enabled.insert("example".into(), false);
        assert!(!presentation_only_change(&previous, &next));
        next = previous.clone();
        next.language = "fr".into();
        next.workspace = "another-workspace".into();
        assert!(!presentation_only_change(&previous, &next));
        assert!(!presentation_only_change(&previous, &previous));
    }
    use super::*;

    #[test]
    fn three_way_merge_preserves_independent_external_changes() {
        let base = Config::default();
        let mut current = base.clone();
        current.language = "en".into();
        let mut incoming = base.clone();
        incoming.theme = "dark".into();

        let merged = merge_config(&base, &current, &incoming).expect("merge config");

        assert_eq!(merged.language, "en");
        assert_eq!(merged.theme, "dark");
    }

    #[test]
    fn three_way_merge_rejects_overlapping_changes() {
        let base = Config::default();
        let mut current = base.clone();
        current.theme = "light".into();
        let mut incoming = base.clone();
        incoming.theme = "dark".into();

        let error = merge_config(&base, &current, &incoming).expect_err("theme must conflict");

        assert!(error.starts_with("SETTINGS_CONFLICT:"));
        assert!(error.contains("theme"));
    }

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
            openai_api_mode: crate::config::OpenAiApiMode::default(),
            enabled: true,
            models: vec!["chat-a".into(), "chat-b".into()],
            model_context_compaction_thresholds: Default::default(),
            model_context_windows: Default::default(),
            model_reasoning_efforts: Default::default(),
            model_reasoning_effort_enabled: Default::default(),
            model_vision_enabled: Default::default(),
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

    #[test]
    fn reasoning_effort_update_is_scoped_to_a_chatgpt_model() {
        let mut config = Config::default();
        config.providers = vec![ProviderConfig {
            id: "chatgpt".into(),
            name: "ChatGPT OAuth".into(),
            provider: "chatgpt".into(),
            api_key: String::new(),
            base_url: String::new(),
            openai_api_mode: crate::config::OpenAiApiMode::default(),
            enabled: true,
            models: vec!["gpt-5.6".into()],
            model_context_compaction_thresholds: Default::default(),
            model_context_windows: Default::default(),
            model_reasoning_efforts: Default::default(),
            model_reasoning_effort_enabled: Default::default(),
            model_vision_enabled: Default::default(),
        }];

        let updated =
            config_with_model_reasoning_effort(config, "chatgpt", "gpt-5.6", ReasoningEffort::Max)
                .expect("save reasoning effort");

        assert_eq!(
            updated.providers[0].model_reasoning_efforts.get("gpt-5.6"),
            Some(&ReasoningEffort::Max)
        );
    }

    fn provider_config(provider: &str, base_url: &str) -> ProviderConfig {
        ProviderConfig {
            id: "provider-a".into(),
            name: "Provider A".into(),
            provider: provider.into(),
            api_key: "test-key".into(),
            base_url: base_url.into(),
            openai_api_mode: crate::config::OpenAiApiMode::default(),
            enabled: true,
            models: Vec::new(),
            model_context_compaction_thresholds: Default::default(),
            model_context_windows: Default::default(),
            model_reasoning_efforts: Default::default(),
            model_reasoning_effort_enabled: Default::default(),
            model_vision_enabled: Default::default(),
        }
    }

    #[test]
    fn openai_model_catalog_uses_the_same_api_root_as_inference() {
        for base_url in [
            "https://example.com",
            " https://example.com/v1/ ",
            "https://example.com/v1/responses/",
            "https://example.com/v1/chat/completions",
            "https://example.com/v1/models",
        ] {
            let mut provider = provider_config("openai", base_url);
            for mode in [
                crate::config::OpenAiApiMode::Responses,
                crate::config::OpenAiApiMode::ChatCompletions,
            ] {
                provider.openai_api_mode = mode;
                assert_eq!(
                    build_provider_models_url(&provider),
                    "https://example.com/v1/models",
                    "catalog URL for {base_url} in {mode:?}"
                );
            }
        }
        assert_eq!(
            build_provider_models_url(&provider_config("openai", "")),
            "https://api.openai.com/v1/models"
        );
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

    #[tokio::test]
    async fn openai_detection_and_fetch_request_the_normalized_catalog_endpoint() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new().route(
            "/v1/models",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer test-key");
                axum::Json(serde_json::json!({"data": [{"id": "catalog-model"}]}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let storage = tempfile::tempdir().unwrap();
        let runtime = OpenAgentRuntime::builder(Config::default())
            .sqlite_store(storage.path())
            .unwrap()
            .build()
            .unwrap()
            .runtime;
        for suffix in [
            "",
            "/v1/",
            "/v1/responses",
            "/v1/chat/completions/",
            "/v1/models",
        ] {
            let provider = provider_config("openai", &format!("{base}{suffix}"));
            let result = test_provider_connection(
                &runtime,
                ProviderProbeRequest {
                    provider: provider.clone(),
                },
            )
            .await
            .unwrap();
            assert!(result.ok);
            assert_eq!(result.models, ["catalog-model"]);
            assert_eq!(
                fetch_provider_models(&runtime, ProviderProbeRequest { provider })
                    .await
                    .unwrap(),
                ["catalog-model"]
            );
        }
        server.abort();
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
        "openai" => format!(
            "{}/models",
            crate::config::normalize_openai_base_url(&provider.base_url)
        ),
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
