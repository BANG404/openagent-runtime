import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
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

test("auto-merge job grants exactly the permissions required by its policy", () => {
  const workflow = readFileSync(
    new URL("../.github/workflows/ci.yml", import.meta.url),
    "utf8",
  ).replace(/\r\n?/g, "\n");
  const autoMergeJob = workflow.slice(workflow.indexOf("\n  auto-merge:"));
  const permissions = autoMergeJob.match(
    /\n    permissions:\n((?:      [a-z-]+: (?:read|write)\n)+)/,
  );

  assert.ok(permissions, "auto-merge job permissions block is required");
  assert.deepEqual(
    permissions[1]
      .trim()
      .split("\n")
      .map((line) => line.trim())
      .sort(),
    ["contents: write", "pull-requests: read", "statuses: read"],
  );
});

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
