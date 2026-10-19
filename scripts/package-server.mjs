import { copyFile, mkdir, readFile, writeFile } from "node:fs/promises";
import { createHash } from "node:crypto";
import { basename, join } from "node:path";
import { execFileSync } from "node:child_process";
import { resolve } from "node:path";
import { readRuntimeVersion, validateRuntimeIdentity } from "./runtime-version.mjs";

const [source, targetName] = process.argv.slice(2);
if (!source || !targetName) throw new Error("Usage: package-server.mjs <source> <target-name>");
await mkdir("release-artifacts", { recursive: true });
const target = join("release-artifacts", targetName);
await copyFile(source, target);
const identity = validateRuntimeIdentity(JSON.parse(execFileSync(resolve(source), ["--version-json"],
  { encoding: "utf8", timeout: 15_000, windowsHide: true })), await readRuntimeVersion());
await writeFile(`${target}.version.json`, `${JSON.stringify(identity, null, 2)}\n`);
const digest = createHash("sha256").update(await readFile(target)).digest("hex");
await writeFile(`${target}.sha256`, `${digest}  ${basename(target)}\n`);
