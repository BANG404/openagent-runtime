import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { resolve } from "node:path";

/** Read the exact public contract pinned by the Rust workspace, never a copy.
 * @param {{ manifest?: string | URL, fetcher?: typeof fetch }} [options]
 */
export async function readPublicProtocol({
  manifest = new URL("../Cargo.toml", import.meta.url),
  fetcher = fetch,
} = {}) {
  const cargo = await readFile(manifest, "utf8");
  const dependency =
    /^openagent-protocol = \{ git = "https:\/\/github\.com\/([\w.-]+\/[\w.-]+)\.git", rev = "([a-f0-9]{40})" \}/m.exec(
      cargo,
    );
  if (!dependency) throw new Error("Runtime must pin an immutable public protocol dependency");
  const [, repository, revision] = dependency;
  const response = await fetcher(
    `https://raw.githubusercontent.com/${repository}/${revision}/crates/openagent-protocol/src/lib.rs`,
    { signal: AbortSignal.timeout(20_000), redirect: "error" },
  );
  if (!response.ok) throw new Error("Could not read the pinned public Runtime protocol");
  const source = await response.text();
  const constant = (/** @type {string} */ name) => {
    const value = Number(
      new RegExp(`^pub const ${name}: u32 = (\\d+);\\r?$`, "m").exec(source)?.[1],
    );
    if (!Number.isInteger(value) || value < 1 || value > 0xffff_ffff)
      throw new Error(`Invalid public protocol constant: ${name}`);
    return value;
  };
  return {
    sdk_protocol: constant("SDK_PROTOCOL_VERSION"),
    plugin_protocol: constant("PLUGIN_PROTOCOL_VERSION"),
  };
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const protocol = await readPublicProtocol();
  const flag = process.argv[2];
  if (flag === "--sdk") console.log(protocol.sdk_protocol);
  else if (flag === "--plugin") console.log(protocol.plugin_protocol);
  else if (!flag) console.log(JSON.stringify(protocol));
  else throw new Error(`Unknown protocol argument: ${flag}`);
}
