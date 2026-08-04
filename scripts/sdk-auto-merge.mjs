import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { resolve } from "node:path";

const REQUIRED_CONTEXT = "Public SDK CI";
const TRUSTED_TARGET_PREFIX =
  "https://github.com/BANG404/openagent/actions/runs/";

/**
 * @param {{ user?: { login?: string }, base?: { ref?: string }, head?: { sha?: string }, draft?: boolean, state?: string }} pullRequest
 * @param {{ owner: string, defaultBranch: string, validatedSha: string }} expected
 */
export function isEligibleOwnerPullRequest(pullRequest, expected) {
  return (
    pullRequest.user?.login === expected.owner &&
    pullRequest.base?.ref === expected.defaultBranch &&
    pullRequest.head?.sha === expected.validatedSha &&
    pullRequest.draft === false &&
    pullRequest.state === "open"
  );
}

/**
 * @param {{ context?: string, state?: string, target_url?: string }} status
 */
export function isTrustedSuccessfulStatus(status) {
  return (
    status.context === REQUIRED_CONTEXT &&
    status.state === "success" &&
    status.target_url?.startsWith(TRUSTED_TARGET_PREFIX) === true
  );
}

/** @param {string[]} args */
function ghApi(args) {
  return execFileSync("gh", ["api", ...args], {
    encoding: "utf8",
    env: process.env,
    stdio: ["ignore", "pipe", "inherit"],
  });
}

function requiredEnvironment(name) {
  const value = process.env[name]?.trim();
  if (!value) throw new Error(`${name} is required`);
  return value;
}

function main() {
  const repository = requiredEnvironment("SDK_REPOSITORY");
  const owner = requiredEnvironment("SDK_REPOSITORY_OWNER");
  const defaultBranch = requiredEnvironment("SDK_DEFAULT_BRANCH");
  const validatedSha = requiredEnvironment("SDK_VALIDATED_SHA");
  const eventStatus = {
    context: requiredEnvironment("SDK_STATUS_CONTEXT"),
    state: requiredEnvironment("SDK_STATUS_STATE"),
    target_url: requiredEnvironment("SDK_STATUS_TARGET_URL"),
  };

  if (!isTrustedSuccessfulStatus(eventStatus)) {
    console.log(
      "The status event is not the trusted successful SDK result; skipping merge.",
    );
    return;
  }

  const associatedPullRequests = JSON.parse(
    ghApi([
      "-H",
      "Accept: application/vnd.github+json",
      `repos/${repository}/commits/${validatedSha}/pulls`,
    ]),
  );
  const openMatches = associatedPullRequests.filter(
    (pullRequest) =>
      pullRequest.state === "open" && pullRequest.head?.sha === validatedSha,
  );
  if (openMatches.length !== 1) {
    console.log(
      "The validated SDK head does not identify exactly one open pull request; skipping merge.",
    );
    return;
  }

  const pullRequestNumber = openMatches[0].number;
  const pullRequest = JSON.parse(
    ghApi([`repos/${repository}/pulls/${pullRequestNumber}`]),
  );
  if (
    !isEligibleOwnerPullRequest(pullRequest, {
      owner,
      defaultBranch,
      validatedSha,
    })
  ) {
    console.log(
      "The validated head is not an eligible owner-authored SDK pull request; skipping merge.",
    );
    return;
  }

  const combinedStatus = JSON.parse(
    ghApi([`repos/${repository}/commits/${validatedSha}/status`]),
  );
  if (!combinedStatus.statuses?.some(isTrustedSuccessfulStatus)) {
    throw new Error(
      "The validated head no longer has the trusted successful SDK status",
    );
  }

  ghApi([
    "--method",
    "PUT",
    `repos/${repository}/pulls/${pullRequestNumber}/merge`,
    "-f",
    "merge_method=squash",
    "-f",
    `sha=${validatedSha}`,
  ]);
  console.log(`Squash-merged SDK PR #${pullRequestNumber} at ${validatedSha}.`);
}

const entry = process.argv[1] ? resolve(process.argv[1]) : "";
if (entry && fileURLToPath(import.meta.url) === entry) main();
