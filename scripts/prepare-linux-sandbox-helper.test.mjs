import assert from "node:assert/strict";
import test from "node:test";
import { pinnedCodexRevision } from "./prepare-linux-sandbox-helper.mjs";

test("accepts only immutable Codex git source revisions", () => {
  const revision = "2b5bdcf67547860f2e5c5a605009a70026796b2b";
  assert.equal(pinnedCodexRevision(`git+https://github.com/openai/codex.git?rev=${revision}#${revision}`), revision);
  assert.throws(() => pinnedCodexRevision("git+https://github.com/openai/codex.git#main"), /not pinned/);
});
