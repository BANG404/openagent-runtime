import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const SDK_TAG = /^sdk-v(\d+)\.(\d+)\.(\d+)(?:-[0-9A-Za-z.-]+)?$/;

export function parseSdkVersion(tag) {
  const match = tag.match(SDK_TAG);
  if (!match) throw new Error(`Unsupported SDK release tag: ${tag}`);
  return match.slice(1, 4).map(Number);
}

export function selectSdkBump(messages) {
  let bump = "none";
  for (const message of messages) {
    const subject = message.split(/\r?\n/, 1)[0];
    if (/^[a-z]+(?:\([^)]*\))?!:/.test(subject) || /(^|\n)BREAKING CHANGE:/m.test(message)) {
      return "major";
    }
    if (/^feat(?:\([^)]*\))?:/.test(subject)) bump = "minor";
    else if (bump === "none" && /^(?:fix|perf)(?:\([^)]*\))?:/.test(subject)) bump = "patch";
  }
  return bump;
}

export function bumpSdkVersion(tag, bump) {
  const [major, minor, patch] = parseSdkVersion(tag);
  if (bump === "major") return `${major + 1}.0.0`;
  if (bump === "minor") return `${major}.${minor + 1}.0`;
  if (bump === "patch") return `${major}.${minor}.${patch + 1}`;
  return `${major}.${minor}.${patch}`;
}

function git(args) {
  return execFileSync("git", args, { encoding: "utf8" }).trim();
}

export function createSdkReleasePlan(sha) {
  if (!/^[0-9a-f]{40}$/.test(sha)) throw new Error("SDK SHA must be a full lowercase commit SHA");
  git(["rev-parse", "--verify", `${sha}^{commit}`]);
  const manifest = git(["show", `${sha}:Cargo.toml`]);
  const version = manifest.match(/\[workspace\.package\]\s*\r?\nversion = "(\d+\.\d+\.\d+)"/)?.[1];
  if (!version) throw new Error("Runtime workspace must declare its release version");
  const exactTag = git(["tag", "--points-at", sha, "--list", "sdk-v*", "--sort=-version:refname"])
    .split(/\r?\n/)
    .find(Boolean);
  if (exactTag) {
    if (exactTag !== `sdk-v${version}`) throw new Error("Runtime source version disagrees with its release tag");
    return { releaseRequired: false, tag: exactTag, version: exactTag.slice(5), releaseSha: sha };
  }

  const baseTag = git(["tag", "--merged", sha, "--list", "sdk-v*", "--sort=-version:refname"])
    .split(/\r?\n/)
    .find(Boolean);
  if (!baseTag) throw new Error(`No SDK release tag is an ancestor of ${sha}`);
  const releaseSha = git(["rev-list", "-n", "1", baseTag]);
  const rawMessages = git(["log", "--format=%B%x00", `${baseTag}..${sha}`]);
  const messages = rawMessages.split("\0").map((message) => message.trim()).filter(Boolean);
  const bump = selectSdkBump(messages);
  if (bump === "none") {
    return { releaseRequired: false, tag: baseTag, version: baseTag.slice(5), releaseSha };
  }
  const minimum = bumpSdkVersion(baseTag, bump);
  const declared = parseSdkVersion(`sdk-v${version}`);
  const required = parseSdkVersion(`sdk-v${minimum}`);
  const precedence = declared.reduce((result, part, index) => result || Math.sign(part - required[index]), 0);
  if (precedence < 0) throw new Error(`Runtime workspace version ${version} must be at least ${minimum} for ${bump} changes`);
  return { releaseRequired: true, tag: `sdk-v${version}`, version, releaseSha: sha, baseTag, bump };
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  const index = process.argv.indexOf("--sha");
  const sha = index >= 0 ? process.argv[index + 1] : undefined;
  if (!sha) throw new Error("Usage: release-version.mjs --sha <full SDK SHA>");
  console.log(JSON.stringify(createSdkReleasePlan(sha)));
}
