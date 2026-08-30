import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const workflow = readFileSync(new URL("../.github/workflows/release.yml", import.meta.url), "utf8");

test("SDK publication supports explicit immutable-tag dispatch", () => {
  assert.match(workflow, /push:\r?\n    tags: \["sdk-v\*"\]\r?\n  workflow_dispatch:/);
  assert.match(workflow, /group: sdk-release-\$\{\{ github\.sha \}\}/);
  assert.match(workflow, /SDK_REF_TYPE/);
  assert.match(workflow, /SDK publication must run from an immutable sdk-v\* tag/);
});
