import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";

export function pngDimensions(buffer) {
  const signature = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  if (buffer.length < 24 || !buffer.subarray(0, 8).equals(signature)) {
    return null;
  }
  if (buffer.subarray(12, 16).toString("ascii") !== "IHDR") return null;
  const width = buffer.readUInt32BE(16);
  const height = buffer.readUInt32BE(20);
  if (width <= 0 || height <= 0) return null;
  return { width, height };
}

export async function registerArtifact(mcp, base, artifact) {
  const args = {
    project_id: base.projectId,
    ticket_id: base.ticketId,
    pr_id: base.prId,
    validation_id: base.validationId,
    kind: artifact.kind,
    path: artifact.path,
    ...(artifact.mime ? { mime: artifact.mime } : {}),
    metadata: artifact.metadata ?? {},
  };
  const result = await mcp.callTool("register_artifact", args);
  if (!result || typeof result !== "object" || typeof result.artifact_id !== "string") {
    throw new Error(
      `register_artifact sem artifact_id para ${artifact.kind} (${artifact.path})`,
    );
  }
  return result;
}

/**
 * Le os PNGs regulares gerados pelo cenario visual na pasta de screenshots e
 * registra cada um como artefato ligado a validacao. Nao segue symlinks.
 */
export async function registerScreenshots({
  mcp,
  base,
  screenshotDir,
  phaseName,
  logger,
}) {
  let entries;
  try {
    entries = await fs.promises.readdir(screenshotDir, { withFileTypes: true });
  } catch (error) {
    if (error?.code === "ENOENT") return [];
    throw error;
  }
  const names = entries
    .filter((entry) => entry.isFile() && !entry.isSymbolicLink())
    .map((entry) => entry.name)
    .filter((name) => /^[A-Za-z0-9._-]+\.png$/.test(name))
    .sort();
  const registered = [];
  for (const name of names) {
    const filePath = path.join(screenshotDir, name);
    const stat = await fs.promises.lstat(filePath);
    if (!stat.isFile() || stat.isSymbolicLink()) {
      logger?.warn?.("screenshot ignorado (nao regular)", { file: filePath });
      continue;
    }
    if (stat.size <= 0 || stat.size > 64 * 1024 * 1024) {
      logger?.warn?.("screenshot ignorado (tamanho invalido)", {
        file: filePath,
        bytes: stat.size,
      });
      continue;
    }
    const buffer = await fs.promises.readFile(filePath);
    const dims = pngDimensions(buffer);
    if (!dims) {
      logger?.warn?.("screenshot com assinatura PNG invalida", { file: filePath });
      continue;
    }
    const sha256 = crypto.createHash("sha256").update(buffer).digest("hex");
    const artifact = await registerArtifact(mcp, base, {
      kind: "screenshot",
      path: filePath,
      mime: "image/png",
      metadata: {
        phase: phaseName,
        filename: name,
        width: dims.width,
        height: dims.height,
        bytes: buffer.length,
        sha256,
      },
    });
    registered.push(artifact);
  }
  return registered;
}
