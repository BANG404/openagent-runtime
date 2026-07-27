mod chat_lifecycle;
mod checkpoint;
mod commands;
mod config;
mod context;
mod context_compaction;
mod conversation_memory;
mod goal;
mod html_preview_protocol;
mod mcp;
mod skills;
mod state;
mod structured_output;
mod sub_agent;
mod terminal;
mod tool_approval;
mod tools;
mod tracing_setup;
mod wsl;

use commands::*;
use config::{ensure_global_memory, load_config};
use conversation_memory::ConversationMemory;
use openagent_runtime::RuntimeEventBus;
use state::{
    AppState, ChatCancellation, HtmlPreviewRoots, InterruptChannels, OpenAgentRuntime, RuntimeHost,
    SharedRuntimeHandle,
};
use std::collections::HashMap;
use std::sync::Arc;
use tauri::{Emitter, Manager};
use tokio::sync::Mutex;

struct TauriRuntimeHost {
    app: tauri::AppHandle,
}

impl RuntimeHost for TauriRuntimeHost {
    fn translate(&self, key: &str, fallback: &str) -> String {
        use tauri_plugin_i18n::PluginI18nExt;

        self.app
            .i18n()
            .translate(key)
            .filter(|translated| *translated != key)
            .unwrap_or(fallback)
            .to_string()
    }
}

#[cfg(all(test, windows))]
unsafe extern "C" {
    fn openagent_link_windows_test_manifest();
}

#[cfg(all(test, windows))]
#[test]
fn windows_test_harness_uses_common_controls_v6() {
    // Referencing the helper pulls its MSVC manifest-dependency directive into
    // the lib-test executable before Windows resolves TaskDialogIndirect.
    unsafe { openagent_link_windows_test_manifest() };
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    run_with_mode(false);
}

/// Run the real backend and authenticated development API without revealing or
/// initializing the desktop UI. This is intended for agent integration tests:
/// it does not start Vite, create the Inspector window, restore scheduled
/// hooks, or reveal the configured hidden main window.
pub fn run_agent_server() {
    run_with_mode(true);
}

fn run_with_mode(agent_server: bool) {
    let startup_started_at = std::time::Instant::now();
    let is_workspace_window = commands::is_workspace_window_process();
    let config = load_config().unwrap_or_else(|e| {
        eprintln!("[openagent] Failed to load config, using defaults: {e}");
        Default::default()
    });
    let _ = ensure_global_memory();
    if let Err(error) = skills::ensure_default_skills() {
        eprintln!("[openagent] Failed to install default skills: {error}");
    }

    let cm = ConversationMemory::try_new(config::config_dir())
        .map_err(|e| eprintln!("[openagent] ConversationMemory init failed: {e}"))
        .ok();

    let initial_locale = config.language.clone();
    let web_search_enabled = config.web_search.is_configured();
    let config_arc = Arc::new(Mutex::new(config));
    let initial_workspace = agent_server
        .then(get_workspace_launch_context)
        .and_then(|context| context.workspace)
        .filter(|workspace| !workspace.is_empty());
    let workspace_arc: tools::WorkspaceArc = Arc::new(Mutex::new(initial_workspace));
    let interrupt_channels: InterruptChannels = Arc::new(Mutex::new(HashMap::new()));
    let runtime_handle = SharedRuntimeHandle::default();
    let terminal_sessions: terminal::TerminalSessions = Arc::new(Mutex::new(HashMap::new()));
    let terminal_approval_grants: terminal::TerminalApprovalGrants =
        Arc::new(Mutex::new(std::collections::HashSet::new()));
    let html_preview_roots: HtmlPreviewRoots = Arc::new(std::sync::RwLock::new(HashMap::new()));

    // Create these Arcs before building the tool server so delegated roles can share them.
    let cm_arc: Arc<Mutex<Option<ConversationMemory>>> = Arc::new(Mutex::new(cm));
    let embedding_model: state::EmbeddingModel = Arc::new(Mutex::new(None));
    let cancel_flags = Arc::new(Mutex::new(HashMap::<String, Arc<ChatCancellation>>::new()));

    let tool_server = mcp::build_base_tool_server(
        config_arc.clone(),
        workspace_arc.clone(),
        interrupt_channels.clone(),
        runtime_handle.clone(),
        terminal_sessions.clone(),
        terminal_approval_grants.clone(),
        cm_arc.clone(),
        embedding_model.clone(),
        false,
        web_search_enabled,
        cancel_flags.clone(),
    );
    let recall_tool_server = mcp::build_base_tool_server(
        config_arc.clone(),
        workspace_arc.clone(),
        interrupt_channels.clone(),
        runtime_handle.clone(),
        terminal_sessions.clone(),
        terminal_approval_grants.clone(),
        cm_arc.clone(),
        embedding_model.clone(),
        true,
        web_search_enabled,
        cancel_flags.clone(),
    );
    let app_state = AppState::new(
        RuntimeEventBus::default(),
        config_arc,
        cm_arc,
        embedding_model,
        tool_server,
        recall_tool_server,
        workspace_arc,
        html_preview_roots.clone(),
        interrupt_channels,
        cancel_flags,
        runtime_handle.clone(),
        terminal_sessions,
        terminal_approval_grants,
    );

    let runtime = Arc::new(OpenAgentRuntime::new(app_state.clone()));
    assert!(
        runtime_handle.set(&runtime),
        "runtime handle must only be initialized once"
    );

    let protocol_roots = html_preview_roots;
    let builder = tauri::Builder::default()
        .register_asynchronous_uri_scheme_protocol(
            html_preview_protocol::SCHEME,
            move |_context, request, responder| {
                let roots = protocol_roots.clone();
                tauri::async_runtime::spawn(async move {
                    responder.respond(html_preview_protocol::serve(request, roots).await);
                });
            },
        )
        .plugin(tauri_plugin_i18n::init(Some(initial_locale)));

    #[cfg(desktop)]
    let builder = if agent_server {
        builder
    } else {
        builder.plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
    };

    #[cfg(desktop)]
    let builder = if agent_server {
        builder
    } else {
        builder.plugin(tauri_plugin_updater::Builder::new().build())
    };

    let mut context = tauri::generate_context!();
    if agent_server {
        context.config_mut().app.windows.clear();
    }

    builder
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(app_state)
        .manage(runtime)
        .setup(move |app| {
            // init_tracing() spawns a background Tokio task (batch exporter). The
            // .setup() callback runs on the main thread which is not a Tokio worker
            // thread, so we use block_on to enter the runtime context before calling it.
            tauri::async_runtime::block_on(async {
                tracing_setup::init_tracing();
            });
            tracing::info!(
                target: "openagent::startup",
                elapsed_ms = startup_started_at.elapsed().as_millis() as u64,
                "Tauri setup started"
            );

            // Keep diagnostics alongside the application without shipping an
            // inspector surface in release builds. The frontend route is also
            // guarded by import.meta.env.DEV.
            #[cfg(debug_assertions)]
            {
                if !is_workspace_window {
                    if let Err(error) = start_dev_api(app.handle().clone()) {
                        tracing::warn!(%error, "OpenAgent dev API did not start");
                    }
                    if !agent_server {
                        tauri::WebviewWindowBuilder::new(
                            app,
                            "debug",
                            tauri::WebviewUrl::App("/?dev-inspector=1".into()),
                        )
                        .title("OpenAgent Dev Inspector")
                        .inner_size(980.0, 760.0)
                        .min_inner_size(720.0, 520.0)
                        .build()?;
                    }
                }
            }

            // Publish the AppHandle to anything that needs to emit events to the
            // frontend from outside a command (e.g. AskUserTool).
            let state = app.state::<AppState>();
            let runtime = app.state::<Arc<OpenAgentRuntime>>();
            let _ = runtime.set_host(Arc::new(TauriRuntimeHost {
                app: app.handle().clone(),
            }));
            let mut runtime_events = state.event_bus.subscribe();
            let event_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    match runtime_events.recv().await {
                        Ok(event) => {
                            if let Err(error) = event_app.emit(&event.name, event.payload) {
                                tracing::warn!(
                                    event = %event.name,
                                    %error,
                                    "failed to project runtime event to Tauri"
                                );
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(
                                skipped,
                                "Tauri runtime-event adapter lagged behind"
                            );
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            if !is_workspace_window {
                if let Err(error) = start_remote_gateway(app.handle().clone()) {
                    tracing::warn!(%error, "OpenAgent remote gateway did not start");
                }
            }
            if !agent_server {
                let startup_window_revealed = state.startup_window_revealed.clone();
                let startup_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    if !startup_window_revealed.load(std::sync::atomic::Ordering::Acquire) {
                        if let Some(window) = startup_app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                });
            }
            if !agent_server && !is_workspace_window {
                let restore_runtime = runtime.inner().clone();
                tauri::async_runtime::spawn(async move {
                    match tools::restore_scheduled_chat_hooks(restore_runtime).await {
                        Ok(count) if count > 0 => {
                            tracing::info!(target: "openagent::app", count, "restored scheduled chat hooks");
                        }
                        Ok(_) => {}
                        Err(e) => tracing::error!(target: "openagent::app", error = %e, "scheduled chat hook restoration failed"),
                    }
                });
            }
            // MCP transports may spawn subprocesses or establish network
            // connections. Keep all of that work off Tauri's main-thread setup
            // path so the webview can begin bootstrapping immediately.
            let startup_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let state = startup_app.state::<AppState>();
                let config = state.config.lock().await.clone();
                let tool_server = state.tool_server.lock().await.clone();
                let recall_tool_server = state.recall_tool_server.lock().await.clone();
                let mcp_handles = mcp::connect_mcp_servers(
                    &config.mcp.servers,
                    &[tool_server, recall_tool_server],
                );
                *state.mcp_join_handles.lock().await = mcp_handles;
                tracing::info!(
                    target: "openagent::startup",
                    elapsed_ms = startup_started_at.elapsed().as_millis() as u64,
                    "MCP connections scheduled"
                );
            });

            if !agent_server {
                // Initialize embedding model in the background so the app starts instantly.
                // The model (~100 MB) is cached in the system's HuggingFace cache dir after
                // first download. Hybrid memory search gracefully falls back to keyword +
                // time scoring while the model is loading.
                let em = app.state::<AppState>().embedding_model.clone();
                tauri::async_runtime::spawn(async move {
                    let result = tokio::task::spawn_blocking(|| {
                        use fastembed::{EmbeddingModel, InitOptions, TextEmbedding};
                        TextEmbedding::try_new(
                            InitOptions::new(EmbeddingModel::AllMiniLML6V2)
                                .with_show_download_progress(false),
                        )
                        .map(Arc::new)
                    })
                    .await;

                    match result {
                        Ok(Ok(model)) => {
                            *em.lock().await = Some(model);
                            tracing::info!(target: "openagent::app", "embedding model ready");
                        }
                        Ok(Err(e)) => tracing::error!(target: "openagent::app", error = %e, "embedding model initialization failed"),
                        Err(e) => tracing::error!(target: "openagent::app", error = %e, "embedding task failed"),
                    }
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            save_settings,
            set_default_chat_model,
            test_provider_connection,
            fetch_provider_models,
            set_workspace,
            get_workspace_context,
            get_remote_gateway_status,
            rotate_remote_gateway_pairing_code,
            list_wsl_distributions,
            get_wsl_home,
            resolve_wsl_workspace,
            get_startup_bootstrap,
            get_workspace_launch_context,
            open_workspace_window,
            get_conversation_workspace,
            clear_conversation,
            submit_agent_input,
            get_agent_commands,
            resolve_agent_input,
            debug_create_context_compaction_diagnostic,
            resume_interrupted_chat,
            cancel_chat_message,
            set_chat_queue_pending,
            debug_disconnect_model_requests,
            inspector_database_overview,
            inspector_table_data,
            trigger_memory_agent,
            get_memory_status,
            trigger_flash_agent,
            get_flash_status,
            list_scheduled_chat_hooks,
            cancel_scheduled_chat_hook,
            schedule_chat_hook,
            get_memory,
            save_memory,
            export_memory_backup,
            import_memory_backup,
            clear_memory,
            get_agent_memories,
            delete_agent_memory,
            list_agent_roles,
            save_agent_role,
            delete_agent_role,
            list_project_drafts,
            ensure_project_drafts_dir,
            get_project_draft,
            save_project_draft,
            delete_project_draft,
            get_design_document,
            save_design_document,
            get_system_locale,
            list_skills,
            get_skill_content,
            save_skill_content,
            create_skill,
            delete_skill,
            get_skills_dir,
            open_path,
            read_html_preview_file,
            read_text_file,
            read_workspace_text_snippet,
            resolve_workspace_media_source,
            save_download_file,
            get_mcp_servers,
            save_mcp_servers,
            test_mcp_server,
            refresh_mcp_servers,
            get_conversations,
            get_conversation_page,
            get_conversation_meta,
            get_child_conversations,
            create_conversation,
            update_conversation,
            create_branch,
            get_branches,
            set_branch_head,
            delete_conversation,
            get_task_traces,
            get_latest_checkpoint,
            get_checkpoint_metas,
            get_renderable_checkpoints,
            rollback_to_checkpoint,
            restore_agent_history,
            get_file_changes,
            revert_file_change,
            revert_file_change_keep,
            apply_file_change_forward,
            submit_interrupt_response,
            save_workspace_prefs,
            set_active_conversation,
            get_active_conv_id,
            set_active_branch_tip,
            get_active_branch_tip,
            list_workspace_files,
            save_pasted_attachment,
            materialize_attachment_blob,
            repair_attachment_blob,
            repair_attachment_blob_content,
            read_attachment_preview,
            restart_app,
            quit_app,
            reveal_main_window,
        ])
        .run(context)
        .expect("error while running tauri application");

    // Flush remaining spans before the process exits. Must be called here while
    // tauri::async_runtime (a global Tokio runtime) is still alive, because the
    // BatchSpanProcessor needs an async context to export the final HTTP batch.
    tracing_setup::shutdown_tracing();
}
