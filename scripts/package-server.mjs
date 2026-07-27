import { copyFile, mkdir, readFile, writeFile } from "node:fs/promises";
import { createHash } from "node:crypto";
import { basename, join } from "node:path";

const [source, targetName] = process.argv.slice(2);
if (!source || !targetName) throw new Error("Usage: package-server.mjs <source> <target-name>");
await mkdir("release-artifacts", { recursive: true });
const target = join("release-artifacts", targetName);
await copyFile(source, target);
const digest = createHash("sha256").update(await readFile(target)).digest("hex");
await writeFile(`${target}.sha256`, `${digest}  ${basename(target)}\n`);
