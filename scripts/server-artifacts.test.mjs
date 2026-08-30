import assert from "node:assert/strict";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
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
    assert.equal(manifest.schema_version, 1);
    assert.equal(manifest.version, "1.2.3");
    assert.equal(manifest.sdk_sha, "0123456789abcdef0123456789abcdef01234567");
    assert.deepEqual(manifest.protocol, { min: 2, max: 2 });
    assert.deepEqual(Object.keys(manifest.artifacts), Object.keys(SERVER_ARTIFACTS));
    for (const artifact of Object.values(manifest.artifacts)) {
      assert.match(artifact.sha256, /^[a-f0-9]{64}$/);
      assert.ok(artifact.size > 0);
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
