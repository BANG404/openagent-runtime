import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const workflow = readFileSync(new URL("../.github/workflows/release.yml", import.meta.url), "utf8");
const releaseScript = readFileSync(new URL("./release.mjs", import.meta.url), "utf8");
const ciWorkflow = readFileSync(new URL("../.github/workflows/ci.yml", import.meta.url), "utf8");
const prepareWorkflow = readFileSync(
  new URL("../.github/workflows/prepare-release.yml", import.meta.url),
  "utf8",
);
const internalClientPackage = JSON.parse(
  readFileSync(new URL("../typescript/package.json", import.meta.url), "utf8"),
);

test("SDK publication supports explicit immutable-tag dispatch", () => {
  assert.match(workflow, /push:\r?\n    tags: \["sdk-v\*"\]\r?\n  workflow_dispatch:/);
  assert.match(workflow, /sdk_tag:/);
  assert.match(workflow, /operation:/);
  assert.match(workflow, /- publish\r?\n          - stage/);
  assert.match(workflow, /group: sdk-release-\$\{\{ inputs\.sdk_tag \|\| github\.sha \}\}/);
  assert.match(workflow, /ref: \$\{\{ env\.SDK_RELEASE_TAG \}\}/);
  assert.match(workflow, /SDK publication requires an immutable sdk-v\* tag/);
  assert.doesNotMatch(workflow, /GITHUB_REF_NAME#sdk-v/);
});

test("SDK CI path-selects manual runs without weakening full qualification", () => {
  assert.match(ciWorkflow, /run-name: SDK CI \$\{\{ inputs\.sdk_sha \|\| github\.sha \}\}/);
  assert.match(ciWorkflow, /sdk_sha:/);
  assert.match(
    ciWorkflow,
    /full:\r?\n        description: Run release-grade workspace and cross-platform qualification/,
  );
  assert.match(ciWorkflow, /default: true/);
  assert.match(ciWorkflow, /git merge-base --is-ancestor/);
  assert.match(
    ciWorkflow,
    /SDK_CI_BASE_SHA: \$\{\{ github\.event\.before \|\| format\('\{0\}\^', steps\.source\.outputs\.sha\) \}\}/,
  );
  assert.match(ciWorkflow, /SDK_CI_HEAD_SHA: \$\{\{ steps\.source\.outputs\.sha \}\}/);
  assert.match(ciWorkflow, /SDK_CI_FORCE_ALL: \$\{\{ env\.SDK_CI_FULL \}\}/);
  assert.match(ciWorkflow, /-f "inputs\[full\]=\$SDK_CI_FULL"/);
  assert.match(ciWorkflow, /SDK_SHA: \$\{\{ steps\.source\.outputs\.sha \}\}/);
});

test("SDK tags are created only after full public qualification", () => {
  const qualification = prepareWorkflow.indexOf("Require successful full SDK qualification");
  const tagPush = prepareWorkflow.indexOf("Push immutable SDK release tag");
  assert.ok(qualification >= 0);
  assert.ok(tagPush > qualification);
  assert.match(prepareWorkflow, /Public SDK full validation passed/);
});

test("SDK publication reuses full qualification instead of repeating source validation", () => {
  const metadataVerification = workflow.indexOf("name: Verify release metadata");
  assert.ok(metadataVerification >= 0);
  assert.match(workflow, /node scripts\/release\.mjs --verify-tag/);
  assert.match(workflow, /repository: BANG404\/openagent/);
  assert.match(workflow, /pattern: sdk-development-runtime-\*/);
  assert.match(workflow, /run-id: \$\{\{ needs\.qualify\.outputs\.public_run_id \}\}/);
  assert.match(workflow, /name: sdk-release-candidate-\$\{\{ env\.SDK_RELEASE_TAG \}\}/);
  assert.match(workflow, /path: release-artifacts\/\*/);
  assert.doesNotMatch(workflow, /name: sdk-release-manifest-/);
  assert.doesNotMatch(workflow, /build-server:/);
  assert.doesNotMatch(workflow, /cargo clippy --workspace/);
  assert.doesNotMatch(workflow, /cargo test --workspace/);
  assert.doesNotMatch(workflow, /cargo build --release -p openagent-server/);
  assert.doesNotMatch(workflow, /OPENAGENT_SERVER_BINARY/);
  assert.doesNotMatch(workflow, /harness-typescript|verify-harness|publish-harness/i);
});

test("host-driven staging validates Runtime artifacts without publishing an npm client", () => {
  assert.match(workflow, /SDK_RELEASE_OPERATION:/);
  assert.match(workflow, /name: Upload staged SDK Runtime candidate/);
  assert.match(workflow, /name: sdk-release-candidate-\$\{\{ env\.SDK_RELEASE_TAG \}\}/);
  assert.match(
    workflow,
    /name: Publish private core binaries\r?\n        if: env\.SDK_RELEASE_OPERATION == 'publish'/,
  );
  assert.doesNotMatch(workflow, /npm|harness/i);
});

test("SDK release contains no public client or npm publication path", () => {
  assert.doesNotMatch(workflow, /harness-typescript|openagent-harness|verify-harness|publish-harness/i);
  assert.doesNotMatch(workflow, /npm|NODE_AUTH_TOKEN|NPM_TOKEN/i);
  assert.equal(internalClientPackage.private, true);
  assert.equal(internalClientPackage.publishConfig, undefined);
});

test("release artifact stamping keeps the locked Rust workspace consistent", () => {
  assert.match(releaseScript, /const lockPath = "Cargo\.lock"/);
  assert.match(
    releaseScript,
    /const cargoPackages = \["openagent-runtime", "openagent-app", "openagent-server"\]/,
  );
  assert.match(releaseScript, /Missing Cargo\.lock package/);
});

test("SDK publication waits for the exact successful public artifact run", () => {
  assert.match(workflow, /\.target_url/);
  assert.match(workflow, /\/actions\/runs\/\(\[0-9\]\+\)\$/);
  assert.match(workflow, /repos\/BANG404\/openagent\/actions\/runs\/\$run_id/);
  assert.match(workflow, /Public SDK artifact run \$run_id completed with \$conclusion/);
  const readerTokens = workflow.match(/name: Create public CI reader token/g) ?? [];
  assert.equal(readerTokens.length, 2);
  assert.doesNotMatch(workflow, /permission-actions:/);
  assert.doesNotMatch(workflow, /permission-contents:/);
});
