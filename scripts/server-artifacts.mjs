import { createHash } from "node:crypto";
import { readFile, stat, writeFile } from "node:fs/promises";
import { basename, join } from "node:path";
import { fileURLToPath } from "node:url";
import { validateRuntimeIdentity } from "./runtime-version.mjs";

export const SERVER_ARTIFACTS = {
  "linux-x64": "openagent-server-linux-x64",
  "macos-arm64": "openagent-server-macos-arm64",
  "macos-x64": "openagent-server-macos-x64",
  "windows-x64": "openagent-server-windows-x64.exe",
};

export async function createServerManifest({ artifactsDirectory, version, protocolVersion, sdkSha }) {
  const artifacts = {};
  let pluginContract;
  for (const [target, file] of Object.entries(SERVER_ARTIFACTS)) {
    const path = join(artifactsDirectory, file);
    const bytes = await readFile(path);
    const identity = JSON.parse(await readFile(`${path}.version.json`, "utf8"));
    validateRuntimeIdentity(identity, version.split("+")[0]);
    if (identity.sdk_protocol !== protocolVersion) throw new Error("Runtime binary protocol differs from release manifest");
    if (pluginContract && JSON.stringify(pluginContract) !== JSON.stringify(identity.plugin_contract)) {
      throw new Error("Platform Runtime binaries disagree on the plugin contract");
    }
    pluginContract = identity.plugin_contract;
    artifacts[target] = {
      file: basename(file),
      sha256: createHash("sha256").update(bytes).digest("hex"),
      size: (await stat(path)).size,
    };
  }
  return {
    schema_version: 1,
    version,
    ...(sdkSha ? { sdk_sha: sdkSha } : {}),
    protocol: { min: protocolVersion, max: protocolVersion },
    plugin_contract: pluginContract,
    artifacts,
  };
}

async function main() {
  const arguments_ = process.argv.slice(2);
  const value = (name) => {
    const index = arguments_.indexOf(name);
    return index >= 0 ? arguments_[index + 1] : undefined;
  };
  const artifactsDirectory = value("--artifacts");
  const output = value("--output");
  const version = value("--version");
  const sdkSha = value("--sdk-sha");
  const protocolVersion = Number(value("--protocol"));
  if (!artifactsDirectory || !output || !version || !Number.isInteger(protocolVersion)) {
    throw new Error(
      "Usage: server-artifacts.mjs --artifacts <dir> --output <file> --version <semver> --protocol <integer>",
    );
  }
  if (sdkSha && !/^[0-9a-f]{40}$/.test(sdkSha)) {
    throw new Error("SDK SHA must be a full lowercase commit SHA");
  }
  const manifest = await createServerManifest({
    artifactsDirectory,
    version,
    protocolVersion,
    sdkSha,
  });
  await writeFile(output, `${JSON.stringify(manifest, null, 2)}\n`);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  await main();
}
