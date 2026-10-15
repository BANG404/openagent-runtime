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
    "      - name: Require successful full SDK status and artifacts",
  ),
);
const script = step
  .match(/        run: \|\n((?:          .*\n|\n)+)/)[1]
  .replace(/^          /gm, "");

// Execute the shipped polling step with GitHub Actions' fail-fast Bash flags.
// Mock only the network and delay, including subshell-safe request accounting.
const mocks = `
sleep() { :; }
gh() {
  local count=0
  read -r count < "$COUNTER_FILE" || true
  count=$((count + 1))
  printf '%s\\n' "$count" > "$COUNTER_FILE"
  if [[ "$MOCK_MODE" == "exhausted" ||
        ( "$MOCK_MODE" == "recover" && ( "$count" == 1 || "$count" == 3 ) ) ]]; then
    echo 'GitHub API: EOF' >&2
    return 1
  fi
  if [[ "$2" == */status ]]; then
    if [[ "$MOCK_MODE" == "qualification-failed" ]]; then
      printf 'failure\\tPublic SDK full validation failed\\thttps://github.com/BANG404/openagent/actions/runs/321\\n'
    else
      printf 'success\\tPublic SDK full validation passed\\thttps://github.com/BANG404/openagent/actions/runs/321\\n'
    fi
  elif [[ "$2" == */actions/runs/321 ]]; then
    case "$MOCK_MODE" in
      artifact-failed) printf 'completed\\tfailure\\n' ;;
      artifact-exhausted) echo 'GitHub API: EOF' >&2; return 1 ;;
      *) printf 'completed\\tsuccess\\n' ;;
    esac
  else
    echo "Unexpected endpoint: $2" >&2
    return 2
  fi
}
`;

function qualify(mode) {
  const directory = mkdtempSync(join(tmpdir(), "sdk-release-qualification-"));
  const output = join(directory, "output");
  const counter = join(directory, "counter");
  writeFileSync(output, "");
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
          SDK_SHA: "immutable-sdk-sha",
          SDK_REPOSITORY: "BANG404/openagent-runtime",
          PRIVATE_GH_TOKEN: "fixture-private-token",
          PUBLIC_GH_TOKEN: "fixture-public-token",
          GITHUB_OUTPUT: output.replaceAll("\\", "/"),
          COUNTER_FILE: counter.replaceAll("\\", "/"),
        },
      },
    );
    assert.ifError(result.error);
    return {
      ...result,
      output: readFileSync(output, "utf8"),
      requests: Number(readFileSync(counter, "utf8")),
    };
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}

test("SDK release recovers API errors in both exact-SHA qualification and artifact polling", () => {
  const result = qualify("recover");
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.requests, 4);
  assert.equal(result.output, "run_id=321\n");
  assert.match(
    result.stderr,
    /SDK qualification status request failed; retrying/,
  );
  assert.match(
    result.stderr,
    /Public SDK artifact run request failed; retrying/,
  );
});

for (const mode of [
  "qualification-failed",
  "artifact-failed",
  "exhausted",
  "artifact-exhausted",
]) {
  test(`SDK release rejects ${mode} without exposing usable artifacts`, () => {
    const result = qualify(mode);
    assert.equal(result.status, 1, result.stderr);
    assert.equal(result.output, "");
    assert.equal(
      result.requests,
      mode === "exhausted"
        ? 180
        : mode === "artifact-exhausted"
          ? 181
          : mode === "artifact-failed"
            ? 2
            : 1,
    );
  });
}
