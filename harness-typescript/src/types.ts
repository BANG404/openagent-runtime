export const OPENAGENT_HARNESS_PROTOCOL_VERSION = 2;

export interface HarnessCapabilities {
  protocol_version: number;
  server_version: string;
  capabilities: string[];
}

export interface HarnessWorkspace {
  id: string;
  name: string;
}

export interface HarnessSession {
  session_id: string;
  title?: string | null;
  status?: "idle" | "running" | "interrupted";
}

export interface ModelBinding {
  provider_id: string;
  model: string;
}

export interface CreateRunRequest {
  input: string;
  attachments?: string[];
  model?: ModelBinding;
  idempotencyKey?: string;
}

export interface HarnessRunAccepted {
  run_id: string;
  session_id: string;
  status: "accepted";
}

export type HarnessRunStatus =
  | "accepted"
  | "running"
  | "interrupted"
  | "completed"
  | "cancelled"
  | "failed";

export interface HarnessMessage {
  id: string;
  role: "user" | "assistant" | string;
  text: string;
  status: "completed" | "aborted";
  timestamp: number;
}

export interface HarnessInterrupt {
  id: string;
  kind: "ask_user" | "tool_approval" | "render_mermaid" | string;
  tool_name: string;
  arguments: unknown;
  fields: unknown[];
}

export interface HarnessRunState {
  run_id: string;
  session_id: string;
  status: HarnessRunStatus;
  checkpoint_id?: string | null;
  messages: HarnessMessage[];
  interrupts: HarnessInterrupt[];
  created_at: number;
}

export interface HarnessEventEnvelope {
  protocol_version: number;
  run_id: string;
  sequence: number;
  event_type: "run.state";
  data: HarnessRunState;
}

export interface UploadedAttachment {
  path: string;
  name: string;
  kind: "image" | "document";
  mime_type: string;
}

export interface HarnessClientOptions {
  endpoint: string;
  token: string;
  fetch?: HarnessFetch;
}

export type HarnessFetch = (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>;

export interface RunEventOptions {
  signal?: AbortSignal;
}
