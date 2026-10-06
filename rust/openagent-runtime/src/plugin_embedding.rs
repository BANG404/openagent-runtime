//! Bounded access to the Runtime's already-loaded local encoder. No resource
//! installation, filesystem reads selected by plugins, or provider fallback.
use crate::embedding::{MODEL_DIMENSIONS, MODEL_ID, MODEL_VERSION};
use crate::state::OpenAgentRuntime;
use openagent_protocol::{PluginEmbeddingRequest, PluginEmbeddingResponse, PluginEmbeddingStatus};
use serde_json::Value;
use std::sync::Arc;

const MAX_TEXTS: usize = 32;
const MAX_TEXT_BYTES: usize = 8 * 1024;
const MAX_TOTAL_BYTES: usize = 64 * 1024;

fn parse_request(mut args: Value) -> Result<PluginEmbeddingRequest, String> {
    args.as_object_mut()
        .ok_or("Embedding arguments must be an object")?
        .remove("plugin_id");
    let request: PluginEmbeddingRequest = serde_json::from_value(args)
        .map_err(|error| format!("Invalid embedding request: {error}"))?;
    if request.texts.is_empty() || request.texts.len() > MAX_TEXTS {
        return Err(format!("Embedding requires 1..{MAX_TEXTS} texts"));
    }
    let mut total = 0;
    for text in &request.texts {
        if text.trim().is_empty() || text.len() > MAX_TEXT_BYTES {
            return Err(format!(
                "Embedding text must be non-blank and at most {MAX_TEXT_BYTES} UTF-8 bytes"
            ));
        }
        total += text.len();
    }
    if total > MAX_TOTAL_BYTES {
        return Err(format!(
            "Embedding batch exceeds {MAX_TOTAL_BYTES} UTF-8 bytes"
        ));
    }
    Ok(request)
}

async fn require_active_plugin(runtime: &OpenAgentRuntime, plugin: &str) -> Result<(), String> {
    let state = runtime.state();
    if !crate::config::agent_plugin_enabled(&*state.config.lock().await, plugin) {
        return Err("Agent Plugin is disabled".into());
    }
    let roots = state
        .agent_plugin_roots
        .as_ref()
        .ok_or("No installed plugin roots")?;
    if !crate::agent_plugins::load_installed_plugins(&roots.packages, &roots.data)
        .await
        .into_iter()
        .any(|loaded| loaded.summary.id == plugin && loaded.summary.error.is_none())
    {
        return Err("Agent Plugin is not installed or compatible".into());
    }
    Ok(())
}

pub(crate) async fn execute(
    runtime: &Arc<OpenAgentRuntime>,
    plugin: &str,
    operation: &str,
    args: Value,
) -> Result<Value, String> {
    require_active_plugin(runtime, plugin).await?;
    let state = runtime.state();
    let model = state.embedding_model.lock().await.clone();
    if operation == "embedding.status" {
        if args
            .as_object()
            .is_none_or(|object| object.keys().any(|key| key != "plugin_id"))
        {
            return Err("Embedding status accepts no arguments".into());
        }
        return serde_json::to_value(PluginEmbeddingStatus {
            version: 1,
            supported: true,
            ready: model.is_some(),
            model_id: MODEL_ID.into(),
            model_version: MODEL_VERSION.into(),
            dimensions: MODEL_DIMENSIONS,
            max_texts: MAX_TEXTS,
            max_text_bytes: MAX_TEXT_BYTES,
            max_total_bytes: MAX_TOTAL_BYTES,
        })
        .map_err(|error| error.to_string());
    }
    let request = parse_request(args)?;
    let model = model.ok_or(
        "Runtime embedding model is not ready; prepare the model through the host's resource setup",
    )?;
    let permit = state
        .plugin_bridge
        .embedding_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| "Runtime plugin embedding is busy; retry later")?;
    let count = request.texts.len();
    let vectors = tokio::task::spawn_blocking(move || {
        // Retain the permit in the worker, including after caller cancellation.
        let _permit = permit;
        model
            .embed(request.texts, Some(MAX_TEXTS))
            .map_err(|error| format!("Runtime embedding inference failed: {error}"))
    })
    .await
    .map_err(|error| format!("Runtime embedding worker failed: {error}"))??;
    if vectors.len() != count
        || vectors.iter().any(|vector| {
            vector.len() != MODEL_DIMENSIONS || vector.iter().any(|value| !value.is_finite())
        })
    {
        return Err("Runtime embedding returned invalid vectors".into());
    }
    serde_json::to_value(PluginEmbeddingResponse {
        version: 1,
        model_id: MODEL_ID.into(),
        model_version: MODEL_VERSION.into(),
        dimensions: MODEL_DIMENSIONS,
        vectors,
    })
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_bounds_count_utf8_and_preserve_input_order() {
        let request =
            parse_request(json!({"plugin_id":"demo","texts":[" first ","中文"]})).unwrap();
        assert_eq!(request.texts, [" first ", "中文"]);
        for args in [
            json!({}),
            json!({"texts":[]}),
            json!({"texts":[" "]}),
            json!({"texts":[1]}),
            json!({"texts":["ok"],"model":"other"}),
            json!({"texts":vec!["a";MAX_TEXTS+1]}),
            json!({"texts":["中".repeat(MAX_TEXT_BYTES/3+1)]}),
            json!({"texts":vec!["x".repeat(MAX_TEXT_BYTES);9]}),
        ] {
            assert!(parse_request(args).is_err());
        }
        assert!(parse_request(json!({"texts":vec!["x".repeat(MAX_TEXT_BYTES);8]})).is_ok());
    }

    pub(super) async fn fixture() -> (tempfile::TempDir, Arc<OpenAgentRuntime>) {
        let temp = tempfile::tempdir().unwrap();
        let roots = crate::agent_plugins::AgentPluginRoots::under(temp.path());
        let package = roots.packages.join("demo");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("plugin.json"), json!({"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"demo","version":"1.0.0"}).to_string()).unwrap();
        let runtime = OpenAgentRuntime::builder(crate::config::Config::default())
            .agent_plugin_roots(roots)
            .build()
            .unwrap()
            .runtime;
        (temp, runtime)
    }

    #[tokio::test]
    async fn status_and_missing_model_do_not_install_resources() {
        let (_temp, runtime) = fixture().await;
        let status = execute(&runtime, "demo", "embedding.status", json!({}))
            .await
            .unwrap();
        assert_eq!(status["supported"], true);
        assert_eq!(status["ready"], false);
        assert_eq!(status["dimensions"], MODEL_DIMENSIONS);
        let error = execute(
            &runtime,
            "demo",
            "embedding.embed",
            json!({"texts":["hello"]}),
        )
        .await
        .unwrap_err();
        assert!(error.contains("not ready"));
        assert!(runtime.state().embedding_model.lock().await.is_none());
        runtime
            .state()
            .config
            .lock()
            .await
            .agent_plugins_enabled
            .insert("demo".into(), false);
        assert!(execute(&runtime, "demo", "embedding.status", json!({}))
            .await
            .unwrap_err()
            .contains("disabled"));
        assert!(execute(&runtime, "foreign", "embedding.status", json!({}))
            .await
            .is_err());
        runtime
            .state()
            .config
            .lock()
            .await
            .agent_plugins_enabled
            .insert("demo".into(), true);
        let manifest = runtime
            .state()
            .agent_plugin_roots
            .as_ref()
            .unwrap()
            .packages
            .join("demo/plugin.json");
        std::fs::write(&manifest, json!({"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"demo","version":"1.0.0","extensions":{"openagent":{"compatibility":{"plugin_protocol":{"min":2,"max":2}}}}}).to_string()).unwrap();
        assert!(execute(&runtime, "demo", "embedding.status", json!({}))
            .await
            .unwrap_err()
            .contains("compatible"));
        std::fs::remove_file(manifest).unwrap();
        assert!(execute(&runtime, "demo", "embedding.status", json!({}))
            .await
            .unwrap_err()
            .contains("not installed"));
    }

    #[tokio::test]
    #[ignore = "requires OPENAGENT_TEST_EMBEDDING_MODEL_DIR pointing to the verified bundled model"]
    async fn bundled_model_inference_through_authenticated_plugin_http() {
        let (_temp, runtime) = fixture().await;
        let directory =
            std::env::var("OPENAGENT_TEST_EMBEDDING_MODEL_DIR").expect("verified model path");
        let model = crate::embedding::load_bundled_model(directory.into()).unwrap();
        *runtime.state().embedding_model.lock().await = Some(Arc::new(model));
        let bridge = runtime
            .state()
            .plugin_bridge
            .ensure_started(Some(runtime.clone()))
            .unwrap();
        let token = bridge
            .environment("demo")
            .into_iter()
            .find(|(name, _)| name == "OPENAGENT_PLUGIN_HOST_TOKEN")
            .unwrap()
            .1;
        let client = reqwest::Client::new();
        let request = json!({"operation":"embedding.embed","args":{"texts":["a small cat","a small cat","the stars in the sky"]}});
        assert_eq!(
            client
                .post(&bridge.url)
                .json(&request)
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::UNAUTHORIZED
        );
        let forged = client.post(&bridge.url).bearer_auth(&token).json(&json!({"operation":"embedding.embed","args":{"plugin_id":"foreign","texts":["test"]}})).send().await.unwrap();
        assert_eq!(forged.status(), reqwest::StatusCode::UNAUTHORIZED);
        let result: Value = client
            .post(&bridge.url)
            .bearer_auth(&token)
            .json(&request)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["ok"], true, "{result}");
        let result: PluginEmbeddingResponse =
            serde_json::from_value(result["result"].clone()).unwrap();
        assert_eq!(result.vectors.len(), 3);
        assert_eq!(result.vectors[0], result.vectors[1]);
        assert_ne!(result.vectors[0], result.vectors[2]);
        assert!(result
            .vectors
            .iter()
            .all(|vector| vector.len() == MODEL_DIMENSIONS
                && vector.iter().all(|value| value.is_finite())));
        let _held = runtime
            .state()
            .plugin_bridge
            .embedding_slots
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        assert!(execute(
            &runtime,
            "demo",
            "embedding.embed",
            json!({"texts":["hello"]})
        )
        .await
        .unwrap_err()
        .contains("busy"));
    }
}
