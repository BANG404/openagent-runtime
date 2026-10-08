import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const workflow = readFileSync(
  new URL("../.github/workflows/release.yml", import.meta.url),
  "utf8",
).replaceAll("\r\n", "\n");
const step = workflow.slice(
  workflow.indexOf(
    "      - name: Publish compatible standard packages before Runtime",
  ),
);
const script = step
  .match(/ {8}run: \|\n((?: {10}.*\n|\n)+)/)[1]
  .replace(/^ {10}/gm, "");
const mocks = `
sleep() { :; }
git() { echo immutable-sdk-sha; }
gh() {
  if [[ "$1 $2" == 'workflow run' ]]; then return 0; fi
  if [[ "$1" != api ]]; then echo 'Unsupported CLI command' >&2; return 2; fi
  local count=0
  read -r count < "$COUNTER_FILE" || true
  count=$((count + 1))
  printf '%s\\n' "$count" > "$COUNTER_FILE"
  if [[ "$MOCK_MODE" == exhausted ||
        ( "$MOCK_MODE" == recover && ( "$count" == 1 || "$count" == 3 ) ) ]]; then
    echo 'GitHub API: EOF' >&2
    return 1
  fi
  if [[ "$2" == 'repos/BANG404/openagent/actions/workflows/plugin-releases.yml/runs?event=workflow_dispatch&per_page=100' ]]; then
    printf '321\\n'
  elif [[ "$2" == */actions/runs/321 ]]; then
    case "$MOCK_MODE" in
      failed) printf 'completed\\tfailure\\n' ;;
      status-exhausted) echo 'GitHub API: EOF' >&2; return 1 ;;
      *) if [[ "$count" == 4 ]]; then printf 'in_progress\\t\\n'; else printf 'completed\\tsuccess\\n'; fi ;;
    esac
  else
    echo "Unexpected endpoint: $2" >&2
    return 2
  fi
}
`;

function publish(mode) {
  const directory = mkdtempSync(join(tmpdir(), "sdk-plugin-publication-"));
  const counter = join(directory, "counter");
  writeFileSync(counter, "0\n");
  try {
    const result = spawnSync(
      "bash",
      ["--noprofile", "--norc", "-e", "-o", "pipefail", "-c", mocks + script],
      {
        encoding: "utf8",
        timeout: 30000,
        env: {
          ...process.env,
          MOCK_MODE: mode,
          COUNTER_FILE: counter.replaceAll("\\", "/"),
        },
      },
    );
    assert.ifError(result.error);
    return { ...result, requests: Number(readFileSync(counter, "utf8")) };
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}

test("plugin publication uses REST with an older CLI and recovers lookup and status errors", () => {
  const result = publish("recover");
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.requests, 5);
  assert.match(result.stderr, /Plugin workflow lookup failed; retrying/);
  assert.match(
    result.stderr,
    /Plugin workflow status request failed; retrying/,
  );
});

test("failed exact plugin publication prevents SDK core publication", () => {
  const result = publish("failed");
  assert.equal(result.status, 1, result.stderr);
  assert.equal(result.requests, 2);
  assert.match(result.stderr, /Plugin workflow 321 completed with failure/);
});

for (const [mode, requests] of [
  ["exhausted", 60],
  ["status-exhausted", 91],
]) {
  test(`plugin publication stops after bounded ${mode} API requests`, () => {
    const result = publish(mode);
    assert.equal(result.status, 1, result.stderr);
    assert.equal(result.requests, requests);
  });
}
