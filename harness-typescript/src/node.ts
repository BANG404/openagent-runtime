import { randomBytes } from "node:crypto";
import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { createInterface } from "node:readline";
import { OpenAgentHarnessClient } from "./client.js";
export {
  currentOpenAgentBinaryTarget,
  installOpenAgentBinary,
  type InstallOpenAgentBinaryOptions,
  type InstalledOpenAgentBinary,
  type OpenAgentBinaryManifest,
  type OpenAgentBinaryTarget,
} from "./binary.js";

export interface SpawnOpenAgentOptions {
  binaryPath?: string;
  workspace: string;
  listen?: string;
  env?: NodeJS.ProcessEnv;
  startupTimeoutMs?: number;
}

export interface SpawnedOpenAgent {
  client: OpenAgentHarnessClient;
  endpoint: string;
  /** Process-scoped credential. Keep it out of logs and untrusted child processes. */
  token: string;
  process: ChildProcessWithoutNullStreams;
  stop(): Promise<void>;
}

export interface ReloadableOpenAgent {
  readonly current: SpawnedOpenAgent;
  reload(binaryPath?: string): Promise<SpawnedOpenAgent>;
  stop(): Promise<void>;
}

interface ReadyMessage {
  type: "ready";
  endpoint: string;
  protocol: { min: number; max: number };
  version: string;
  pid: number;
}

export async function spawnOpenAgent(
  options: SpawnOpenAgentOptions,
): Promise<SpawnedOpenAgent> {
  const binaryPath = options.binaryPath ?? "openagent-server";
  const token = randomBytes(32).toString("hex");
  const tokenEnv = `OPENAGENT_HARNESS_TOKEN_${process.pid}_${Date.now()}`;
  const child = spawn(
    binaryPath,
    [
      "--workspace",
      options.workspace,
      "--listen",
      options.listen ?? "127.0.0.1:0",
      "--token-env",
      tokenEnv,
      "--output",
      "json",
    ],
    {
      env: { ...process.env, ...options.env, [tokenEnv]: token },
      stdio: ["pipe", "pipe", "pipe"],
      windowsHide: true,
    },
  );

  const timeoutMs = options.startupTimeoutMs ?? 30_000;
  const ready = await new Promise<ReadyMessage>((resolve, reject) => {
    const timeout = setTimeout(() => {
      child.kill();
      reject(new Error(`OpenAgent server did not become ready within ${timeoutMs}ms`));
    }, timeoutMs);
    const lines = createInterface({ input: child.stdout });
    const fail = (error: Error) => {
      clearTimeout(timeout);
      lines.close();
      reject(error);
    };
    child.once("error", fail);
    child.once("exit", (code) => fail(new Error(`OpenAgent server exited before ready (${code})`)));
    lines.on("line", (line) => {
      try {
        const message = JSON.parse(line) as ReadyMessage;
        if (message.type !== "ready") return;
        clearTimeout(timeout);
        child.removeListener("error", fail);
        lines.close();
        resolve(message);
      } catch {
        // Tracing output may precede the machine-readable ready message.
      }
    });
  });

  const stop = async () => {
    if (child.exitCode !== null) return;
    child.kill("SIGTERM");
    await new Promise<void>((resolve) => {
      const timeout = setTimeout(() => {
        child.kill("SIGKILL");
        resolve();
      }, 5_000);
      child.once("exit", () => {
        clearTimeout(timeout);
        resolve();
      });
    });
  };

  return {
    client: new OpenAgentHarnessClient({ endpoint: ready.endpoint, token }),
    endpoint: ready.endpoint,
    token,
    process: child,
    stop,
  };
}

/**
 * Supervises a versioned server process. Reload deliberately crosses a process
 * boundary: the old process stops before the new binary opens durable state.
 */
export async function spawnReloadableOpenAgent(
  options: SpawnOpenAgentOptions,
): Promise<ReloadableOpenAgent> {
  let binaryPath = options.binaryPath;
  let current = await spawnOpenAgent(options);
  return {
    get current() {
      return current;
    },
    async reload(nextBinaryPath = binaryPath) {
      const previousBinaryPath = binaryPath;
      await current.stop();
      try {
        const replacement = await spawnOpenAgent({ ...options, binaryPath: nextBinaryPath });
        binaryPath = nextBinaryPath;
        current = replacement;
        return current;
      } catch (replacementError) {
        try {
          current = await spawnOpenAgent({ ...options, binaryPath: previousBinaryPath });
        } catch (rollbackError) {
          throw new AggregateError(
            [replacementError, rollbackError],
            "OpenAgent server reload and rollback both failed",
          );
        }
        throw replacementError;
      }
    },
    async stop() {
      await current.stop();
    },
  };
}
