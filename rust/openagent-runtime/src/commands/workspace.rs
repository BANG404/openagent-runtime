use super::*;
use std::io::Write;
use std::process::{Child, Stdio};
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::OnceCell;

static WORKSPACE_WINDOW_ENDPOINT: OnceCell<Arc<WorkspaceWindowEndpoint>> = OnceCell::const_new();
static CHILD_WORKSPACE_WINDOWS: LazyLock<StdMutex<Vec<Child>>> =
    LazyLock::new(|| StdMutex::new(Vec::new()));

const PARENT_CONTROLLED_WORKSPACE_WINDOW_ARG: &str =
    "--openagent-parent-controlled-workspace-window";

#[derive(Clone, Deserialize, Serialize, Default)]
pub struct WorkspaceLaunchContext {
    pub workspace: Option<String>,
    pub conversation_id: Option<String>,
    pub message_id: Option<String>,
    pub new_conversation: bool,
}

#[derive(Deserialize)]
pub struct QuickChatSubmission {
    pub workspace: String,
    pub text: String,
    pub attachments: Vec<String>,
    pub model_binding: Option<openagent_protocol::ChatModelBinding>,
    pub role_id: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct WorkspaceWindowRegistration {
    workspace: String,
    port: u16,
    pid: u32,
    token: String,
}

struct WorkspaceWindowEndpoint {
    port: u16,
    token: String,
    registration: StdMutex<Option<(PathBuf, String)>>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WorkspaceWindowRequest {
    Activate {
        context: WorkspaceLaunchContext,
    },
    Remote {
        token: String,
        action: RemoteWorkspaceAction,
    },
    RemoteStateStream {
        token: String,
        conv_id: String,
    },
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum RemoteWorkspaceAction {
    SetConversationUiProps {
        conv_id: String,
        branch_id: String,
        message_id: String,
        props: serde_json::Value,
    },
    Submit {
        conv_id: String,
        text: String,
        parent_checkpoint_id: Option<String>,
        branch_id: String,
        user_message_id: String,
        assistant_message_id: String,
        attachments: Vec<String>,
        contexts: Vec<UserMessageContext>,
        model_binding: Option<openagent_protocol::ChatModelBinding>,
        await_outcome: bool,
    },
    Resume {
        conv_id: String,
        interrupt_id: String,
        response: String,
        branch_id: Option<String>,
        assistant_message_id: String,
        model_binding: Option<openagent_protocol::ChatModelBinding>,
        #[serde(default)]
        await_outcome: bool,
    },
    Cancel {
        conv_id: String,
    },
    SetStreamPaused {
        conv_id: String,
        paused: bool,
    },
    SkipMemoryRetrieval {
        conv_id: String,
    },
    Delete {
        conv_id: String,
    },
    SwitchBranch {
        conv_id: String,
        checkpoint_id: String,
    },
    RevertFileChange {
        conv_id: String,
        change_id: String,
    },
    ForkSubmit {
        conv_id: String,
        text: String,
        parent_checkpoint_id: Option<String>,
        parent_branch_id: String,
        branch_id: String,
        forked_from_message_id: String,
        attachments: Vec<RemoteAttachmentInput>,
        contexts: Vec<UserMessageContext>,
        model_binding: Option<openagent_protocol::ChatModelBinding>,
        user_message_id: String,
        assistant_message_id: String,
    },
    SubmitInterruptResponse {
        conv_id: String,
        interrupt_id: String,
        response: String,
    },
    OpenPath {
        conv_id: String,
        path: String,
    },
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct RemoteAttachmentInput {
    pub locator: String,
    pub name: String,
}

#[derive(Deserialize, Serialize)]
struct WorkspaceWindowResponse {
    ok: bool,
    error: Option<String>,
    value: Option<serde_json::Value>,
}

fn launch_arg(name: &str) -> Option<String> {
    let mut args = std::env::args_os();
    while let Some(arg) = args.next() {
        if arg == name {
            return args
                .next()
                .map(|value| value.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn is_workspace_window_process() -> bool {
    std::env::args_os().any(|arg| arg == "--openagent-workspace-window")
}

pub fn is_parent_controlled_workspace_window_process() -> bool {
    std::env::args_os().any(|arg| arg == PARENT_CONTROLLED_WORKSPACE_WINDOW_ARG)
}

fn is_detached_workspace_window_process() -> bool {
    std::env::args_os().any(|arg| arg == "--openagent-detached-workspace-window")
}

#[derive(Serialize)]
pub struct WorkspaceContext {
    pub path: Option<String>,
    pub git_branch: Option<String>,
    pub has_agent_dir: bool,
    pub environment: WorkspaceEnvironment,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceEnvironment {
    Local,
    Wsl {
        distribution: String,
        linux_path: String,
    },
}

#[derive(Serialize)]
pub struct StartupConversationBundle {
    pub checkpoints: Vec<crate::checkpoint::RenderableCheckpoint>,
    pub active_branch_tip: Option<String>,
    pub branches: Vec<BranchMeta>,
    pub file_changes: Vec<FileChange>,
}

#[derive(Serialize)]
pub struct StartupBootstrap {
    pub config: Config,
    pub workspace_path: String,
    pub workspace: WorkspaceContext,
    pub launch_context: WorkspaceLaunchContext,
    pub conversations: Vec<ConversationMeta>,
    pub conversation_next_cursor: Option<ConversationPageCursor>,
    pub active_conv_id: Option<String>,
    pub active_conversation: Option<StartupConversationBundle>,
    pub new_conversation_suggestions: Vec<String>,
}

async fn workspace_context_for_path(workspace: Option<String>) -> WorkspaceContext {
    let git_branch = if let Some(ref wp) = workspace {
        get_git_branch(wp).await
    } else {
        None
    };
    let has_agent_dir = match workspace.as_deref() {
        Some(wp) => tokio::fs::try_exists(std::path::Path::new(wp).join(".agents"))
            .await
            .unwrap_or(false),
        None => false,
    };
    let environment = workspace
        .as_deref()
        .and_then(|path| crate::wsl::parse_windows_path(std::path::Path::new(path)))
        .map(|wsl| WorkspaceEnvironment::Wsl {
            distribution: wsl.distribution,
            linux_path: wsl.linux_path,
        })
        .unwrap_or(WorkspaceEnvironment::Local);
    WorkspaceContext {
        path: workspace,
        git_branch,
        has_agent_dir,
        environment,
    }
}

pub async fn list_wsl_distributions() -> Result<Vec<crate::wsl::WslDistribution>, String> {
    crate::wsl::list_distributions().await
}

pub async fn get_wsl_home(distribution: String) -> Result<crate::wsl::WslWorkspaceTarget, String> {
    crate::wsl::resolve_home(&distribution).await
}

pub async fn resolve_wsl_workspace(
    distribution: String,
    linux_path: String,
) -> Result<crate::wsl::WslWorkspaceTarget, String> {
    crate::wsl::resolve_workspace(&distribution, &linux_path).await
}

fn startup_conversation_candidates(
    launch_id: Option<&str>,
    durable_id: Option<&str>,
) -> Vec<String> {
    let mut candidates = Vec::with_capacity(2);
    for id in [launch_id, durable_id].into_iter().flatten() {
        if !candidates.iter().any(|candidate| candidate == id) {
            candidates.push(id.to_string());
        }
    }
    candidates
}

fn startup_conversation_candidates_for_launch(
    new_conversation: bool,
    launch_id: Option<&str>,
    durable_id: Option<&str>,
) -> Vec<String> {
    if new_conversation {
        Vec::new()
    } else {
        startup_conversation_candidates(launch_id, durable_id)
    }
}

fn append_recoverable_workspaces(
    recent_workspaces: &mut Vec<RecentWorkspace>,
    recoverable_paths: Vec<String>,
) -> bool {
    let mut changed = false;
    for path in recoverable_paths {
        if recent_workspaces
            .iter()
            .any(|workspace| workspace.path == path)
        {
            continue;
        }
        let name = std::path::Path::new(&path)
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or(&path)
            .to_string();
        recent_workspaces.push(RecentWorkspace { path, name });
        changed = true;
    }
    changed
}

fn retain_available_workspaces(recent_workspaces: &mut Vec<RecentWorkspace>) -> bool {
    let previous_len = recent_workspaces.len();
    recent_workspaces.retain(|workspace| Path::new(&workspace.path).is_dir());
    recent_workspaces.len() != previous_len
}

async fn startup_conversation_bundle(
    memory: &ConversationMemory,
    conv_id: &str,
) -> Result<StartupConversationBundle, String> {
    let (checkpoints, active_branch_tip, branches, file_changes) = tokio::try_join!(
        memory.get_renderable_checkpoints(conv_id.to_string()),
        memory.get_active_branch_tip(conv_id.to_string()),
        memory.get_branches(conv_id.to_string()),
        memory.get_file_changes(conv_id.to_string()),
    )
    .map_err(|error| error.to_string())?;
    Ok(StartupConversationBundle {
        checkpoints,
        active_branch_tip,
        branches,
        file_changes,
    })
}

pub async fn get_startup_bootstrap(
    runtime: Arc<OpenAgentRuntime>,
) -> Result<StartupBootstrap, String> {
    let state = runtime.state();
    let started_at = std::time::Instant::now();
    let log_stage = |stage: &'static str| {
        tracing::info!(
            target: "openagent::startup",
            stage,
            elapsed_ms = started_at.elapsed().as_millis() as u64,
            "startup bootstrap stage finished"
        );
    };
    let launch_context = get_workspace_launch_context();
    let mut config = state.config.lock().await.clone();
    let workspace_path = launch_context
        .workspace
        .clone()
        .filter(|path| !path.is_empty() && Path::new(path).is_dir())
        .or_else(|| {
            (!config.workspace.is_empty() && Path::new(&config.workspace).is_dir())
                .then(|| config.workspace.clone())
        })
        .or_else(|| dirs::home_dir().map(|path| path.to_string_lossy().into_owned()))
        .unwrap_or_default();
    config.workspace = workspace_path.clone();

    let workspace_value = (!workspace_path.is_empty()).then(|| workspace_path.clone());
    *state.current_workspace.lock().await = workspace_value.clone();
    super::memory_drafts_agents::spawn_skill_category_persistence(
        state.events.clone(),
        state.config.clone(),
        workspace_value.clone(),
        state.model_backends.clone(),
    );
    if !is_detached_workspace_window_process() {
        if let Err(error) =
            register_workspace_window(runtime.clone(), workspace_value.as_deref()).await
        {
            tracing::warn!(%error, "failed to register workspace window during startup");
        }
    }

    let workspace_task = tokio::spawn(workspace_context_for_path(workspace_value.clone()));
    let active_conversations = state.conversation_run_locks.active_conversations().await;
    let memory = state.conversation_memory.lock().await;
    if let Some(memory) = memory.as_ref() {
        let recovered = memory
            .recover_orphaned_startup_conversations(workspace_path.clone(), &active_conversations)
            .await
            .map_err(|error| error.to_string())?;
        if !recovered.is_empty() {
            tracing::warn!(
                target: "openagent::startup",
                conversation_count = recovered.len(),
                "recovered orphaned workspace conversations as interrupted"
            );
        }
    }
    log_stage("orphan_recovery");
    let (
        mut conversations,
        conversation_next_cursor,
        durable_active_id,
        new_conversation_suggestions,
    ) = match memory.as_ref() {
        Some(memory) => {
            let (page, active_id, suggestions) = tokio::try_join!(
                memory.get_conversation_page(
                    (!workspace_path.is_empty()).then(|| workspace_path.clone()),
                    None,
                    30,
                    None,
                    false,
                    None,
                ),
                memory.get_active_conv_id(workspace_path.clone()),
                memory.get_new_conversation_suggestions(
                    workspace_path.clone(),
                    config.language.clone(),
                ),
            )
            .map_err(|error| error.to_string())?;
            (page.items, page.next_cursor, active_id, suggestions)
        }
        None => (Vec::new(), None, None, Vec::new()),
    };
    log_stage("conversation_page");
    let mut active_meta = None;
    if let Some(memory) = memory.as_ref() {
        for candidate in startup_conversation_candidates_for_launch(
            launch_context.new_conversation,
            launch_context.conversation_id.as_deref(),
            durable_active_id.as_deref(),
        ) {
            let meta = memory
                .get_conversation(candidate)
                .await
                .map_err(|error| error.to_string())?;
            if meta
                .as_ref()
                .is_some_and(|value| value.workspace == workspace_path)
            {
                active_meta = meta;
                break;
            }
        }
    }
    let mut active_conv_id = active_meta.as_ref().map(|meta| meta.id.clone());
    if let (Some(memory), Some(meta)) = (memory.as_ref(), active_meta) {
        let mut lineage = Some(meta);
        let mut visited = std::collections::HashSet::new();
        while let Some(meta) = lineage {
            if !visited.insert(meta.id.clone()) {
                break;
            }
            let parent_id = meta.parent_conv_id.clone();
            if !conversations
                .iter()
                .any(|conversation| conversation.id == meta.id)
            {
                conversations.push(meta);
            }
            lineage = match parent_id {
                Some(parent_id) => memory
                    .get_conversation(parent_id)
                    .await
                    .map_err(|error| error.to_string())?
                    .filter(|value| value.workspace == workspace_path),
                None => None,
            };
        }
    }

    if (launch_context.new_conversation || launch_context.conversation_id.is_some())
        && active_conv_id != durable_active_id
    {
        if let Some(memory) = memory.as_ref() {
            memory
                .set_active_conversation(workspace_path.clone(), active_conv_id.clone())
                .await
                .map_err(|error| error.to_string())?;
        }
    }

    let active_conversation = match (memory.as_ref(), active_conv_id.as_deref()) {
        (Some(memory), Some(conv_id)) => match startup_conversation_bundle(memory, conv_id).await {
            Ok(bundle) => Some(bundle),
            Err(error) => {
                tracing::warn!(
                    target: "openagent::startup",
                    conversation_id = %conv_id,
                    %error,
                    "active conversation could not be restored; continuing with the new-conversation surface"
                );
                active_conv_id = None;
                None
            }
        },
        _ => None,
    };
    log_stage("active_conversation");
    let recovered_workspaces = match memory.as_ref() {
        Some(memory) => memory
            .get_existing_conversation_workspaces()
            .await
            .map_err(|error| error.to_string())?,
        None => Vec::new(),
    };
    log_stage("workspace_recovery");
    drop(memory);
    let recent_workspaces_changed = retain_available_workspaces(&mut config.recent_workspaces);
    if append_recoverable_workspaces(&mut config.recent_workspaces, recovered_workspaces)
        || recent_workspaces_changed
    {
        state.config.lock().await.recent_workspaces = config.recent_workspaces.clone();
    }
    let workspace = workspace_task.await.map_err(|error| error.to_string())?;

    if let (Some(conv_id), Some(bundle)) = (active_conv_id.as_ref(), active_conversation.as_ref()) {
        let active_data = bundle.active_branch_tip.as_deref().and_then(|tip| {
            bundle
                .checkpoints
                .iter()
                .find(|checkpoint| checkpoint.meta.checkpoint_id == tip)
                .map(|checkpoint| &checkpoint.data)
        });
        let messages = active_data
            .map(|data| checkpoint_agent_messages(&data.messages))
            .unwrap_or_default();
        state
            .conversation_histories
            .lock()
            .await
            .insert(conv_id.clone(), messages);
    }

    tracing::info!(
        target: "openagent::startup",
        elapsed_ms = started_at.elapsed().as_millis() as u64,
        conversation_count = conversations.len(),
        checkpoint_count = active_conversation
            .as_ref()
            .map_or(0, |bundle| bundle.checkpoints.len()),
        "startup bootstrap ready"
    );

    Ok(StartupBootstrap {
        config,
        workspace_path,
        workspace,
        launch_context,
        conversations,
        conversation_next_cursor,
        active_conv_id,
        active_conversation,
        new_conversation_suggestions,
    })
}

pub async fn get_new_conversation_suggestions(
    state: &AppState,
    workspace: String,
    language: String,
) -> Result<Vec<String>, String> {
    let memory = state.conversation_memory.lock().await;
    match memory.as_ref() {
        Some(memory) => memory
            .get_new_conversation_suggestions(workspace, language)
            .await
            .map_err(|error| error.to_string()),
        None => Ok(Vec::new()),
    }
}

pub async fn set_workspace(
    runtime: Arc<OpenAgentRuntime>,
    path: Option<String>,
) -> Result<(), String> {
    if path
        .as_deref()
        .is_some_and(|workspace| !Path::new(workspace).is_dir())
    {
        return Err("Workspace path is not an existing directory".to_string());
    }
    let state = runtime.state();
    *state.current_workspace.lock().await = path.clone();
    super::memory_drafts_agents::spawn_skill_category_persistence(
        state.events.clone(),
        state.config.clone(),
        path.clone(),
        state.model_backends.clone(),
    );
    if !is_detached_workspace_window_process() {
        if let Err(error) = register_workspace_window(runtime.clone(), path.as_deref()).await {
            tracing::warn!(%error, "failed to register workspace window");
        }
    }
    Ok(())
}

pub async fn get_workspace_context(state: &AppState) -> Result<WorkspaceContext, String> {
    let workspace = state.current_workspace.lock().await.clone();
    Ok(workspace_context_for_path(workspace).await)
}

pub fn get_workspace_launch_context() -> WorkspaceLaunchContext {
    WorkspaceLaunchContext {
        workspace: launch_arg("--openagent-workspace"),
        conversation_id: launch_arg("--openagent-conversation"),
        message_id: launch_arg("--openagent-message"),
        new_conversation: std::env::args().any(|arg| arg == "--openagent-new-conversation"),
    }
}

pub async fn open_workspace_window(
    path: String,
    conversation_id: Option<String>,
    message_id: Option<String>,
    new_conversation: bool,
) -> Result<(), String> {
    let workspace = std::path::Path::new(&path);
    if !workspace.is_dir() {
        return Err("Workspace path is not a directory".to_string());
    }

    let workspace_identity = workspace_identity(workspace)?;
    let request = WorkspaceLaunchContext {
        workspace: Some(path.clone()),
        conversation_id: conversation_id.filter(|value| !value.is_empty()),
        message_id: message_id.filter(|value| !value.is_empty()),
        new_conversation,
    };
    if activate_registered_workspace(&workspace_identity, &request).await {
        return Ok(());
    }

    spawn_workspace_window(
        path,
        request.conversation_id,
        request.message_id,
        request.new_conversation,
        false,
    )
}

pub fn create_workspace_window(path: String) -> Result<(), String> {
    if !std::path::Path::new(&path).is_dir() {
        return Err("Workspace path is not a directory".to_string());
    }

    spawn_workspace_window(path, None, None, false, true)
}

fn spawn_workspace_window(
    path: String,
    conversation_id: Option<String>,
    message_id: Option<String>,
    new_conversation: bool,
    detached: bool,
) -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = std::process::Command::new(executable);
    command
        .arg("--openagent-workspace-window")
        .arg(PARENT_CONTROLLED_WORKSPACE_WINDOW_ARG)
        .arg("--openagent-workspace")
        .arg(&path)
        .stdin(Stdio::piped());
    if detached {
        command.arg("--openagent-detached-workspace-window");
    }
    if let Some(conversation_id) = conversation_id {
        command.arg("--openagent-conversation").arg(conversation_id);
    }
    if let Some(message_id) = message_id {
        command.arg("--openagent-message").arg(message_id);
    }
    if new_conversation {
        command.arg("--openagent-new-conversation");
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }

    let child = command.spawn().map_err(|error| error.to_string())?;
    CHILD_WORKSPACE_WINDOWS
        .lock()
        .map_err(|_| "Workspace child process lock was poisoned".to_string())?
        .push(child);
    Ok(())
}

pub fn request_child_workspace_window_shutdown() -> Result<(), String> {
    let mut children = CHILD_WORKSPACE_WINDOWS
        .lock()
        .map_err(|_| "Workspace child process lock was poisoned".to_string())?;
    let mut failures = Vec::new();
    for child in children.iter_mut() {
        match child.try_wait() {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(error) => {
                failures.push(format!("failed to inspect workspace process: {error}"));
                continue;
            }
        }
        if let Some(mut stdin) = child.stdin.take() {
            if let Err(error) = stdin.write_all(b"shutdown\n") {
                failures.push(format!("failed to signal workspace process: {error}"));
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

pub fn finish_child_workspace_window_shutdown(timeout: Duration) -> Result<(), String> {
    let mut children = {
        let mut registered = CHILD_WORKSPACE_WINDOWS
            .lock()
            .map_err(|_| "Workspace child process lock was poisoned".to_string())?;
        std::mem::take(&mut *registered)
    };
    let deadline = Instant::now() + timeout;
    while !children.is_empty() && Instant::now() < deadline {
        let mut running = Vec::new();
        for mut child in children {
            match child.try_wait() {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => running.push(child),
            }
        }
        children = running;
        if !children.is_empty() {
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    let mut failures = Vec::new();
    for mut child in children {
        if let Err(error) = child.kill() {
            failures.push(format!("failed to terminate workspace process: {error}"));
            continue;
        }
        if let Err(error) = child.wait() {
            failures.push(format!("failed to wait for workspace process: {error}"));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

pub async fn submit_quick_chat(
    runtime: Arc<OpenAgentRuntime>,
    request: QuickChatSubmission,
) -> Result<String, String> {
    let workspace = request.workspace.trim().to_string();
    if workspace.is_empty() || !Path::new(&workspace).is_dir() {
        return Err("Quick chat requires an existing workspace directory".to_string());
    }
    let text = request.text.trim().to_string();
    if text.is_empty() && request.attachments.is_empty() {
        return Err("Quick chat requires a message or attachment".to_string());
    }

    let state = runtime.state();
    let conv_id = uuid::Uuid::new_v4().to_string();
    let branch_id = uuid::Uuid::new_v4().to_string();
    let user_message_id = uuid::Uuid::new_v4().to_string();
    let assistant_message_id = uuid::Uuid::new_v4().to_string();
    let title = text.chars().take(48).collect::<String>();
    let now = now_secs();
    {
        let memory = state.conversation_memory.lock().await;
        let memory = memory
            .as_ref()
            .ok_or_else(|| "Conversation storage is unavailable".to_string())?;
        if let Some(role_id) = request.role_id.as_deref() {
            let role = memory
                .get_agent_role(role_id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "The selected role no longer exists".to_string())?;
            if role.scope != "global" {
                return Err("The selected role is not available in this workspace".to_string());
            }
        }
        memory
            .create_active_conversation(ConversationMeta {
                id: conv_id.clone(),
                title: if title.is_empty() {
                    "Quick chat".to_string()
                } else {
                    title
                },
                workspace: workspace.clone(),
                created_at: now,
                updated_at: now,
                pinned: false,
                is_last_active: true,
                parent_conv_id: None,
                compacted_from_conv_id: None,
                flow_kind: None,
                flow_status: None,
                role_id: request.role_id,
            })
            .await
            .map_err(|error| error.to_string())?;
        memory
            .create_branch(BranchMeta {
                id: branch_id.clone(),
                conv_id: conv_id.clone(),
                parent_branch_id: None,
                forked_from_checkpoint_id: None,
                forked_from_message_id: None,
                head_checkpoint_id: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .map_err(|error| error.to_string())?;
    }

    let await_outcome = OpenAgentFacade::submission_requires_synchronous_outcome(&text)?;
    send_remote_workspace_action(
        &workspace,
        RemoteWorkspaceAction::Submit {
            conv_id: conv_id.clone(),
            text,
            parent_checkpoint_id: None,
            branch_id,
            user_message_id,
            assistant_message_id,
            attachments: request.attachments,
            contexts: Vec::new(),
            model_binding: request.model_binding,
            await_outcome,
        },
    )
    .await?;
    open_workspace_window(workspace, Some(conv_id.clone()), None, false).await?;
    Ok(conv_id)
}

pub(super) fn workspace_identity(path: &Path) -> Result<String, String> {
    let canonical = path.canonicalize().map_err(|error| error.to_string())?;
    Ok(canonical_workspace_identity(&canonical))
}

fn canonical_workspace_identity(canonical: &Path) -> String {
    #[cfg(target_os = "windows")]
    if let Some(wsl) = crate::wsl::parse_windows_path(canonical) {
        return format!("wsl:{}:{}", wsl.distribution.to_lowercase(), wsl.linux_path);
    }

    let identity = canonical.to_string_lossy().into_owned();
    #[cfg(target_os = "windows")]
    {
        identity
            .strip_prefix(r"\\?\")
            .unwrap_or(&identity)
            .to_lowercase()
    }
    #[cfg(not(target_os = "windows"))]
    {
        identity
    }
}

fn workspace_registration_path(identity: &str) -> PathBuf {
    let digest = sha2::Sha256::digest(identity.as_bytes());
    config::config_dir()
        .join("workspace-windows")
        .join(format!("{digest:x}.json"))
}

async fn register_workspace_window(
    runtime: Arc<OpenAgentRuntime>,
    path: Option<&str>,
) -> Result<(), String> {
    let endpoint = WORKSPACE_WINDOW_ENDPOINT
        .get_or_try_init(|| async {
            let listener = TcpListener::bind(("127.0.0.1", 0))
                .await
                .map_err(|error| error.to_string())?;
            let port = listener
                .local_addr()
                .map_err(|error| error.to_string())?
                .port();
            let endpoint = Arc::new(WorkspaceWindowEndpoint {
                port,
                token: uuid::Uuid::new_v4().to_string(),
                registration: StdMutex::new(None),
            });
            tokio::spawn(serve_workspace_window_requests(listener, runtime));
            Ok::<_, String>(endpoint)
        })
        .await?
        .clone();

    let next = path
        .map(Path::new)
        .map(workspace_identity)
        .transpose()?
        .map(|identity| {
            let registration_path = workspace_registration_path(&identity);
            (registration_path, identity)
        });

    let previous = {
        let mut registration = endpoint
            .registration
            .lock()
            .map_err(|_| "Workspace window registration lock was poisoned".to_string())?;
        std::mem::replace(&mut *registration, next.clone())
    };
    if let Some((path, identity)) = previous {
        remove_owned_registration(&path, &identity, endpoint.port).await;
    }

    if let Some((registration_path, identity)) = next {
        if let Some(parent) = registration_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| error.to_string())?;
        }
        let registration = WorkspaceWindowRegistration {
            workspace: identity,
            port: endpoint.port,
            pid: std::process::id(),
            token: endpoint.token.clone(),
        };
        let serialized = serde_json::to_vec(&registration).map_err(|error| error.to_string())?;
        tokio::fs::write(registration_path, serialized)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

async fn serve_workspace_window_requests(listener: TcpListener, runtime: Arc<OpenAgentRuntime>) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let runtime = runtime.clone();
        tokio::spawn(async move {
            let mut payload = Vec::new();
            if (&mut stream)
                .take(1024 * 1024)
                .read_to_end(&mut payload)
                .await
                .is_err()
            {
                return;
            }
            let Ok(request) = serde_json::from_slice::<WorkspaceWindowRequest>(&payload) else {
                return;
            };
            let response = match request {
                WorkspaceWindowRequest::Activate { context } => {
                    let result = serde_json::to_value(context)
                        .map_err(|error| error.to_string())
                        .and_then(|context| runtime.activate_workspace_window(context));
                    WorkspaceWindowResponse {
                        ok: result.is_ok(),
                        error: result.err(),
                        value: None,
                    }
                }
                WorkspaceWindowRequest::Remote { token, action } => {
                    let valid = WORKSPACE_WINDOW_ENDPOINT.get().is_some_and(|endpoint| {
                        constant_time_eq(token.as_bytes(), endpoint.token.as_bytes())
                    });
                    if !valid {
                        WorkspaceWindowResponse {
                            ok: false,
                            error: Some("Unauthorized workspace request".to_string()),
                            value: None,
                        }
                    } else {
                        match super::remote_gateway::handle_workspace_action(
                            runtime.clone(),
                            action,
                        )
                        .await
                        {
                            Ok(value) => WorkspaceWindowResponse {
                                ok: true,
                                error: None,
                                value,
                            },
                            Err(error) => WorkspaceWindowResponse {
                                ok: false,
                                error: Some(error),
                                value: None,
                            },
                        }
                    }
                }
                WorkspaceWindowRequest::RemoteStateStream { token, conv_id } => {
                    let valid = WORKSPACE_WINDOW_ENDPOINT.get().is_some_and(|endpoint| {
                        constant_time_eq(token.as_bytes(), endpoint.token.as_bytes())
                    });
                    if !valid {
                        WorkspaceWindowResponse {
                            ok: false,
                            error: Some("Unauthorized workspace request".to_string()),
                            value: None,
                        }
                    } else {
                        super::remote_gateway::stream_local_conversation_states(
                            runtime.clone(),
                            conv_id,
                            stream,
                        )
                        .await;
                        return;
                    }
                }
            };
            if let Ok(bytes) = serde_json::to_vec(&response) {
                let _ = stream.write_all(&bytes).await;
            }
        });
    }
}

async fn activate_registered_workspace(identity: &str, request: &WorkspaceLaunchContext) -> bool {
    let registration_path = workspace_registration_path(identity);
    let Ok(serialized) = tokio::fs::read(&registration_path).await else {
        return false;
    };
    let Ok(registration) = serde_json::from_slice::<WorkspaceWindowRegistration>(&serialized)
    else {
        remove_registration_if_unchanged(&registration_path, &serialized).await;
        return false;
    };
    if registration.workspace != identity {
        remove_registration_if_unchanged(&registration_path, &serialized).await;
        return false;
    }

    let activated = tokio::time::timeout(std::time::Duration::from_millis(750), async {
        let mut stream = TcpStream::connect(("127.0.0.1", registration.port)).await?;
        let payload = serde_json::to_vec(&WorkspaceWindowRequest::Activate {
            context: request.clone(),
        })
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        stream.write_all(&payload).await?;
        stream.shutdown().await?;
        let mut response = Vec::new();
        stream.take(16 * 1024).read_to_end(&mut response).await?;
        let response = serde_json::from_slice::<WorkspaceWindowResponse>(&response)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        Ok::<_, std::io::Error>(response.ok)
    })
    .await
    .is_ok_and(|result| result.unwrap_or(false));

    if !activated {
        remove_registration_if_unchanged(&registration_path, &serialized).await;
    }
    activated
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (left, right)| {
            difference | (left ^ right)
        })
        == 0
}

async fn connect_registered_workspace_at(
    identity: &str,
    registration_path: &Path,
) -> Result<(WorkspaceWindowRegistration, TcpStream), String> {
    let serialized = tokio::fs::read(&registration_path)
        .await
        .map_err(|_| "Workspace process is not registered".to_string())?;
    let registration = match serde_json::from_slice::<WorkspaceWindowRegistration>(&serialized) {
        Ok(registration) => registration,
        Err(_) => {
            remove_registration_if_unchanged(registration_path, &serialized).await;
            return Err("Workspace registration is stale".to_string());
        }
    };
    if registration.workspace != identity {
        remove_registration_if_unchanged(registration_path, &serialized).await;
        return Err("Workspace registration does not match the requested workspace".to_string());
    }
    match TcpStream::connect(("127.0.0.1", registration.port)).await {
        Ok(stream) => Ok((registration, stream)),
        Err(error) => {
            remove_registration_if_unchanged(registration_path, &serialized).await;
            Err(format!("Workspace process is unavailable: {error}"))
        }
    }
}

async fn registered_or_open_workspace(
    path: &str,
) -> Result<(WorkspaceWindowRegistration, TcpStream), String> {
    let identity = workspace_identity(Path::new(path))?;
    let registration_path = workspace_registration_path(&identity);
    if let Ok(connected) = connect_registered_workspace_at(&identity, &registration_path).await {
        return Ok(connected);
    }

    open_workspace_window(path.to_string(), None, None, false).await?;
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        if let Ok(connected) = connect_registered_workspace_at(&identity, &registration_path).await
        {
            return Ok(connected);
        }
    }
    Err("Workspace process did not become ready".to_string())
}

pub(crate) async fn send_remote_workspace_action(
    path: &str,
    action: RemoteWorkspaceAction,
) -> Result<Option<serde_json::Value>, String> {
    let (registration, mut stream) = registered_or_open_workspace(path).await?;
    let timeout = if matches!(
        &action,
        RemoteWorkspaceAction::Submit {
            await_outcome: true,
            ..
        } | RemoteWorkspaceAction::Resume {
            await_outcome: true,
            ..
        }
    ) {
        std::time::Duration::from_secs(10 * 60)
    } else {
        std::time::Duration::from_secs(5)
    };
    tokio::time::timeout(timeout, async {
        let payload = serde_json::to_vec(&WorkspaceWindowRequest::Remote {
            token: registration.token,
            action,
        })
        .map_err(|error| error.to_string())?;
        stream
            .write_all(&payload)
            .await
            .map_err(|error| error.to_string())?;
        stream.shutdown().await.map_err(|error| error.to_string())?;
        let mut response = Vec::new();
        stream
            .take(64 * 1024)
            .read_to_end(&mut response)
            .await
            .map_err(|error| error.to_string())?;
        let response: WorkspaceWindowResponse =
            serde_json::from_slice(&response).map_err(|error| error.to_string())?;
        if response.ok {
            Ok(response.value)
        } else {
            Err(response
                .error
                .unwrap_or_else(|| "Workspace request failed".to_string()))
        }
    })
    .await
    .map_err(|_| "Workspace request timed out".to_string())?
}

pub(super) async fn open_remote_workspace_state_stream(
    path: &str,
    conv_id: &str,
) -> Result<TcpStream, String> {
    let (registration, mut stream) = registered_or_open_workspace(path).await?;
    let payload = serde_json::to_vec(&WorkspaceWindowRequest::RemoteStateStream {
        token: registration.token,
        conv_id: conv_id.to_string(),
    })
    .map_err(|error| error.to_string())?;
    stream
        .write_all(&payload)
        .await
        .map_err(|error| error.to_string())?;
    stream.shutdown().await.map_err(|error| error.to_string())?;
    Ok(stream)
}

async fn remove_owned_registration(path: &Path, identity: &str, port: u16) {
    let Ok(serialized) = tokio::fs::read(path).await else {
        return;
    };
    let Ok(registration) = serde_json::from_slice::<WorkspaceWindowRegistration>(&serialized)
    else {
        return;
    };
    if registration.workspace == identity
        && registration.port == port
        && registration.pid == std::process::id()
    {
        remove_registration_if_unchanged(path, &serialized).await;
    }
}

async fn remove_registration_if_unchanged(path: &Path, expected: &[u8]) {
    if tokio::fs::read(path)
        .await
        .is_ok_and(|current| current == expected)
    {
        let _ = tokio::fs::remove_file(path).await;
    }
}

pub async fn get_conversation_workspace(
    state: &AppState,
    conv_id: String,
) -> Result<Option<String>, String> {
    let memory = state.conversation_memory.lock().await;
    let Some(memory) = memory.as_ref() else {
        return Ok(None);
    };
    memory
        .get_conversation(conv_id)
        .await
        .map(|conversation| conversation.map(|item| item.workspace))
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stale_workspace_registration_is_removed_after_connection_refusal() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let identity = format!("test-workspace-{}", uuid::Uuid::new_v4());
        let registration_path = std::env::temp_dir().join(format!(
            "openagent-stale-workspace-registration-{}.json",
            uuid::Uuid::new_v4()
        ));
        let registration = WorkspaceWindowRegistration {
            workspace: identity.clone(),
            port,
            pid: u32::MAX,
            token: "stale-token".to_string(),
        };
        tokio::fs::write(
            &registration_path,
            serde_json::to_vec(&registration).unwrap(),
        )
        .await
        .unwrap();

        let result = connect_registered_workspace_at(&identity, &registration_path).await;

        assert!(result.is_err());
        assert!(!registration_path.exists());
    }

    #[test]
    fn startup_selection_preserves_explicit_new_conversation_state() {
        assert!(
            startup_conversation_candidates_for_launch(true, Some("launch"), Some("active"),)
                .is_empty()
        );
    }

    #[test]
    fn duplicate_workspace_window_rejects_a_missing_directory_before_spawning() {
        let missing = std::env::temp_dir()
            .join(format!(
                "openagent-missing-workspace-{}",
                uuid::Uuid::new_v4()
            ))
            .to_string_lossy()
            .into_owned();

        assert_eq!(
            create_workspace_window(missing),
            Err("Workspace path is not a directory".to_string())
        );
    }

    #[test]
    fn startup_selection_checks_launch_context_before_durable_state() {
        assert_eq!(
            startup_conversation_candidates(Some("launch"), Some("active")),
            vec!["launch".to_string(), "active".to_string()],
        );
    }

    #[test]
    fn recoverable_workspaces_are_appended_without_discarding_existing_entries() {
        let mut recent = vec![RecentWorkspace {
            path: "/projects/current".to_string(),
            name: "current".to_string(),
        }];

        assert!(append_recoverable_workspaces(
            &mut recent,
            vec![
                "/projects/current".to_string(),
                "/projects/recovered".to_string(),
            ],
        ));
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].path, "/projects/current");
        assert_eq!(recent[1].path, "/projects/recovered");
        assert_eq!(recent[1].name, "recovered");
    }

    #[test]
    fn recovery_reports_no_change_when_every_workspace_is_already_present() {
        let mut recent = vec![RecentWorkspace {
            path: "/projects/current".to_string(),
            name: "current".to_string(),
        }];

        assert!(!append_recoverable_workspaces(
            &mut recent,
            vec!["/projects/current".to_string()],
        ));
        assert_eq!(recent.len(), 1);
    }

    #[test]
    fn unavailable_recent_workspaces_are_removed_before_recovery() {
        let existing = tempfile::tempdir().unwrap();
        let missing = existing.path().join("renamed-workspace");
        let mut recent = vec![
            RecentWorkspace {
                path: missing.to_string_lossy().into_owned(),
                name: "renamed-workspace".to_string(),
            },
            RecentWorkspace {
                path: existing.path().to_string_lossy().into_owned(),
                name: "existing".to_string(),
            },
        ];

        assert!(retain_available_workspaces(&mut recent));
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].name, "existing");
    }

    #[test]
    fn remote_workspace_protocol_carries_run_capabilities_and_state_streams() {
        let action = RemoteWorkspaceAction::Submit {
            conv_id: "conv-1".into(),
            text: "inspect".into(),
            parent_checkpoint_id: None,
            branch_id: "branch-1".into(),
            user_message_id: "user-1".into(),
            assistant_message_id: "assistant-1".into(),
            attachments: vec!["C:/data/file.png".into()],
            contexts: Vec::new(),
            model_binding: Some(openagent_protocol::ChatModelBinding {
                provider_id: "provider-1".into(),
                model: "model-1".into(),
            }),
            await_outcome: false,
        };
        let action_json = serde_json::to_value(action).unwrap();
        assert_eq!(action_json["attachments"][0], "C:/data/file.png");
        assert_eq!(action_json["model_binding"]["model"], "model-1");

        let stream = WorkspaceWindowRequest::RemoteStateStream {
            token: "secret".into(),
            conv_id: "conv-1".into(),
        };
        let stream_json = serde_json::to_value(stream).unwrap();
        assert_eq!(stream_json["kind"], "remote_state_stream");
        assert_eq!(stream_json["conv_id"], "conv-1");
    }

    #[cfg(windows)]
    #[test]
    fn wsl_workspace_identity_preserves_linux_path_case() {
        assert_eq!(
            canonical_workspace_identity(Path::new(
                r"\\?\UNC\wsl.localhost\Ubuntu\home\alice\Project"
            )),
            "wsl:ubuntu:/home/alice/Project"
        );
    }
}
