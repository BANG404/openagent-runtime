import test from "node:test";
import assert from "node:assert/strict";
import {
  shouldRunAgentRuntimeModel,
  resolveTestModelEnvironment,
  modelTestArguments,
} from "./test-agent-runtime-model.mjs";
import { join } from "node:path";
import { homedir } from "node:os";

test("cache probe explicitly selects only its ignored real-provider test", () => {
  const args = modelTestArguments(true);
  assert.ok(args.some((arg) => arg.endsWith("::real_model_cache_hit_rate")));
  assert.ok(args.includes("--exact"));
  assert.ok(args.includes("--ignored"));
  assert.ok(args.includes("--lib"));
  assert.ok(!args.includes("local_test_model"));
  assert.ok(modelTestArguments().includes("local_test_model"));
});

test("cache mutation matrix is explicit and cannot run with the small probe", () => {
  const args = modelTestArguments(true, true);
  assert.ok(args.some((arg) => arg.endsWith("::real_model_cache_hit_rate_matrix")));
  assert.ok(args.includes("--exact"));
  assert.ok(
    !modelTestArguments(true).some((arg) => arg.endsWith("::real_model_cache_hit_rate_matrix")),
  );
});

test("real model test runs only for agent runtime changes", () => {
  assert.equal(
    shouldRunAgentRuntimeModel(["rust/openagent-runtime/src/commands/chat_run.rs"]),
    true,
  );
  assert.equal(
    shouldRunAgentRuntimeModel([
      "rust/openagent-benchmark/src/chat.rs",
      "docs/model-benchmarks.md",
    ]),
    false,
  );
  assert.equal(shouldRunAgentRuntimeModel([]), false);
});

function devConfig() {
  return {
    defaults: {
      flash_model: { provider_id: "dev", model: "flash-model" },
      chat_model: { provider_id: "dev", model: "chat-model" },
    },
    providers: [
      {
        id: "dev",
        provider: "openai",
        enabled: true,
        api_key: "fixture-key",
        base_url: "https://provider.example/v1",
        openai_api_mode: "chat_completions",
        models: ["flash-model", "chat-model"],
      },
    ],
  };
}
test("explicit model environment bypasses dev configuration and is not mutated", () => {
  const original = { OPENAGENT_TEST_MODEL: "chosen", OPENAGENT_TEST_API_KEY: "override" };
  const result = resolveTestModelEnvironment(original, () => {
    throw new Error("must not read config");
  });
  assert.deepEqual(result.env, original);
  assert.notEqual(result.env, original);
  assert.equal(result.source, "explicit environment");
});
test("dev Flash binding supplies credentials and API mode without reading release or fixture state", () => {
  const original = { OPENAGENT_HOME: "/isolated-native-fixture" };
  const result = resolveTestModelEnvironment(original, (path) => {
    assert.equal(path, join(homedir(), ".openagent-dev", "config.toml"));
    return devConfig();
  });
  assert.equal(result.env.OPENAGENT_TEST_MODEL, "flash-model");
  assert.equal(result.env.OPENAGENT_TEST_PROVIDER, "openai");
  assert.equal(result.env.OPENAGENT_TEST_API_KEY, "fixture-key");
  assert.equal(result.env.OPENAGENT_TEST_OPENAI_API_MODE, "chat_completions");
  assert.deepEqual(original, { OPENAGENT_HOME: "/isolated-native-fixture" });
});
test("custom dev file and explicit request fields take precedence", () => {
  const result = resolveTestModelEnvironment(
    {
      OPENAGENT_TEST_CONFIG: "/custom/config.toml",
      OPENAGENT_TEST_API_KEY: "override",
      OPENAGENT_TEST_BASE_URL: "https://test.example",
      OPENAGENT_TEST_OPENAI_API_MODE: "responses",
    },
    (path) => {
      assert.equal(path, "/custom/config.toml");
      return devConfig();
    },
  );
  assert.equal(result.env.OPENAGENT_TEST_API_KEY, "override");
  assert.equal(result.env.OPENAGENT_TEST_BASE_URL, "https://test.example");
  assert.equal(result.env.OPENAGENT_TEST_OPENAI_API_MODE, "responses");
});
test("chat is used only when no Flash binding is configured", () => {
  const config = devConfig();
  delete config.defaults.flash_model;
  assert.equal(
    resolveTestModelEnvironment({}, () => config).env.OPENAGENT_TEST_MODEL,
    "chat-model",
  );
});
test("disabled, missing, invalid and mismatched dev providers fail before requests", () => {
  for (const mutate of [
    (c) => (c.providers[0].enabled = false),
    (c) => (c.providers[0].api_key = ""),
    (c) => (c.providers[0].models = []),
    (c) => (c.providers = []),
    (c) => (c.providers[0].provider = "unsupported"),
    (c) => (c.providers[0].openai_api_mode = "invalid"),
  ]) {
    const config = devConfig();
    mutate(config);
    assert.throws(() => resolveTestModelEnvironment({}, () => config));
  }
  assert.throws(
    () => resolveTestModelEnvironment({ OPENAGENT_TEST_PROVIDER: "anthropic" }, devConfig),
    /does not match/,
  );
});
