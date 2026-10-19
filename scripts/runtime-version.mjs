import { execFileSync } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

export async function readRuntimeVersion(root = new URL("../", import.meta.url)) {
  const manifest = await readFile(new URL("Cargo.toml", root), "utf8");
  const version = /\[workspace\.package\]\s*\r?\nversion = "(\d+\.\d+\.\d+)"/.exec(manifest)?.[1];
  if (!version) throw new Error("Missing Runtime workspace release version");
  return version;
}

export function validateRuntimeIdentity(identity, version) {
  if (identity?.version !== version || !Number.isInteger(identity.sdk_protocol) || identity.sdk_protocol < 1
    || !Number.isInteger(identity.plugin_contract?.plugin_protocol) || identity.plugin_contract.plugin_protocol < 1
    || !Array.isArray(identity.plugin_contract.features)
    || identity.plugin_contract.features.some((feature) => typeof feature !== "string" || !feature)) {
    throw new Error("Runtime binary version or plugin contract does not match the release");
  }
  return identity;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const argument = (name) => process.argv[process.argv.indexOf(name) + 1];
  const version = await readRuntimeVersion();
  if (process.argv.includes("--binary")) {
    const identity = validateRuntimeIdentity(JSON.parse(execFileSync(resolve(argument("--binary")), ["--version-json"],
      { encoding: "utf8", timeout: 15_000, windowsHide: true })), version);
    const content = `${JSON.stringify(identity, null, 2)}\n`;
    if (process.argv.includes("--output")) await writeFile(argument("--output"), content);
    else process.stdout.write(content);
  } else console.log(version);
}
