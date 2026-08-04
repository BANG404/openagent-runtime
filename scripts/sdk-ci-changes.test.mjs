import assert from "node:assert/strict";
import test from "node:test";

import { classifySdkChanges } from "./sdk-ci-changes.mjs";

const none = {
  rust: false,
  rustPackages: "workspace",
  linuxSandbox: false,
  macosSandbox: false,
  windowsSandbox: false,
  typescript: false,
  harness: false,
  host: false,
};
const all = {
  ...Object.fromEntries(
    Object.keys(none)
      .filter((key) => key !== "rustPackages")
      .map((key) => [key, true]),
  ),
  rustPackages: "workspace",
};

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

test("Harness-only changes select the Harness capability", () => {
  assert.deepEqual(classifySdkChanges(["harness-typescript/src/client.ts"]), {
    ...none,
    harness: true,
  });
});

test("runtime implementation changes select only their Rust package", () => {
  assert.deepEqual(classifySdkChanges(["rust/openagent-runtime/src/model.rs"]), {
    ...none,
    rust: true,
    rustPackages: "openagent-runtime",
  });
});

test("contract changes select only direct downstream compatibility checks", () => {
  assert.deepEqual(classifySdkChanges(["rust/openagent-runtime/src/lib.rs"]), {
    ...none,
    rust: true,
    rustPackages: "openagent-runtime",
    host: true,
  });
  assert.deepEqual(classifySdkChanges(["rust/openagent-protocol/src/lib.rs"]), {
    ...none,
    rust: true,
    rustPackages: "openagent-protocol",
    harness: true,
    host: true,
  });
  assert.deepEqual(classifySdkChanges(["rust/openagent-server/src/main.rs"]), {
    ...none,
    rust: true,
    rustPackages: "openagent-server",
    harness: true,
  });
});

test("multiple Rust modules select only the changed packages", () => {
  assert.deepEqual(
    classifySdkChanges([
      "rust/openagent-runtime/src/model.rs",
      "rust/openagent-app/src/lib.rs",
    ]),
    {
      ...none,
      rust: true,
      rustPackages: "openagent-runtime,openagent-app",
      host: true,
    },
  );
});

test("platform sandbox paths select only the affected sandbox platform", () => {
  assert.deepEqual(
    classifySdkChanges(["rust/openagent-runtime/src/process_sandbox/native/linux.rs"]),
    { ...none, rust: true, rustPackages: "openagent-runtime", linuxSandbox: true },
  );
  assert.deepEqual(
    classifySdkChanges(["rust/openagent-runtime/src/process_sandbox/native/macos.rs"]),
    { ...none, rust: true, rustPackages: "openagent-runtime", macosSandbox: true },
  );
  assert.deepEqual(
    classifySdkChanges(["rust/openagent-runtime/src/process_sandbox/native/windows.rs"]),
    { ...none, rust: true, rustPackages: "openagent-runtime", windowsSandbox: true },
  );
});

test("shared sandbox and Cargo changes select every affected platform", () => {
  assert.deepEqual(
    classifySdkChanges(["rust/openagent-runtime/src/process_sandbox/native.rs"]),
    {
      ...none,
      rust: true,
      rustPackages: "openagent-runtime",
      linuxSandbox: true,
      macosSandbox: true,
      windowsSandbox: true,
    },
  );
  assert.deepEqual(classifySdkChanges(["Cargo.lock"]), all);
});

test("CI router changes and explicit forcing select every capability", () => {
  assert.deepEqual(classifySdkChanges([".github/workflows/ci.yml"]), all);
  assert.deepEqual(classifySdkChanges(["scripts/sdk-auto-merge.mjs"]), all);
  assert.deepEqual(classifySdkChanges([], true), all);
});
