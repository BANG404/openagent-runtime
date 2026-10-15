import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { readPublicProtocol } from "./public-protocol.mjs";

test("release metadata reads the Rust-pinned public contract without private copies", async () => {
  let requested;
  const value = await readPublicProtocol({
    fetcher: async (url, options) => {
      requested = String(url);
      assert.equal(options.redirect, "error");
      return new Response(
        "pub const SDK_PROTOCOL_VERSION: u32 = 3;\npub const PLUGIN_PROTOCOL_VERSION: u32 = 1;\n",
      );
    },
  });
  assert.deepEqual(value, { sdk_protocol: 3, plugin_protocol: 1 });
  assert.match(
    requested,
    /^https:\/\/raw\.githubusercontent\.com\/BANG404\/openagent\/[a-f0-9]{40}\/crates\/openagent-protocol\/src\/lib\.rs$/,
  );
});

test("unavailable or malformed public contracts stop publication", async () => {
  for (const response of [
    new Response("", { status: 404 }),
    new Response("pub const SDK_PROTOCOL_VERSION: u32 = 0;"),
  ]) {
    await assert.rejects(readPublicProtocol({ fetcher: async () => response }));
  }
});

test("moving dependency references are rejected before making a request", async () => {
  const root = await mkdtemp(join(tmpdir(), "openagent-public-protocol-"));
  try {
    const manifest = join(root, "Cargo.toml");
    await writeFile(
      manifest,
      'openagent-protocol = { git = "https://github.com/BANG404/openagent.git", branch = "main" }\n',
    );
    await assert.rejects(
      readPublicProtocol({
        manifest,
        fetcher: async () => {
          throw new Error("must not fetch");
        },
      }),
      /immutable/,
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
