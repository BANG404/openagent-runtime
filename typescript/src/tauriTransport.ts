import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { emit, listen } from "@tauri-apps/api/event";
import type { OpenAgentEventMap, OpenAgentOperationMap } from "./contracts";
import type {
  OpenAgentEvent,
  OpenAgentOperation,
  OpenAgentTransport,
  OpenAgentSubscriptionOptions,
  Unsubscribe,
} from "./transport";

const commandNames = {
  "agent.submit_input": "submit_agent_input",
  "agent.resume_interrupt": "resume_interrupted_chat",
  "agent.submit_interrupt_response": "submit_interrupt_response",
  "conversation.skip_memory_retrieval": "skip_memory_retrieval",
  "conversation.set_stream_paused": "set_chat_stream_paused",
  "gateway.list_commands": "get_agent_commands",
} as const satisfies Partial<Record<OpenAgentOperation, string>>;

const eventNames = {
  "chat.run_started": "chat-run-started",
  "chat.response_started": "chat-response-started",
  "chat.memory_retrieval": "chat-memory-retrieval",
  "chat.chunk": "chat-chunk",
  "chat.thinking_chunk": "chat-thinking-chunk",
  "chat.tool_call": "chat-tool-call",
  "chat.tool_result": "chat-tool-result",
  "chat.file_change": "chat-file-change",
  "chat.checkpoint": "chat-checkpoint",
  "chat.retry": "chat-retry",
  "chat.compaction_progress": "context-compaction-progress",
  "chat.done": "chat-done",
  "chat.follow_up_suggestions": "chat-follow-up-suggestions",
  "conversation.new_suggestions": "new-conversation-suggestions-updated",
  "chat.interrupted": "chat-interrupted",
  "chat.cancelled": "chat-cancelled",
} as const satisfies Partial<Record<OpenAgentEvent, string>>;

export class TauriTransport implements OpenAgentTransport {
  emitLocal<Payload>(event: string, payload?: Payload): Promise<void> {
    return emit(event, payload);
  }

  listenLocal<Payload>(
    event: string,
    handler: (event: { payload: Payload }) => void,
  ): Promise<Unsubscribe> {
    return listen<Payload>(event, handler);
  }

  invokeLocal<Response>(
    command: string,
    args?: Record<string, unknown>,
  ): Promise<Response> {
    return invoke<Response>(command, args);
  }

  request<Operation extends OpenAgentOperation>(
    operation: Operation,
    request: OpenAgentOperationMap[Operation]["request"],
  ): Promise<OpenAgentOperationMap[Operation]["response"]> {
    if (operation === "workspace.open_path") {
      const { path } = request as OpenAgentOperationMap["workspace.open_path"]["request"];
      return invoke("open_path", { path }) as Promise<OpenAgentOperationMap[Operation]["response"]>;
    }
    if (operation === "attachment.repair_blob") {
      const input = request as OpenAgentOperationMap["attachment.repair_blob"]["request"];
      return invoke("repair_attachment_blob_content", {
        blobId: input.blobId,
        name: input.name,
        contentBase64: input.contentBase64,
      }) as Promise<OpenAgentOperationMap[Operation]["response"]>;
    }
    if (operation === "gateway.get_preferences") {
      return invoke<{ theme?: string; language?: string }>("get_settings")
        .then((config) => ({
          theme: config.theme === "light" || config.theme === "dark" ? config.theme : "system",
          language: config.language === "en" ? "en" : "zh",
        })) as Promise<OpenAgentOperationMap[Operation]["response"]>;
    }
    if (operation === "workspace.read_text_snippet") {
      const input = request as OpenAgentOperationMap["workspace.read_text_snippet"]["request"];
      return invoke<{ start_line: number; lines: string[] }>("read_workspace_text_snippet", {
        path: input.path,
        startLine: input.startLine,
        endLine: input.endLine,
      }).then((result) => ({
        startLine: result.start_line,
        lines: result.lines,
      })) as Promise<OpenAgentOperationMap[Operation]["response"]>;
    }
    if (operation === "workspace.resolve_media") {
      const input = request as OpenAgentOperationMap["workspace.resolve_media"]["request"];
      return invoke<{ path: string; mime_type: string }>("resolve_workspace_media_source", {
        path: input.path,
        kind: input.kind,
      }).then((result) => ({
        url: convertFileSrc(result.path),
        mimeType: result.mime_type,
      })) as Promise<OpenAgentOperationMap[Operation]["response"]>;
    }
    if (operation === "workspace.read_html_preview") {
      const { path } = request as OpenAgentOperationMap["workspace.read_html_preview"]["request"];
      return invoke<{ content: string; preview_id: string }>("read_html_preview_file", { path })
        .then((result) => ({
          content: result.content,
          assetBaseUrl: convertFileSrc(result.preview_id, "openagent-html"),
        })) as Promise<OpenAgentOperationMap[Operation]["response"]>;
    }
    const command = commandNames[operation as keyof typeof commandNames];
    if (!command) {
      return Promise.reject(new Error(`Tauri transport does not support ${operation}`));
    }
    return invoke<OpenAgentOperationMap[Operation]["response"]>(
      command,
      request as unknown as Record<string, unknown>,
    );
  }

  subscribe<Event extends OpenAgentEvent>(
    event: Event,
    handler: (payload: OpenAgentEventMap[Event]) => void,
    _options?: OpenAgentSubscriptionOptions,
  ): Promise<Unsubscribe> {
    const eventName = eventNames[event as keyof typeof eventNames];
    if (!eventName) {
      return Promise.reject(new Error(`Tauri transport does not support ${event}`));
    }
    return listen<OpenAgentEventMap[Event]>(eventName, ({ payload }) => handler(payload));
  }
}
