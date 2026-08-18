import test from "node:test";
import assert from "node:assert/strict";
import { shouldRunAgentRuntimeModel } from "./test-agent-runtime-model.mjs";

test("real model test runs only for agent runtime changes", () => {
  assert.equal(
    shouldRunAgentRuntimeModel(["rust/openagent-runtime/src/commands/chat_run.rs"]),
    true,
  );
  assert.equal(
    shouldRunAgentRuntimeModel(["rust/openagent-benchmark/src/chat.rs", "docs/model-benchmarks.md"]),
    false,
  );
  assert.equal(shouldRunAgentRuntimeModel([]), false);
});
