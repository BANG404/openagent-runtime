import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import { appendFile, chmod, copyFile, mkdir, readFile, writeFile } from "node:fs/promises";
import { EOL } from "node:os";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

const scriptPath = fileURLToPath(import.meta.url);
const root = path.resolve(path.dirname(scriptPath), "..");

function argument(name, fallback) {
  const index = process.argv.indexOf(name);
  return index === -1 ? fallback : process.argv[index + 1];
}

function run(command, args, options = {}) {
  const result = spawnSync(command, args, {
    cwd: root,
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
    ...options,
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    throw new Error(
      `${command} ${args.join(" ")} failed with exit code ${result.status}\n${result.stderr ?? ""}`,
    );
  }
  return result.stdout ?? "";
}

export function pinnedCodexRevision(source) {
  const revision = source?.split("#").at(-1);
  if (!revision || !/^[0-9a-f]{40}$/.test(revision)) {
    throw new Error(`The Codex Linux sandbox source is not pinned: ${source ?? "missing"}`);
  }
  return revision;
}

async function sha256(file) {
  return createHash("sha256").update(await readFile(file)).digest("hex");
}

export async function prepareLinuxSandboxHelper({
  profile = "release",
  targetDirectory = path.join(root, "target", "codex-bwrap"),
  output = path.join(root, "release-artifacts", "codex-bwrap-linux-x64"),
  exportToGitHubEnvironment = false,
} = {}) {
  if (process.platform !== "linux") return { digest: null, revision: null, targetTriple: null };
  if (!new Set(["dev", "release"]).has(profile)) {
    throw new Error(`Unsupported Cargo profile: ${profile}`);
  }

  const cargo = process.env.CARGO ?? "cargo";
  const rustc = process.env.RUSTC ?? "rustc";
  const strip = process.env.STRIP ?? "strip";
  const metadata = JSON.parse(
    run(cargo, ["metadata", "--locked", "--format-version", "1"]),
  );
  const linuxSandboxPackage = metadata.packages.find(
    (candidate) =>
      candidate.name === "codex-linux-sandbox" && candidate.source?.startsWith("git+"),
  );
  if (!linuxSandboxPackage) {
    throw new Error("The pinned Codex Linux sandbox package was not found in SDK metadata.");
  }
  const revision = pinnedCodexRevision(linuxSandboxPackage.source);
  const bwrapManifest = path.resolve(
    path.dirname(linuxSandboxPackage.manifest_path),
    "..",
    "bwrap",
    "Cargo.toml",
  );
  const bwrapMetadata = JSON.parse(
    run(cargo, [
      "metadata",
      "--locked",
      "--no-deps",
      "--format-version",
      "1",
      "--manifest-path",
      bwrapManifest,
    ]),
  );
  const bwrapPackage = bwrapMetadata.packages.find(
    (candidate) =>
      candidate.name === "codex-bwrap" &&
      candidate.targets.some((target) => target.name === "bwrap" && target.kind.includes("bin")),
  );
  if (!bwrapPackage || path.resolve(bwrapPackage.manifest_path) !== bwrapManifest) {
    throw new Error("The pinned Codex checkout does not contain the expected Bubblewrap package.");
  }

  const targetTriple = /^host:\s+(\S+)$/m.exec(run(rustc, ["-vV"]))?.[1];
  if (!targetTriple) throw new Error("Could not resolve the host Rust target triple.");
  const resolvedTargetDirectory = path.resolve(targetDirectory);
  run(
    cargo,
    [
      "build",
      "--locked",
      "--manifest-path",
      bwrapManifest,
      "--package",
      "codex-bwrap",
      "--bin",
      "bwrap",
      "--profile",
      profile,
      "--target",
      targetTriple,
      "--target-dir",
      resolvedTargetDirectory,
    ],
    {
      stdio: "inherit",
      env: {
        ...process.env,
        CFLAGS: [process.env.CFLAGS, "-Wno-missing-field-initializers"]
          .filter(Boolean)
          .join(" "),
      },
    },
  );

  const profileDirectory = profile === "dev" ? "debug" : "release";
  const builtHelper = path.join(resolvedTargetDirectory, targetTriple, profileDirectory, "bwrap");
  if (profile === "release") {
    run(strip, ["--strip-debug", "--strip-unneeded", builtHelper], { stdio: "inherit" });
  }

  const resolvedOutput = path.resolve(output);
  await mkdir(path.dirname(resolvedOutput), { recursive: true });
  await copyFile(builtHelper, resolvedOutput);
  await chmod(resolvedOutput, 0o755);
  const digest = await sha256(resolvedOutput);
  await writeFile(`${resolvedOutput}.sha256`, `${digest}  ${path.basename(resolvedOutput)}\n`);

  const expectedDigest = process.env.CODEX_BWRAP_SHA256;
  if (expectedDigest && expectedDigest !== digest) {
    throw new Error("The rebuilt Codex Bubblewrap helper does not match the selected digest.");
  }
  if (exportToGitHubEnvironment) {
    if (!process.env.GITHUB_ENV) throw new Error("GITHUB_ENV is required with --github-env.");
    await appendFile(process.env.GITHUB_ENV, `CODEX_BWRAP_SHA256=${digest}${EOL}`, "utf8");
  }
  return { digest, revision, targetTriple };
}

if (process.argv[1] && path.resolve(process.argv[1]) === path.resolve(scriptPath)) {
  const result = await prepareLinuxSandboxHelper({
    profile: argument("--profile", "release"),
    targetDirectory: argument("--target-dir", path.join(root, "target", "codex-bwrap")),
    output: argument(
      "--output",
      path.join(root, "release-artifacts", "codex-bwrap-linux-x64"),
    ),
    exportToGitHubEnvironment: process.argv.includes("--github-env"),
  });
  if (result.digest) {
    console.log(`Prepared Codex Bubblewrap ${result.revision} (sha256:${result.digest}).`);
  }
}
