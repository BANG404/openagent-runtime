import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const workflow = readFileSync(new URL("../.github/workflows/release.yml", import.meta.url), "utf8");

test("SDK publication supports explicit immutable-tag dispatch", () => {
  assert.match(workflow, /push:\r?\n    tags: \["sdk-v\*"\]\r?\n  workflow_dispatch:/);
  assert.match(workflow, /sdk_tag:/);
  assert.match(workflow, /group: sdk-release-\$\{\{ inputs\.sdk_tag \|\| github\.sha \}\}/);
  assert.match(workflow, /ref: \$\{\{ env\.SDK_RELEASE_TAG \}\}/);
  assert.match(workflow, /SDK publication requires an immutable sdk-v\* tag/);
  assert.doesNotMatch(workflow, /GITHUB_REF_NAME#sdk-v/);
});
