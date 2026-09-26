import { createHash } from "node:crypto";
import { chmod, mkdir, readFile, rename, rm, writeFile } from "node:fs/promises";
import { basename, join } from "node:path";
import { OPENAGENT_HARNESS_PROTOCOL_VERSION } from "./types.js";

export type OpenAgentBinaryTarget =
  | "linux-x64"
  | "macos-arm64"
  | "macos-x64"
  | "windows-x64";

export interface OpenAgentBinaryArtifact {
  file: string;
  sha256: string;
  size: number;
}

export interface OpenAgentBinaryManifest {
  schema_version: 1;
  version: string;
  sdk_sha?: string;
  protocol: { min: number; max: number };
  artifacts: Record<OpenAgentBinaryTarget, OpenAgentBinaryArtifact>;
}

export interface InstallOpenAgentBinaryOptions {
  manifestUrl: string;
  installDirectory: string;
  target?: OpenAgentBinaryTarget;
  fetch?: typeof fetch;
  headers?: HeadersInit;
}

export interface InstalledOpenAgentBinary {
  path: string;
  target: OpenAgentBinaryTarget;
  version: string;
  manifest: OpenAgentBinaryManifest;
}

export function currentOpenAgentBinaryTarget(
  platform = process.platform,
  architecture = process.arch,
): OpenAgentBinaryTarget {
  if (platform === "win32" && architecture === "x64") return "windows-x64";
  if (platform === "linux" && architecture === "x64") return "linux-x64";
  if (platform === "darwin" && architecture === "arm64") return "macos-arm64";
  if (platform === "darwin" && architecture === "x64") return "macos-x64";
  throw new Error(`OpenAgent server has no published binary for ${platform}/${architecture}`);
}

function validateManifest(value: unknown): OpenAgentBinaryManifest {
  const manifest = value as Partial<OpenAgentBinaryManifest>;
  if (manifest.schema_version !== 1 || !manifest.version || !manifest.protocol || !manifest.artifacts) {
    throw new Error("Invalid OpenAgent server manifest");
  }
  if (
    OPENAGENT_HARNESS_PROTOCOL_VERSION < manifest.protocol.min
    || OPENAGENT_HARNESS_PROTOCOL_VERSION > manifest.protocol.max
  ) {
    throw new Error(
      `OpenAgent protocol ${OPENAGENT_HARNESS_PROTOCOL_VERSION} is incompatible with server ${manifest.protocol.min}-${manifest.protocol.max}`,
    );
  }
  return manifest as OpenAgentBinaryManifest;
}

async function verified(path: string, artifact: OpenAgentBinaryArtifact): Promise<boolean> {
  try {
    const bytes = await readFile(path);
    return bytes.byteLength === artifact.size
      && createHash("sha256").update(bytes).digest("hex") === artifact.sha256;
  } catch {
    return false;
  }
}

export async function installOpenAgentBinary(
  options: InstallOpenAgentBinaryOptions,
): Promise<InstalledOpenAgentBinary> {
  const fetchRequest = options.fetch ?? globalThis.fetch.bind(globalThis);
  const manifestResponse = await fetchRequest(options.manifestUrl, { headers: options.headers });
  if (!manifestResponse.ok) {
    throw new Error(`Failed to download OpenAgent server manifest: ${manifestResponse.status}`);
  }
  const manifest = validateManifest(await manifestResponse.json());
  const target = options.target ?? currentOpenAgentBinaryTarget();
  const artifact = manifest.artifacts[target];
  const artifactFile = artifact?.file;
  if (!artifactFile || basename(artifactFile) !== artifactFile) {
    throw new Error(`OpenAgent server manifest has no safe artifact for ${target}`);
  }

  const versionDirectory = join(options.installDirectory, manifest.version, target);
  const destination = join(versionDirectory, artifact.file);
  if (await verified(destination, artifact)) {
    return { path: destination, target, version: manifest.version, manifest };
  }

  const artifactUrl = new URL(artifact.file, options.manifestUrl).toString();
  const response = await fetchRequest(artifactUrl, { headers: options.headers });
  if (!response.ok) throw new Error(`Failed to download OpenAgent server binary: ${response.status}`);
  const bytes = new Uint8Array(await response.arrayBuffer());
  if (bytes.byteLength !== artifact.size) throw new Error("OpenAgent server binary size mismatch");
  if (createHash("sha256").update(bytes).digest("hex") !== artifact.sha256) {
    throw new Error("OpenAgent server binary checksum mismatch");
  }

  const staging = `${versionDirectory}.staging-${process.pid}-${Date.now()}`;
  await rm(staging, { recursive: true, force: true });
  await mkdir(staging, { recursive: true });
  const stagedBinary = join(staging, artifact.file);
  try {
    await writeFile(stagedBinary, bytes);
    if (process.platform !== "win32") await chmod(stagedBinary, 0o755);
    await mkdir(join(options.installDirectory, manifest.version), { recursive: true });
    try {
      await rename(staging, versionDirectory);
    } catch (error) {
      if (await verified(destination, artifact)) {
        await rm(staging, { recursive: true, force: true });
      } else {
        throw error;
      }
    }
  } catch (error) {
    await rm(staging, { recursive: true, force: true });
    throw error;
  }
  return { path: destination, target, version: manifest.version, manifest };
}
