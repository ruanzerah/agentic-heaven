import { mkdtempSync, realpathSync, rmSync } from "node:fs";

// Local test harness only. Never register a runtime with the host daemon.
export function sandboxCommand(backend = process.env.PI_LAB_SANDBOX ?? "bwrap") {
  if (!["bwrap", "systrap"].includes(backend)) throw new Error(`unsupported sandbox: ${backend}`);
  const systrap = backend === "systrap";
  if (systrap && !process.env.RUNSC_BIN) throw new Error("Set RUNSC_BIN to a verified private runsc");
  const file = systrap ? realpathSync(process.env.RUNSC_BIN) : "bwrap";
  const state = systrap ? mkdtempSync("/tmp/pi-rpc-") : null;
  const args = systrap ? [
    `--root=${state}`, "--rootless", "--network=none",
    "--platform=systrap", "--ignore-cgroups", "bwrap",
  ] : [];
  args.push(
    "--unshare-all", "--die-with-parent", "--cap-drop", "ALL",
    "--ro-bind", "/usr", "/usr", "--ro-bind", "/usr/lib", "/lib",
    "--ro-bind", "/usr/lib", "/lib64", "--ro-bind", "/usr/bin", "/bin",
    "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--chdir", "/tmp",
    "--clearenv", "--setenv", "PATH", "/usr/bin", "--setenv", "HOME", "/tmp",
  );
  if (process.env.LAB_DB_ROOT) {
    args.push("--ro-bind", realpathSync(process.env.LAB_DB_ROOT), "/opt/db");
  }
  return { file, args, state, cleanup() {
    if (state) rmSync(state, { recursive: true, force: true });
  } };
}
