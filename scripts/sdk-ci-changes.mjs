import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { resolve } from "node:path";

const ZERO_SHA = /^0+$/;
const ALL_CAPABILITIES = Object.freeze({
  rust: true,
  linuxSandbox: true,
  macosSandbox: true,
  windowsSandbox: true,
  typescript: true,
  harness: true,
  host: true,
});

/** @param {string[]} files @param {boolean} [forceAll] */
export function classifySdkChanges(files, forceAll = false) {
  const normalized = files.map((file) => file.replaceAll("\\", "/"));
  const routerFiles = new Set([
    ".github/workflows/ci.yml",
    "scripts/sdk-ci-changes.mjs",
    "scripts/sdk-ci-changes.test.mjs",
  ]);
  const all = forceAll || normalized.some((file) => routerFiles.has(file));
  if (all) return { ...ALL_CAPABILITIES };

  const cargoChanged = normalized.some(
    (file) => file === "Cargo.toml" || file === "Cargo.lock" || /\/Cargo\.toml$/.test(file),
  );
  const rustChanged = normalized.some((file) => file.startsWith("rust/"));
  const hostRustChanged = normalized.some(
    (file) =>
      file.startsWith("rust/openagent-protocol/") ||
      file.startsWith("rust/openagent-runtime/") ||
      file.startsWith("rust/openagent-app/") ||
      file.startsWith("rust/static/"),
  );
  const sandboxCommonChanged = normalized.some(
    (file) =>
      file === "rust/openagent-runtime/src/process_sandbox.rs" ||
      file === "rust/openagent-runtime/src/process_sandbox/native.rs",
  );
  const linuxSandboxChanged = normalized.some((file) =>
    file.startsWith("rust/openagent-runtime/src/process_sandbox/native/linux"),
  );
  const macosSandboxChanged = normalized.some((file) =>
    file.startsWith("rust/openagent-runtime/src/process_sandbox/native/macos"),
  );
  const windowsSandboxChanged = normalized.some((file) =>
    file.startsWith("rust/openagent-runtime/src/process_sandbox/native/windows"),
  );
  const typescriptChanged = normalized.some((file) => file.startsWith("typescript/"));
  const harnessChanged = normalized.some((file) => file.startsWith("harness-typescript/"));

  return {
    rust: cargoChanged || rustChanged,
    linuxSandbox: cargoChanged || sandboxCommonChanged || linuxSandboxChanged,
    macosSandbox: cargoChanged || sandboxCommonChanged || macosSandboxChanged,
    windowsSandbox: cargoChanged || sandboxCommonChanged || windowsSandboxChanged,
    typescript: cargoChanged || typescriptChanged,
    harness: cargoChanged || rustChanged || harnessChanged,
    host: cargoChanged || hostRustChanged || typescriptChanged,
  };
}

function changedFiles(baseSha, headSha) {
  return execFileSync("git", ["diff", "--name-only", "--diff-filter=ACDMRT", baseSha, headSha], {
    encoding: "utf8",
  })
    .split(/\r?\n/)
    .map((file) => file.trim())
    .filter(Boolean);
}

function main() {
  let baseSha = process.env.SDK_CI_BASE_SHA?.trim() ?? "";
  const headSha = process.env.SDK_CI_HEAD_SHA?.trim() || "HEAD";
  let forceAll = process.env.SDK_CI_FORCE_ALL === "true" || !baseSha;

  if (!forceAll && ZERO_SHA.test(baseSha)) {
    try {
      baseSha = execFileSync("git", ["rev-parse", `${headSha}^`], { encoding: "utf8" }).trim();
    } catch {
      forceAll = true;
    }
  }

  let files = [];
  if (!forceAll) {
    try {
      files = changedFiles(baseSha, headSha);
    } catch {
      forceAll = true;
    }
  }

  for (const [name, selected] of Object.entries(classifySdkChanges(files, forceAll))) {
    console.log(`${name}=${selected}`);
  }
}

const entry = process.argv[1] ? resolve(process.argv[1]) : "";
if (entry && fileURLToPath(import.meta.url) === entry) main();
