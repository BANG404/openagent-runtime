import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

function readDevConfig(path) {
  if (!globalThis.Bun?.TOML?.parse) throw new Error("run the real-model gate with Bun");
  try {
    return globalThis.Bun.TOML.parse(readFileSync(path, "utf8"));
  } catch {
    // TOML parser diagnostics can contain the source line, including credentials.
    throw new Error(
      "cannot read or parse the dev test configuration; configure the dev Flash model or set OPENAGENT_TEST_MODEL explicitly",
    );
  }
}

export function resolveTestModelEnvironment(environment = process.env, readConfig = readDevConfig) {
  const env = { ...environment };
  if (env.OPENAGENT_TEST_MODEL?.trim()) return { env, source: "explicit environment" };
  const configPath =
    env.OPENAGENT_TEST_CONFIG?.trim() || join(homedir(), ".openagent-dev", "config.toml");
  const config = readConfig(configPath);
  const flash = config?.defaults?.flash_model;
  const binding = flash?.provider_id && flash?.model ? flash : config?.defaults?.chat_model;
  const provider = config?.providers?.find((entry) => entry.id === binding?.provider_id);
  if (
    !binding?.model?.trim() ||
    !provider ||
    provider.enabled === false ||
    !provider.models?.includes(binding.model)
  ) {
    throw new Error("dev configuration has no enabled default Flash/Chat model binding");
  }
  if (!["openai", "anthropic"].includes(provider.provider))
    throw new Error(
      "dev test provider must be openai or anthropic; set OPENAGENT_TEST_MODEL explicitly to select another test binding",
    );
  if (
    env.OPENAGENT_TEST_PROVIDER?.trim() &&
    env.OPENAGENT_TEST_PROVIDER.trim().toLowerCase() !== provider.provider
  )
    throw new Error(
      "OPENAGENT_TEST_PROVIDER does not match the selected dev provider; also set OPENAGENT_TEST_MODEL explicitly",
    );
  const apiKey = env.OPENAGENT_TEST_API_KEY?.trim() || provider.api_key?.trim();
  if (!apiKey) throw new Error("selected dev test provider has no API credential");
  env.OPENAGENT_TEST_MODEL = binding.model;
  env.OPENAGENT_TEST_PROVIDER = provider.provider;
  env.OPENAGENT_TEST_API_KEY = apiKey;
  env.OPENAGENT_TEST_BASE_URL = env.OPENAGENT_TEST_BASE_URL?.trim() || provider.base_url || "";
  env.OPENAGENT_TEST_OPENAI_API_MODE =
    env.OPENAGENT_TEST_OPENAI_API_MODE?.trim() || provider.openai_api_mode || "responses";
  if (!["responses", "chat_completions"].includes(env.OPENAGENT_TEST_OPENAI_API_MODE))
    throw new Error("invalid dev OpenAI API mode");
  return { env, source: "dev configuration" };
}

export function shouldRunAgentRuntimeModel(files) {
  return files.some((file) => file.replaceAll("\\", "/").startsWith("rust/openagent-runtime/"));
}

export function modelTestArguments(cacheHitRate = false, cacheMatrix = false) {
  return [
    "test",
    "-p",
    "openagent-runtime",
    "--lib",
    cacheMatrix
      ? "commands::memory_drafts_agents::cache_hit_rate_tests::matrix::real_model_cache_hit_rate_matrix"
      : cacheHitRate
        ? "commands::memory_drafts_agents::cache_hit_rate_tests::real_model_cache_hit_rate"
        : "local_test_model",
    "--",
    ...(cacheHitRate || cacheMatrix ? ["--exact"] : []),
    "--ignored",
    "--test-threads=1",
    "--nocapture",
  ];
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
  const cacheMatrix = argv.includes("--cache-matrix");
  const cacheHitRate = argv.includes("--cache-hit-rate") || cacheMatrix;
  const baseIndex = argv.indexOf("--base");
  const base = baseIndex >= 0 ? argv[baseIndex + 1] : "origin/main";
  if (!base) {
    throw new Error("--base requires a Git revision");
  }
  const files = changedFiles(base);
  if (!cacheHitRate && !shouldRunAgentRuntimeModel(files)) {
    console.log(
      `[agent-runtime-model] skipped: no rust/openagent-runtime changes relative to ${base}`,
    );
    return 0;
  }
  const { env, source } = resolveTestModelEnvironment();
  console.log(
    `[agent-runtime-model] running: ${files.filter((file) => file.replaceAll("\\", "/").startsWith("rust/openagent-runtime/")).length} runtime file(s) changed`,
  );
  console.log(
    `[agent-runtime-model] source=${source}; model=${env.OPENAGENT_TEST_MODEL}; provider=${env.OPENAGENT_TEST_PROVIDER || "openai"}`,
  );
  const cargo = spawnSync("cargo", modelTestArguments(cacheHitRate, cacheMatrix), {
    stdio: "inherit",
    env,
  });
  if (cargo.error) throw cargo.error;
  if (cargo.status !== 0) {
    throw new Error(`agent runtime real-model tests failed with status ${cargo.status}`);
  }
  console.log(
    "[agent-runtime-model] passed; dev configuration and conversations were not modified",
  );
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
