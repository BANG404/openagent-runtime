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
      await writeFile(join(root, `${file}.version.json`), JSON.stringify({
        version: "1.2.3", sdk_protocol: 2,
        plugin_contract: { plugin_protocol: 1, features: ["configuration-v1"] },
      }));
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
    assert.deepEqual(manifest.plugin_contract, { plugin_protocol: 1, features: ["configuration-v1"] });
    assert.deepEqual(Object.keys(manifest.artifacts), Object.keys(SERVER_ARTIFACTS));
    for (const artifact of Object.values(manifest.artifacts)) {
      assert.match(artifact.sha256, /^[a-f0-9]{64}$/);
      assert.ok(artifact.size > 0);
    }
    const identityPath = join(root, `${Object.values(SERVER_ARTIFACTS)[0]}.version.json`);
    for (const identity of [
      { version: "0.1.1", sdk_protocol: 2, plugin_contract: manifest.plugin_contract },
      { version: "1.2.3", sdk_protocol: 3, plugin_contract: manifest.plugin_contract },
      { version: "1.2.3", sdk_protocol: 2, plugin_contract: { plugin_protocol: 2, features: [] } },
      { version: "1.2.3", sdk_protocol: 2 },
    ]) {
      await writeFile(identityPath, JSON.stringify(identity));
      await assert.rejects(createServerManifest({artifactsDirectory: root, version: "1.2.3", protocolVersion: 2}));
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
