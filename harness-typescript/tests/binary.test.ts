import { expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { currentOpenAgentBinaryTarget, installOpenAgentBinary } from "../src/binary.js";

test("maps supported Node targets to release artifacts", () => {
  expect(currentOpenAgentBinaryTarget("win32", "x64")).toBe("windows-x64");
  expect(currentOpenAgentBinaryTarget("linux", "x64")).toBe("linux-x64");
  expect(currentOpenAgentBinaryTarget("darwin", "arm64")).toBe("macos-arm64");
  expect(currentOpenAgentBinaryTarget("darwin", "x64")).toBe("macos-x64");
  expect(() => currentOpenAgentBinaryTarget("linux", "arm64")).toThrow();
});

test("downloads and verifies a versioned server binary", async () => {
  const root = await mkdtemp(join(tmpdir(), "openagent-binary-test-"));
  const binary = new TextEncoder().encode("server-binary");
  const digest = createHash("sha256").update(binary).digest("hex");
  const manifestUrl = "https://example.test/sdk-v0.1.1/openagent-sdk-manifest.json";
  const requests: string[] = [];
  const fetchRequest = async (input: RequestInfo | URL) => {
    const url = String(input);
    requests.push(url);
    if (url === manifestUrl) {
      return Response.json({
        schema_version: 1,
        version: "0.1.1",
        protocol: { min: 2, max: 2 },
        artifacts: {
          "linux-x64": {
            file: "openagent-server-linux-x64",
            sha256: digest,
            size: binary.length,
          },
        },
      });
    }
    return new Response(binary);
  };

  try {
    const installed = await installOpenAgentBinary({
      manifestUrl,
      installDirectory: root,
      target: "linux-x64",
      fetch: fetchRequest as typeof fetch,
    });
    expect(new Uint8Array(await readFile(installed.path))).toEqual(binary);
    expect(requests).toEqual([
      manifestUrl,
      "https://example.test/sdk-v0.1.1/openagent-server-linux-x64",
    ]);

    await installOpenAgentBinary({
      manifestUrl,
      installDirectory: root,
      target: "linux-x64",
      fetch: fetchRequest as typeof fetch,
    });
    expect(requests).toHaveLength(3);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("rejects a binary that does not match the manifest", async () => {
  const root = await mkdtemp(join(tmpdir(), "openagent-binary-test-"));
  const manifestUrl = "https://example.test/openagent-sdk-manifest.json";
  const fetchRequest = async (input: RequestInfo | URL) =>
    String(input) === manifestUrl
      ? Response.json({
          schema_version: 1,
          version: "0.1.1",
          protocol: { min: 2, max: 2 },
          artifacts: {
            "linux-x64": {
              file: "openagent-server-linux-x64",
              sha256: "0".repeat(64),
              size: 3,
            },
          },
        })
      : new Response("bad");
  try {
    await expect(
      installOpenAgentBinary({
        manifestUrl,
        installDirectory: root,
        target: "linux-x64",
        fetch: fetchRequest as typeof fetch,
      }),
    ).rejects.toThrow("checksum mismatch");
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
