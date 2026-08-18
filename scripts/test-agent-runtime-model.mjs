import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

export function shouldRunAgentRuntimeModel(files) {
  return files.some((file) =>
    file.replaceAll("\\", "/").startsWith("rust/openagent-runtime/"),
  );
}

function gitLines(args) {
  const result = spawnSync("git", args, { encoding: "utf8" });
  if (result.status !== 0) {
    throw new Error(result.stderr.trim() || `git ${args.join(" ")} failed`);
  }
  return result.stdout
    .split(/\r?\n/u)
    .map((line) => line.trim())
    .filter(Boolean);
}

function changedFiles(base) {
  return [
    ...new Set([
      ...gitLines(["diff", "--name-only", base, "--"]),
      ...gitLines(["ls-files", "--others", "--exclude-standard"]),
    ]),
  ].sort();
}

export function main(argv = process.argv.slice(2)) {
  const baseIndex = argv.indexOf("--base");
  const base = baseIndex >= 0 ? argv[baseIndex + 1] : "origin/main";
  if (!base) {
    throw new Error("--base requires a Git revision");
  }
  const files = changedFiles(base);
  if (!shouldRunAgentRuntimeModel(files)) {
    console.log(
      `[agent-runtime-model] skipped: no rust/openagent-runtime changes relative to ${base}`,
    );
    return 0;
  }
  if (!process.env.OPENAGENT_TEST_MODEL?.trim()) {
    throw new Error(
      "OPENAGENT_TEST_MODEL is required because rust/openagent-runtime changed",
    );
  }
  console.log(
    `[agent-runtime-model] running: ${files.filter((file) => file.replaceAll("\\", "/").startsWith("rust/openagent-runtime/")).length} runtime file(s) changed`,
  );
  console.log(
    `[agent-runtime-model] model=${process.env.OPENAGENT_TEST_MODEL}; provider=${process.env.OPENAGENT_TEST_PROVIDER || "openai"}`,
  );
  const cargo = spawnSync(
    "cargo",
    [
      "test",
      "-p",
      "openagent-runtime",
      "local_test_model",
      "--",
      "--ignored",
      "--test-threads=1",
      "--nocapture",
    ],
    { stdio: "inherit" },
  );
  if (cargo.error) throw cargo.error;
  if (cargo.status !== 0) {
    throw new Error(`agent runtime real-model tests failed with status ${cargo.status}`);
  }
  console.log("[agent-runtime-model] passed; runtime trace remained in the isolated test store");
  return 0;
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  try {
    process.exitCode = main();
  } catch (error) {
    console.error(`[agent-runtime-model] failed: ${error.message}`);
    process.exitCode = 1;
  }
}
