import fs from "node:fs";
import path from "node:path";

// Runs as the agent UID. Removes only per-wait databases that use the
// supervisor's exact ci-<uuid>.sqlite naming scheme plus known sidecars.
const dir = process.argv[2];
const name = /^ci-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.sqlite(?:-(?:wal|shm|journal))?$/i;
process.umask(0o077);
let entries;
try {
  entries = fs.readdirSync(dir);
} catch (error) {
  if (error?.code === "ENOENT") process.exit(0);
  throw error;
}
for (const entry of entries) {
  if (!name.test(entry)) continue;
  const file = path.join(dir, entry);
  const stat = fs.lstatSync(file);
  if (stat.isDirectory()) throw new Error(`unexpected CI database directory: ${file}`);
  fs.unlinkSync(file);
}
