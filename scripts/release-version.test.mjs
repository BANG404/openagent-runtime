import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { bumpSdkVersion, parseSdkVersion, selectSdkBump } from "./release-version.mjs";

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
