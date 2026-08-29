import { expect, test } from "bun:test";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createServerManifest, SERVER_ARTIFACTS } from "./server-artifacts.mjs";

test("builds a complete deterministic server artifact manifest", async () => {
  const root = await mkdtemp(join(tmpdir(), "openagent-server-artifacts-"));
  try {
    await mkdir(root, { recursive: true });
    for (const [target, file] of Object.entries(SERVER_ARTIFACTS)) {
      await writeFile(join(root, file), `binary:${target}`);
    }
    const manifest = await createServerManifest({
      artifactsDirectory: root,
      version: "1.2.3",
      protocolVersion: 2,
      sdkSha: "0123456789abcdef0123456789abcdef01234567",
    });
    expect(manifest.schema_version).toBe(1);
    expect(manifest.version).toBe("1.2.3");
    expect(manifest.sdk_sha).toBe("0123456789abcdef0123456789abcdef01234567");
    expect(manifest.protocol).toEqual({ min: 2, max: 2 });
    expect(Object.keys(manifest.artifacts)).toEqual(Object.keys(SERVER_ARTIFACTS));
    for (const artifact of Object.values(manifest.artifacts)) {
      expect(artifact.sha256).toMatch(/^[a-f0-9]{64}$/);
      expect(artifact.size).toBeGreaterThan(0);
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
