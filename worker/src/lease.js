import { errorCode, McpToolError } from "./errors.js";

const LEASE_LOSS_CODES = new Set(["lease_expired", "not_found", "forbidden"]);

export function parseLeaseExpiry(lease) {
  const raw = lease?.expires_at;
  if (typeof raw !== "string" || raw === "") return undefined;
  const ms = Date.parse(raw.endsWith("Z") || /[+-]\d\d:\d\d$/.test(raw) ? raw : `${raw}Z`);
  return Number.isFinite(ms) ? ms : undefined;
}

export class LeaseKeeper {
  constructor({
    mcp,
    job,
    leaseSeconds,
    intervalMs,
    onRenewed,
    onLost,
    logger,
  }) {
    this.mcp = mcp;
    this.job = job;
    this.leaseSeconds = leaseSeconds;
    this.intervalMs = intervalMs;
    this.onRenewed = onRenewed;
    this.onLost = onLost;
    this.logger = logger;
    this.timer = undefined;
    this.stopped = false;
    this.inFlight = false;
    this.lost = false;
    this.expiresAtMs = parseLeaseExpiry(job.lease);
  }

  start() {
    if (this.stopped) return;
    this.#schedule(this.intervalMs);
  }

  stop() {
    this.stopped = true;
    if (this.timer !== undefined) {
      clearTimeout(this.timer);
      this.timer = undefined;
    }
  }

  #schedule(delayMs) {
    if (this.stopped || this.lost) return;
    if (this.timer !== undefined) clearTimeout(this.timer);
    this.timer = setTimeout(() => {
      this.timer = undefined;
      this.#tick().catch((error) => {
        this.logger?.error("erro inesperado no lease keeper", {
          ticket_id: this.job.ticket_id,
          error: error?.message ?? String(error),
        });
      });
    }, Math.max(10, delayMs));
    this.timer.unref?.();
  }

  #leaseDeadlinePassed() {
    if (!this.expiresAtMs) return false;
    const safetyMs = Math.min(15_000, Math.max(1_000, this.leaseSeconds * 1000 * 0.1));
    return Date.now() + safetyMs >= this.expiresAtMs;
  }

  #markLost(reason, detail) {
    if (this.lost) return;
    this.lost = true;
    this.stop();
    this.onLost?.(reason, detail);
  }

  async #tick() {
    if (this.stopped || this.lost || this.inFlight) return;
    if (this.#leaseDeadlinePassed()) {
      this.#markLost("lease_timeout", "lease local expirou antes da renovacao");
      return;
    }
    this.inFlight = true;
    try {
      const lease = await this.mcp.callTool("renew_lease", {
        project_id: this.job.project_id,
        ticket_id: this.job.ticket_id,
        lease_seconds: this.leaseSeconds,
      });
      if (this.stopped || this.lost) return;
      const expiresAtMs = parseLeaseExpiry(lease);
      if (expiresAtMs !== undefined) this.expiresAtMs = expiresAtMs;
      this.onRenewed?.(lease);
      this.logger?.debug("lease renovado", {
        ticket_id: this.job.ticket_id,
        expires_at: lease?.expires_at,
      });
    } catch (error) {
      if (this.stopped || this.lost) return;
      const code = errorCode(error);
      if (LEASE_LOSS_CODES.has(code)) {
        this.#markLost(code, error?.message ?? String(error));
        return;
      }
      if (error instanceof McpToolError) {
        // Erros de ferramenta fora dos codigos de lease sao tratados como
        // perda de posse para nao continuar trabalhando sem garantia.
        this.#markLost(code ?? "lease_error", error?.message ?? String(error));
        return;
      }
      this.logger?.warn("falha ao renovar lease; tentando novamente", {
        ticket_id: this.job.ticket_id,
        error: error?.message ?? String(error),
      });
      if (this.#leaseDeadlinePassed()) {
        this.#markLost("lease_timeout", "lease local expirou durante falhas de rede");
      }
    } finally {
      this.inFlight = false;
      if (!this.stopped && !this.lost) {
        this.#schedule(this.intervalMs);
      }
    }
  }
}
