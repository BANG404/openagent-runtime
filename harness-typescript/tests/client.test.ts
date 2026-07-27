import { describe, expect, test } from "bun:test";
import {
  OpenAgentHarnessClient,
  OpenAgentHarnessError,
  type HarnessEventEnvelope,
} from "../src/index.js";

const token = "test-token";

describe("OpenAgentHarnessClient", () => {
  test("sends bearer authentication and validates the protocol", async () => {
    const fetchMock = async (_input: RequestInfo | URL, init?: RequestInit) => {
      expect(new Headers(init?.headers).get("authorization")).toBe(`Bearer ${token}`);
      return Response.json({
        protocol_version: 2,
        server_version: "0.1.0",
        capabilities: ["runs"],
      });
    };
    const client = new OpenAgentHarnessClient({
      endpoint: "http://127.0.0.1:1234/",
      token,
      fetch: fetchMock,
    });
    expect((await client.capabilities()).capabilities).toEqual(["runs"]);
  });

  test("rejects an incompatible server protocol", async () => {
    const client = new OpenAgentHarnessClient({
      endpoint: "http://127.0.0.1:1234",
      token,
      fetch: async () => Response.json({ protocol_version: 99, capabilities: [] }),
    });
    await expect(client.capabilities()).rejects.toBeInstanceOf(OpenAgentHarnessError);
  });

  test("parses fragmented CRLF SSE events", async () => {
    const envelope: HarnessEventEnvelope = {
      protocol_version: 2,
      run_id: "run-1",
      sequence: 1,
      event_type: "run.state",
      data: {
        run_id: "run-1",
        session_id: "session-1",
        status: "completed",
        messages: [],
        interrupts: [],
        created_at: 1,
      },
    };
    const encoded = new TextEncoder().encode(
      `id: 1\r\nevent: run.state\r\ndata: ${JSON.stringify(envelope)}\r\n\r\n`,
    );
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(encoded.slice(0, 17));
        controller.enqueue(encoded.slice(17));
        controller.close();
      },
    });
    const client = new OpenAgentHarnessClient({
      endpoint: "http://127.0.0.1:1234",
      token,
      fetch: async () => new Response(body, { status: 200 }),
    });
    const events: HarnessEventEnvelope[] = [];
    for await (const event of client.events("run-1")) events.push(event);
    expect(events).toEqual([envelope]);
  });

  test("surfaces structured API failures", async () => {
    const client = new OpenAgentHarnessClient({
      endpoint: "http://127.0.0.1:1234",
      token,
      fetch: async () => Response.json({ error: "denied" }, { status: 403 }),
    });
    await expect(client.listWorkspaces()).rejects.toMatchObject({
      message: "denied",
      status: 403,
    });
  });
});
