import type {
  AgentRole,
  AskUserField,
  CheckpointMessage,
  ChatAttachment,
  BranchMeta,
  ConvPatch,
  ContextCompactionStage,
  FileChange,
  RenderableCheckpoint,
} from "./types";

export const OPENAGENT_PROTOCOL_VERSION = 2;

export interface ChatModelBinding {
  providerId: string;
  model: string;
}

export type UserMessageContext = {
  type: "quote";
  text: string;
  sourceMessageId?: string | null;
};

export interface AgentCommandSpec {
  name: string;
  owner: "runtime" | "client";
  argument: "none" | "required_text";
  label_key: string;
  description_key: string;
}

export interface SubmitAgentInputRequest {
  convId: string;
  text: string;
  parentCheckpointId?: string | null;
  branchId?: string | null;
  attachments?: string[];
  contexts?: UserMessageContext[];
  modelBinding?: ChatModelBinding | null;
  userMessageId?: string | null;
  assistantMessageId?: string | null;
}

export type SubmitAgentInputOutcome =
  | { type: "run_completed" }
  | { type: "run_accepted" }
  | {
      type: "immediate_command";
      command: "compact" | "goal" | "graph";
      changed: boolean;
    };

export interface ResumeInterruptedChatRequest {
  convId: string;
  interruptId: string;
  response: string;
  branchId?: string | null;
  assistantMessageId: string;
  modelBinding?: ChatModelBinding | null;
}

export interface SubmitInterruptResponseRequest {
  interruptId: string;
  response: string;
  /** Required by routed transports; Tauri resolves the owning run in-process. */
  convId?: string;
}

export type ChatMemoryRetrievalStage =
  | "query_rewrite"
  | "embedding"
  | "searching"
  | "completed"
  | "skipped";

export interface RemoteWorkspace {
  id: string;
  name: string;
}

export interface RemotePreferences {
  theme: "system" | "light" | "dark";
  language: "zh" | "en";
  message_layout?: "single" | "responsive_double";
  message_double_column_min_width?: number;
  book_mode_font_size?: number;
}

export interface RemoteInterrupt {
  id: string;
  kind: "ask_user" | "tool_approval" | "render_mermaid";
  tool_name: string;
  arguments: Record<string, unknown>;
  fields: AskUserField[];
}

export interface RemoteConversationState {
  conv_id: string;
  title: string | null;
  phase:
    | "before_completion"
    | "interrupted"
    | "final_completed"
    | "final_cancelled"
    | "final_failed"
    | null;
  checkpoint_id: string | null;
  messages: CheckpointMessage[];
  interrupts: RemoteInterrupt[];
}

export interface RemoteConversation {
  conv_id: string;
  branch_id: string;
}

export interface RemoteConversationMeta {
  id: string;
  title: string;
  created_at: number;
  updated_at: number;
  pinned: boolean;
  parent_conv_id?: string;
  compacted_from_conv_id?: string;
  flow_kind?: string;
  flow_status?: string;
  role_id?: string;
}

export interface RemoteConversationHistory {
  checkpoints: RenderableCheckpoint[];
  branches: BranchMeta[];
  active_branch_tip: string | null;
  file_changes: FileChange[];
}

export interface RemoteModel {
  provider_id: string;
  provider_name: string;
  model: string;
  is_default: boolean;
}

export interface UploadRemoteAttachmentRequest {
  name: string;
  contentBase64: string;
}

export interface RepairAttachmentBlobRequest {
  blobId: string;
  name: string;
  contentBase64: string;
}

export interface ForkRemoteRunRequest {
  convId: string;
  text: string;
  parentCheckpointId: string | null;
  forkedFromMessageId: string;
  attachments: Array<{ locator: string; name: string }>;
  contexts?: UserMessageContext[];
  modelBinding?: ChatModelBinding | null;
  userMessageId: string;
  assistantMessageId: string;
}

export interface AttachmentPreviewPayload {
  kind: "image" | "text" | "file";
  data_url?: string;
  text?: string;
}

export interface WorkspaceTextSnippet {
  startLine: number;
  lines: string[];
}

export interface WorkspaceMediaSource {
  url: string;
  mimeType: string;
}

export interface HtmlPreviewFile {
  content: string;
  assetBaseUrl: string;
}

/** Privacy-filtered desktop diagnostic. Raw messages and stack traces are excluded. */
export interface FrontendDiagnosticRequest {
  eventName: string;
  component: string;
  errorKind: string;
}

export interface OpenAgentOperationMap {
  "product.get_startup_bootstrap": {
    request: Record<string, never>;
    response: unknown;
  };
  "agent.submit_input": {
    request: SubmitAgentInputRequest;
    response: SubmitAgentInputOutcome;
  };
  "agent.resume_interrupt": {
    request: ResumeInterruptedChatRequest;
    response: void;
  };
  "agent.submit_interrupt_response": {
    request: SubmitInterruptResponseRequest;
    response: void;
  };
  "gateway.restore_session": {
    request: Record<string, never>;
    response: boolean;
  };
  "gateway.pair": {
    request: { code: string };
    response: void;
  };
  "gateway.list_workspaces": {
    request: Record<string, never>;
    response: RemoteWorkspace[];
  };
  "gateway.list_roles": {
    request: { workspaceId: string };
    response: AgentRole[];
  };
  "gateway.list_workspace_files": {
    request: { workspaceId: string; query?: string };
    response: string[];
  };
  "gateway.list_models": {
    request: Record<string, never>;
    response: RemoteModel[];
  };
  "gateway.list_commands": {
    request: Record<string, never>;
    response: AgentCommandSpec[];
  };
  "gateway.get_preferences": {
    request: Record<string, never>;
    response: RemotePreferences;
  };
  "conversation.list_remote": {
    request: { workspaceId: string };
    response: RemoteConversationMeta[];
  };
  "conversation.create_remote": {
    request: { workspaceId: string; roleId: string | null };
    response: RemoteConversation;
  };
  "conversation.get_remote_state": {
    request: { convId: string };
    response: RemoteConversationState;
  };
  "conversation.get_remote_history": {
    request: { convId: string };
    response: RemoteConversationHistory;
  };
  "conversation.switch_remote_branch": {
    request: { convId: string; checkpointId: string };
    response: void;
  };
  "conversation.fork_remote_run": {
    request: ForkRemoteRunRequest;
    response: SubmitAgentInputOutcome;
  };
  "conversation.update_remote": {
    request: { convId: string; patch: ConvPatch };
    response: void;
  };
  "conversation.delete_remote": {
    request: { convId: string };
    response: void;
  };
  "conversation.skip_memory_retrieval": {
    request: { convId: string };
    response: void;
  };
  "conversation.cancel_remote": {
    request: { convId: string };
    response: void;
  };
  "conversation.set_stream_paused": {
    request: { convId: string; paused: boolean };
    response: void;
  };
  "attachment.upload_remote": {
    request: UploadRemoteAttachmentRequest;
    response: ChatAttachment;
  };
  "attachment.get_remote_preview": {
    request: { blobId: string; name: string };
    response: AttachmentPreviewPayload;
  };
  "attachment.repair_blob": {
    request: RepairAttachmentBlobRequest;
    response: void;
  };
  "file_change.revert_remote": {
    request: { convId: string; changeId: string };
    response: void;
  };
  "workspace.open_path": {
    request: { convId?: string; path: string };
    response: void;
  };
  "workspace.read_text_snippet": {
    request: {
      convId?: string;
      path: string;
      startLine: number;
      endLine: number;
    };
    response: WorkspaceTextSnippet;
  };
  "workspace.resolve_media": {
    request: { convId?: string; path: string; kind: "image" | "video" };
    response: WorkspaceMediaSource;
  };
  "workspace.read_html_preview": {
    request: { convId?: string; path: string };
    response: HtmlPreviewFile;
  };
}

export interface OpenAgentEventMap {
  "conversation.state": RemoteConversationState;
  "chat.run_started": ChatRunStartedEvent;
  "chat.response_started": { conv_id: string };
  "chat.memory_retrieval": { conv_id: string; stage: ChatMemoryRetrievalStage };
  "chat.chunk": { conv_id: string; text: string };
  "chat.thinking_chunk": { conv_id: string; text: string };
  "chat.tool_call": {
    conv_id: string;
    name: string;
    args: unknown;
    tool_use_id?: string;
  };
  "chat.tool_result": {
    conv_id: string;
    result: string;
    tool_use_id?: string;
  };
  "chat.file_change": { conv_id: string; change: FileChange };
  "chat.checkpoint": { conv_id: string; checkpoint_id: string };
  "chat.retry": {
    conv_id: string;
    attempt: number;
    max_attempts: number;
    model?: string;
    error?: string | null;
    restored_checkpoint?: boolean;
  };
  "chat.compaction_progress": {
    conv_id: string;
    stage: ContextCompactionStage;
    error?: string | null;
  };
  "chat.done": {
    conv_id: string;
    asst_msg_id?: string;
    error?: string | null;
  };
  "chat.follow_up_suggestions": {
    conv_id: string;
    asst_msg_id: string;
    suggestions: string[];
  };
  "conversation.new_suggestions": {
    workspace: string;
    suggestions: string[];
  };
  "chat.interrupted": { conv_id: string; request_id: string };
  "chat.cancelled": { conv_id: string };
}

export interface ChatRunStartedEvent {
  conv_id: string;
  message: string;
  msg_id: string;
  asst_msg_id: string;
  workspace: string;
  title: string;
  created_at: number;
  updated_at: number;
  pinned: boolean;
  parent_conv_id?: string | null;
  compacted_from_conv_id?: string | null;
  flow_kind?: string | null;
  flow_status?: string | null;
  role_id?: string | null;
  source: string;
  is_new: boolean;
}

export interface ChatEventHandlers {
  onRunStarted: (event: ChatRunStartedEvent) => void;
  onResponseStarted: (convId: string) => void;
  onMemoryRetrieval: (convId: string, stage: ChatMemoryRetrievalStage) => void;
  onChunk: (convId: string, text: string) => void;
  onThinkingChunk: (convId: string, text: string) => void;
  onToolCall: (convId: string, name: string, args: unknown, toolUseId?: string) => void;
  onToolResult: (convId: string, result: string, toolUseId?: string) => void;
  onFileChange: (convId: string, change: FileChange) => void;
  onCheckpoint: (convId: string, checkpointId: string) => void;
  onRetry: (
    convId: string,
    attempt: number,
    maxAttempts: number,
    model?: string,
    error?: string | null,
    restoredCheckpoint?: boolean,
  ) => void;
  onCompactionProgress: (
    convId: string,
    stage: ContextCompactionStage,
    error?: string | null,
  ) => void;
  onDone: (convId: string, assistantMessageId?: string, error?: string | null) => void;
  onFollowUpSuggestions: (
    convId: string,
    assistantMessageId: string,
    suggestions: string[],
  ) => void;
  onNewConversationSuggestions: (workspace: string, suggestions: string[]) => void;
  onInterrupted: (convId: string, requestId: string) => void;
  onCancelled: (convId: string) => void;
}
