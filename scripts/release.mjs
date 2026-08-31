import { readFile, writeFile } from "node:fs/promises";

const manifests = [
  "rust/openagent-runtime/Cargo.toml",
  "rust/openagent-app/Cargo.toml",
  "rust/openagent-server/Cargo.toml",
];
const cargoPackages = ["openagent-runtime", "openagent-app", "openagent-server"];
const packagePaths = ["harness-typescript/package.json", "typescript/package.json"];
const versionPattern = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/;

function requestedValue(flag) {
  const index = process.argv.indexOf(flag);
  return index >= 0 ? process.argv[index + 1] : undefined;
}

async function versions() {
  const cargo = await Promise.all(
    manifests.map(async (path) => {
      const content = await readFile(path, "utf8");
      const version = content.match(/^version = "([^"]+)"/m)?.[1];
      if (!version) throw new Error(`Missing package version in ${path}`);
      return [path, version];
    }),
  );
  const packages = await Promise.all(
    packagePaths.map(async (path) => {
      const packageJson = JSON.parse(await readFile(path, "utf8"));
      return [path, packageJson.version];
    }),
  );
  const openapi = await readFile("harness-typescript/openapi.yaml", "utf8");
  const openapiVersion = openapi.match(/^  version: ([^\s]+)$/m)?.[1];
  if (!openapiVersion) throw new Error("Missing OpenAPI info.version");
  return [
    ...cargo,
    ...packages,
    ["harness-typescript/openapi.yaml", openapiVersion],
  ];
}

async function verifyProtocolVersion() {
  const rust = await readFile("rust/openagent-protocol/src/lib.rs", "utf8");
  const typescript = await readFile("harness-typescript/src/types.ts", "utf8");
  const openapi = await readFile("harness-typescript/openapi.yaml", "utf8");
  const values = [
    rust.match(/SDK_PROTOCOL_VERSION: u32 = (\d+)/)?.[1],
    typescript.match(/OPENAGENT_HARNESS_PROTOCOL_VERSION = (\d+)/)?.[1],
    openapi.match(/protocol_version: \{ type: integer, const: (\d+) \}/)?.[1],
  ];
  if (values.some((value) => !value) || new Set(values).size !== 1) {
    throw new Error(`Harness protocol versions differ: ${values.join(", ")}`);
  }
}

const setVersion = requestedValue("--set");
if (setVersion) {
  if (!versionPattern.test(setVersion)) throw new Error(`Invalid SemVer: ${setVersion}`);
  for (const path of manifests) {
    const content = await readFile(path, "utf8");
    await writeFile(path, content.replace(/^version = "[^"]+"/m, `version = "${setVersion}"`));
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
  for (const path of packagePaths) {
    const packageJson = JSON.parse(await readFile(path, "utf8"));
    packageJson.version = setVersion;
    await writeFile(path, `${JSON.stringify(packageJson, null, 2)}\n`);
  }
  const openapiPath = "harness-typescript/openapi.yaml";
  const openapi = await readFile(openapiPath, "utf8");
  await writeFile(openapiPath, openapi.replace(/^  version: [^\s]+$/m, `  version: ${setVersion}`));
}

const values = await versions();
await verifyProtocolVersion();
const unique = new Set(values.map(([, version]) => version));
if (unique.size !== 1) {
  throw new Error(`SDK versions differ:\n${values.map(([path, version]) => `${path}: ${version}`).join("\n")}`);
}
const version = values[0][1];
const tag = requestedValue("--verify-tag");
if (tag && tag !== `sdk-v${version}`) {
  throw new Error(`Tag ${tag} does not match SDK version ${version}`);
}
console.log(JSON.stringify({ version, tag: `sdk-v${version}` }));
