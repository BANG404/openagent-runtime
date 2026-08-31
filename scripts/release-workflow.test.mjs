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

test("SDK publication supports explicit immutable-tag dispatch", () => {
  assert.match(workflow, /push:\r?\n    tags: \["sdk-v\*"\]\r?\n  workflow_dispatch:/);
  assert.match(workflow, /sdk_tag:/);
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
  const serverBuild = workflow.indexOf("build-server:");
  const clientPublish = workflow.indexOf("publish-client:");
  assert.ok(metadataVerification >= 0);
  assert.ok(serverBuild > metadataVerification);
  assert.ok(clientPublish > metadataVerification);
  assert.match(workflow, /node scripts\/release\.mjs --verify-tag/);
  assert.doesNotMatch(workflow, /cargo clippy --workspace/);
  assert.doesNotMatch(workflow, /cargo test --workspace/);
  assert.doesNotMatch(workflow, /OPENAGENT_SERVER_BINARY/);
});

test("release artifact stamping keeps the locked Rust workspace consistent", () => {
  assert.match(releaseScript, /const lockPath = "Cargo\.lock"/);
  assert.match(
    releaseScript,
    /const cargoPackages = \["openagent-runtime", "openagent-app", "openagent-server"\]/,
  );
  assert.match(releaseScript, /Missing Cargo\.lock package/);
});

test("Linux SDK publication embeds and ships the pinned Bubblewrap helper", () => {
  const installDependencies = workflow.indexOf("name: Install Linux Runtime build dependencies");
  const prepare = workflow.indexOf("name: Prepare pinned Linux sandbox helper");
  const build = workflow.indexOf("cargo build --release -p openagent-server", prepare);
  assert.ok(installDependencies >= 0);
  assert.ok(prepare > installDependencies);
  assert.ok(prepare >= 0);
  assert.ok(build > prepare);
  assert.match(workflow, /sudo apt-get install -y binutils libcap-dev pkg-config/);
  assert.match(workflow, /prepare-linux-sandbox-helper\.mjs --profile release --github-env/);
});
