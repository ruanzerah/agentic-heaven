import { CodemodeSandbox } from "@earendil-works/pi-codemode";

const LIMIT_MS = 60_000;

export class BoundedSandbox extends CodemodeSandbox {
  start(code, options) {
    // Pi Durable restores startedAt from the journal on replay. start() in
    // pi-codemode 1.10.0 doesn't apply the constructor's timeout.
    const elapsed = Math.max(0, Date.now() - options.startedAt);
    const remaining = LIMIT_MS - elapsed;
    if (!(remaining > 0)) throw new Error("Code Mode deadline exceeded");
    const timeoutMs = Math.min(remaining, options.timeoutMs ?? LIMIT_MS);
    if (!(timeoutMs > 0)) throw new Error("Invalid Code Mode deadline");
    return super.start(code, { ...options, timeoutMs });
  }
}
