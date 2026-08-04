import assert from "node:assert/strict";
import test from "node:test";

import {
  isEligibleOwnerPullRequest,
  isTrustedSuccessfulStatus,
} from "./sdk-auto-merge.mjs";

const expected = {
  owner: "BANG404",
  defaultBranch: "main",
  validatedSha: "abc123",
};
const eligiblePullRequest = {
  user: { login: "BANG404" },
  base: { ref: "main" },
  head: { sha: "abc123" },
  draft: false,
  state: "open",
};

test("accepts only an open owner-authored PR at the exact validated head", () => {
  assert.equal(isEligibleOwnerPullRequest(eligiblePullRequest, expected), true);
  assert.equal(
    isEligibleOwnerPullRequest(
      { ...eligiblePullRequest, user: { login: "contributor" } },
      expected,
    ),
    false,
  );
  assert.equal(
    isEligibleOwnerPullRequest(
      { ...eligiblePullRequest, head: { sha: "superseded" } },
      expected,
    ),
    false,
  );
  assert.equal(
    isEligibleOwnerPullRequest(
      { ...eligiblePullRequest, draft: true },
      expected,
    ),
    false,
  );
});

test("accepts only the successful SDK status linked to the trusted public workflow", () => {
  assert.equal(
    isTrustedSuccessfulStatus({
      context: "Public SDK CI",
      state: "success",
      target_url: "https://github.com/BANG404/openagent/actions/runs/123",
    }),
    true,
  );
  assert.equal(
    isTrustedSuccessfulStatus({
      context: "Public SDK CI",
      state: "failure",
      target_url: "https://github.com/BANG404/openagent/actions/runs/123",
    }),
    false,
  );
  assert.equal(
    isTrustedSuccessfulStatus({
      context: "Public SDK CI",
      state: "success",
      target_url: "https://example.com/forged",
    }),
    false,
  );
});
