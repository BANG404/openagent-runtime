import { readFile, writeFile } from "node:fs/promises";
import { readPublicProtocol } from "./public-protocol.mjs";

const manifests = ["rust/openagent-runtime/Cargo.toml", "rust/openagent-server/Cargo.toml"];
const cargoPackages = ["openagent-runtime", "openagent-server"];
const versionPattern = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/;

function requestedValue(flag) {
  const index = process.argv.indexOf(flag);
  return index >= 0 ? process.argv[index + 1] : undefined;
}

async function versions() {
  const workspace = await readFile("Cargo.toml", "utf8");
  const workspaceVersion = workspace.match(/\[workspace\.package\]\s*\r?\nversion = "([^"]+)"/)?.[1];
  const cargo = await Promise.all(
    manifests.map(async (path) => {
      const content = await readFile(path, "utf8");
      const version = /^version\.workspace = true$/m.test(content)
        ? workspaceVersion
        : content.match(/^version = "([^"]+)"/m)?.[1];
      if (!version) throw new Error(`Missing package version in ${path}`);
      return [path, version];
    }),
  );
  return cargo;
}

async function verifyProtocolVersion() {
  await readPublicProtocol();
}

const setVersion = requestedValue("--set");
if (setVersion) {
  if (!versionPattern.test(setVersion)) throw new Error(`Invalid SemVer: ${setVersion}`);
  const workspace = await readFile("Cargo.toml", "utf8");
  if (!/\[workspace\.package\]\s*\r?\nversion = "[^"]+"/.test(workspace)) {
    throw new Error("Missing Runtime workspace version");
  }
  await writeFile("Cargo.toml", workspace.replace(/(\[workspace\.package\]\s*\r?\nversion = ")[^"]+"/, (_, prefix) => `${prefix}${setVersion}"`));
  for (const path of manifests) {
    const content = await readFile(path, "utf8");
    if (!/^version\.workspace = true$/m.test(content)) throw new Error(`Package ${path} must inherit the Runtime workspace version`);
  }
  const lockPath = "Cargo.lock";
  let lock = await readFile(lockPath, "utf8");
  for (const packageName of cargoPackages) {
    const packagePattern = new RegExp(
      `(\\[\\[package\\]\\]\\r?\\nname = "${packageName}"\\r?\\nversion = ")[^"]+(")`,
    );
    if (!packagePattern.test(lock)) throw new Error(`Missing Cargo.lock package ${packageName}`);
    lock = lock.replace(packagePattern, (_, prefix, suffix) => prefix + setVersion + suffix);
  }
  await writeFile(lockPath, lock);
}

const values = await versions();
await verifyProtocolVersion();
const unique = new Set(values.map(([, version]) => version));
if (unique.size !== 1) {
  throw new Error(
    `SDK versions differ:\n${values.map(([path, version]) => `${path}: ${version}`).join("\n")}`,
  );
}
const version = values[0][1];
const tag = requestedValue("--verify-tag");
if (tag && tag !== `sdk-v${version}`) {
  throw new Error(`Tag ${tag} does not match SDK version ${version}`);
}
console.log(JSON.stringify({ version, tag: `sdk-v${version}` }));
