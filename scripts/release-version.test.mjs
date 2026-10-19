import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { bumpSdkVersion, parseSdkVersion, selectSdkBump } from "./release-version.mjs";
import { execFileSync } from "node:child_process";
import { mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

test("qualified source version governs releases and commit semantics enforce its minimum", () => {
  const root = mkdtempSync(join(tmpdir(), "runtime-version-plan-"));
  const git = (...args) => execFileSync("git", args, {cwd: root, encoding: "utf8"}).trim();
  const source = (version, message) => {
    writeFileSync(join(root, "Cargo.toml"), `[workspace.package]\nversion = "${version}"\n`);
    git("add", "."); git("commit", "--allow-empty", "-m", message);
    return git("rev-parse", "HEAD");
  };
  const plan = (sha) => JSON.parse(execFileSync(process.execPath,
    [fileURLToPath(new URL("./release-version.mjs", import.meta.url)), "--sha", sha],
    {cwd: root, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"]}));
  try {
    git("init"); git("config", "user.name", "Version test");
    git("config", "user.email", "version@example.invalid");
    source("4.0.0", "feat: initial"); git("tag", "sdk-v4.0.0");
    const stale = source("4.0.0", "feat: plugin transaction");
    assert.throws(() => plan(stale), /at least 4.1.0/);
    const ready = source("4.1.0", "chore: declare release version");
    assert.equal(plan(ready).version, "4.1.0");
    assert.equal(plan(ready).releaseRequired, true);
    git("tag", "sdk-v4.1.0");
    assert.equal(plan(ready).releaseRequired, false);
    const docs = source("4.1.0", "docs: describe contract");
    assert.equal(plan(docs).releaseSha, ready);
    git("tag", "sdk-v4.2.0");
    assert.throws(() => plan(docs), /disagrees with its release tag/);
  } finally { rmSync(root, {recursive: true, force: true}); }
});

describe("SDK release versioning", () => {
  test("uses Conventional Commit precedence", () => {
    assert.equal(selectSdkBump(["docs: clarify release"]), "none");
    assert.equal(selectSdkBump(["fix(server): handle exit"]), "patch");
    assert.equal(selectSdkBump(["fix: one", "feat(protocol): add event"]), "minor");
    assert.equal(selectSdkBump(["feat(runtime)!: remove legacy transport"]), "major");
    assert.equal(
      selectSdkBump(["refactor: reshape API\n\nBREAKING CHANGE: callers must migrate"]),
      "major",
    );
  });

  test("increments stable SDK tags", () => {
    assert.deepEqual(parseSdkVersion("sdk-v1.2.3"), [1, 2, 3]);
    assert.equal(bumpSdkVersion("sdk-v1.2.3", "patch"), "1.2.4");
    assert.equal(bumpSdkVersion("sdk-v1.2.3", "minor"), "1.3.0");
    assert.equal(bumpSdkVersion("sdk-v1.2.3", "major"), "2.0.0");
  });
});
