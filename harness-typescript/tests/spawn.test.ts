import { afterAll, beforeAll, expect, test } from "bun:test";
import { mkdtemp, mkdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnOpenAgent, type SpawnedOpenAgent } from "../src/node.js";

const serverBinary = process.env.OPENAGENT_SERVER_BINARY;
let root = "";
let workspace = "";
let configDir = "";
let agent: SpawnedOpenAgent | undefined;

beforeAll(async () => {
  if (!serverBinary) return;
  root = await mkdtemp(join(tmpdir(), "openagent-harness-test-"));
  workspace = join(root, "workspace");
  configDir = join(root, "config");
  await mkdir(workspace);
  await mkdir(configDir);
});

afterAll(async () => {
  await agent?.stop();
  if (root) await rm(root, { recursive: true, force: true });
});

const integrationTest = serverBinary ? test : test.skip;

test("spawn integration requires the OpenAgent server binary", () => {
  expect(typeof integrationTest).toBe("function");
});

integrationTest(
  "spawns the private daemon and exercises the public contract",
  async () => {
    agent = await spawnOpenAgent({
      binaryPath: serverBinary!,
      workspace,
      env: { OPENAGENT_HOME: configDir },
    });
    const capabilities = await agent.client.capabilities();
    expect(capabilities.capabilities).toContain("runs");
    const privateApi = await fetch(`${agent.endpoint}/api/workspaces`, {
      headers: { authorization: `Bearer ${agent.token}` },
    });
    expect(privateApi.status).toBe(404);
    const workspaces = await agent.client.listWorkspaces();
    expect(workspaces).toHaveLength(1);
    const session = await agent.client.createSession(workspaces[0].id);
    expect(session.session_id).toBeTruthy();
    expect((await agent.client.getSession(session.session_id)).status).toBe("idle");
    await expect(agent.client.getSession(crypto.randomUUID())).rejects.toMatchObject({
      status: 404,
    });
    await agent.client.deleteSession(session.session_id);
    await agent.stop();
    agent = undefined;
  },
  30_000,
);
