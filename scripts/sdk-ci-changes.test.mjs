import assert from "node:assert/strict";
import test from "node:test";

import { classifySdkChanges } from "./sdk-ci-changes.mjs";

const none = {
  rust: false,
  linuxSandbox: false,
  macosSandbox: false,
  windowsSandbox: false,
  typescript: false,
  harness: false,
  host: false,
};
const all = Object.fromEntries(Object.keys(none).map((key) => [key, true]));

test("documentation changes skip SDK capabilities", () => {
  assert.deepEqual(classifySdkChanges(["README.md", "docs/architecture.md"]), none);
});

test("TypeScript changes select the SDK client and public host", () => {
  assert.deepEqual(classifySdkChanges(["typescript/src/client.ts"]), {
    ...none,
    typescript: true,
    host: true,
  });
});

test("Harness-only changes select the cross-platform Harness matrix", () => {
  assert.deepEqual(classifySdkChanges(["harness-typescript/src/client.ts"]), {
    ...none,
    harness: true,
  });
});

test("runtime changes select Rust and its downstream consumers", () => {
  assert.deepEqual(classifySdkChanges(["rust/openagent-runtime/src/model.rs"]), {
    ...none,
    rust: true,
    harness: true,
    host: true,
  });
});

test("platform sandbox paths select only the affected sandbox platform", () => {
  assert.deepEqual(
    classifySdkChanges(["rust/openagent-runtime/src/process_sandbox/native/linux.rs"]),
    { ...none, rust: true, linuxSandbox: true, harness: true, host: true },
  );
  assert.deepEqual(
    classifySdkChanges(["rust/openagent-runtime/src/process_sandbox/native/macos.rs"]),
    { ...none, rust: true, macosSandbox: true, harness: true, host: true },
  );
  assert.deepEqual(
    classifySdkChanges(["rust/openagent-runtime/src/process_sandbox/native/windows.rs"]),
    { ...none, rust: true, windowsSandbox: true, harness: true, host: true },
  );
});

test("shared sandbox and Cargo changes select every affected platform", () => {
  assert.deepEqual(
    classifySdkChanges(["rust/openagent-runtime/src/process_sandbox/native.rs"]),
    {
      ...none,
      rust: true,
      linuxSandbox: true,
      macosSandbox: true,
      windowsSandbox: true,
      harness: true,
      host: true,
    },
  );
  assert.deepEqual(classifySdkChanges(["Cargo.lock"]), all);
});

test("CI router changes and explicit forcing select every capability", () => {
  assert.deepEqual(classifySdkChanges([".github/workflows/ci.yml"]), all);
  assert.deepEqual(classifySdkChanges([], true), all);
});
