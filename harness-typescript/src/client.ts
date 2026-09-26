import {
  OPENAGENT_HARNESS_PROTOCOL_VERSION,
  type CreateRunRequest,
  type HarnessCapabilities,
  type HarnessClientOptions,
  type HarnessEventEnvelope,
  type HarnessFetch,
  type HarnessRunAccepted,
  type HarnessRunState,
  type HarnessSession,
  type HarnessWorkspace,
  type RunEventOptions,
  type UploadedAttachment,
} from "./types.js";

export class OpenAgentHarnessError extends Error {
  constructor(
    message: string,
    readonly status?: number,
  ) {
    super(message);
    this.name = "OpenAgentHarnessError";
  }
}

export class OpenAgentHarnessClient {
  private readonly endpoint: string;
  private readonly token: string;
  private readonly fetchRequest: HarnessFetch;

  constructor(options: HarnessClientOptions) {
    this.endpoint = options.endpoint.replace(/\/$/, "");
    this.token = options.token;
    this.fetchRequest = options.fetch ?? globalThis.fetch.bind(globalThis);
  }

  async capabilities(): Promise<HarnessCapabilities> {
    const capabilities = await this.request<HarnessCapabilities>("/v1/capabilities");
    if (capabilities.protocol_version !== OPENAGENT_HARNESS_PROTOCOL_VERSION) {
      throw new OpenAgentHarnessError(
        `OpenAgent protocol mismatch: server ${capabilities.protocol_version}, client ${OPENAGENT_HARNESS_PROTOCOL_VERSION}`,
      );
    }
    return capabilities;
  }

  listWorkspaces(): Promise<HarnessWorkspace[]> {
    return this.request("/v1/workspaces");
  }

  createSession(workspaceId: string, roleId?: string): Promise<HarnessSession> {
    return this.request("/v1/sessions", {
      method: "POST",
      body: JSON.stringify({ workspace_id: workspaceId, role_id: roleId }),
    });
  }

  getSession(sessionId: string): Promise<HarnessSession> {
    return this.request(`/v1/sessions/${encodeURIComponent(sessionId)}`);
  }

  async deleteSession(sessionId: string): Promise<void> {
    await this.request(`/v1/sessions/${encodeURIComponent(sessionId)}`, { method: "DELETE" });
  }

  uploadAttachment(name: string, contentBase64: string): Promise<UploadedAttachment> {
    return this.request("/v1/attachments", {
      method: "POST",
      body: JSON.stringify({ name, content_base64: contentBase64 }),
    });
  }

  createRun(sessionId: string, input: CreateRunRequest): Promise<HarnessRunAccepted> {
    return this.request(`/v1/sessions/${encodeURIComponent(sessionId)}/runs`, {
      method: "POST",
      body: JSON.stringify({
        input: input.input,
        attachments: input.attachments ?? [],
        model: input.model,
        idempotency_key: input.idempotencyKey,
      }),
    });
  }

  getRun(runId: string): Promise<HarnessRunState> {
    return this.request(`/v1/runs/${encodeURIComponent(runId)}`);
  }

  async cancelRun(runId: string): Promise<void> {
    await this.request(`/v1/runs/${encodeURIComponent(runId)}/cancel`, { method: "POST" });
  }

  async respondToInterrupt(runId: string, interruptId: string, response: unknown): Promise<void> {
    await this.request(
      `/v1/runs/${encodeURIComponent(runId)}/interrupts/${encodeURIComponent(interruptId)}/response`,
      { method: "POST", body: JSON.stringify({ response }) },
    );
  }

  async *events(
    runId: string,
    options: RunEventOptions = {},
  ): AsyncGenerator<HarnessEventEnvelope> {
    const response = await this.fetchRequest(
      this.url(`/v1/runs/${encodeURIComponent(runId)}/events`),
      { headers: this.headers(), signal: options.signal },
    );
    if (!response.ok || !response.body) {
      throw await this.responseError(response);
    }
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    try {
      while (true) {
        const { value, done } = await reader.read();
        buffer += decoder.decode(value, { stream: !done });
        buffer = buffer.replaceAll("\r\n", "\n");
        let boundary: number;
        while ((boundary = buffer.indexOf("\n\n")) >= 0) {
          const block = buffer.slice(0, boundary).replaceAll("\r", "");
          buffer = buffer.slice(boundary + 2);
          const data = block
            .split("\n")
            .filter((line) => line.startsWith("data:"))
            .map((line) => line.slice(5).trimStart())
            .join("\n");
          if (!data) continue;
          const event = JSON.parse(data) as HarnessEventEnvelope;
          if (event.protocol_version !== OPENAGENT_HARNESS_PROTOCOL_VERSION) {
            throw new OpenAgentHarnessError(
              `OpenAgent event protocol mismatch: ${event.protocol_version}`,
            );
          }
          yield event;
        }
        if (done) break;
      }
    } finally {
      await reader.cancel().catch(() => undefined);
    }
  }

  async runToCompletion(
    sessionId: string,
    input: CreateRunRequest,
    options: RunEventOptions = {},
  ): Promise<HarnessRunState> {
    const accepted = await this.createRun(sessionId, input);
    for await (const event of this.events(accepted.run_id, options)) {
      if (["completed", "cancelled", "failed"].includes(event.data.status)) {
        return event.data;
      }
    }
    return this.getRun(accepted.run_id);
  }

  private async request<T>(path: string, init: RequestInit = {}): Promise<T> {
    const response = await this.fetchRequest(this.url(path), {
      ...init,
      headers: {
        ...this.headers(),
        ...(init.body ? { "content-type": "application/json" } : {}),
        ...init.headers,
      },
    });
    if (!response.ok) throw await this.responseError(response);
    if (response.status === 204) return undefined as T;
    return response.json() as Promise<T>;
  }

  private headers(): Record<string, string> {
    return { authorization: `Bearer ${this.token}` };
  }

  private url(path: string): string {
    return `${this.endpoint}${path}`;
  }

  private async responseError(response: Response): Promise<OpenAgentHarnessError> {
    const payload = (await response.json().catch(() => null)) as { error?: string } | null;
    return new OpenAgentHarnessError(
      payload?.error ?? `${response.status} ${response.statusText}`,
      response.status,
    );
  }
}
