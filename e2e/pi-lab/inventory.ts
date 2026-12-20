import { existsSync, readFileSync } from "node:fs";

export default function inventory(pi) {
  pi.on("session_start", (_event, ctx) => {
    const status = readFileSync("/proc/self/status", "utf8");
    ctx.ui.notify(JSON.stringify({
      mode: ctx.mode,
      canaryVisible: "LAB_PRIVATE" in process.env,
      capabilities: parseInt(status.match(/^CapEff:\s+(\w+)/m)?.[1] ?? "", 16),
      kvmVisible: existsSync("/dev/kvm"),
      dockerVisible: existsSync("/var/run/docker.sock"),
      interfaces: readFileSync("/proc/net/dev", "utf8").trim().split("\n")
        .slice(2).map(line => line.split(":")[0].trim()),
      active: pi.getActiveTools().sort(),
      rssKiB: Number(status.match(/^VmRSS:\s+(\d+)/m)?.[1]),
    }), "info");
  });
}
