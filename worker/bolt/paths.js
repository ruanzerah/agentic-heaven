import fs from "node:fs";
import path from "node:path";

function isInside(root, candidate) {
  const rel = path.relative(root, candidate);
  return (
    rel === "" ||
    (rel !== ".." && !rel.startsWith(`..${path.sep}`) && !path.isAbsolute(rel))
  );
}

// Resolve o caminho real do alvo mais proximo que existe. Symlinks (inclusive
// pendentes) fora do checkout sao recusados, assim como `~`, NUL e escapes.
export function resolveConfinedPath(root, requested) {
  if (
    typeof requested !== "string" ||
    requested.length === 0 ||
    requested.includes("\0") ||
    requested.startsWith("~")
  ) {
    return null;
  }
  let realRoot;
  try {
    realRoot = fs.realpathSync(root);
  } catch {
    return null;
  }
  const resolved = path.resolve(realRoot, requested);
  let probe = resolved;
  const missing = [];
  for (;;) {
    try {
      fs.lstatSync(probe);
      break;
    } catch (error) {
      if (error?.code !== "ENOENT") return null;
      const parent = path.dirname(probe);
      if (parent === probe) return null;
      missing.unshift(path.basename(probe));
      probe = parent;
    }
  }
  let real;
  try {
    real = fs.realpathSync(probe);
  } catch {
    return null;
  }
  const target = missing.length ? path.join(real, ...missing) : real;
  return isInside(realRoot, target) ? target : null;
}
