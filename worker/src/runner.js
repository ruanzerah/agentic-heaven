import fs from "node:fs";
import path from "node:path";
import {
  McpRpcError,
  McpToolError,
  WorkerError,
  errorCode,
  isAuthError,
} from "./errors.js";
import {
  buildBranchName,
  checkoutIsUsable,
  currentBranch,
  prepareCheckout,
  worktreePath,
} from "./git.js";
import { LeaseKeeper } from "./lease.js";
import { DurableWorkerSession } from "./durable.js";
import { createWorkerToolsExtension } from "./tools.js";
import { buildSystemPrompt } from "./prompt.js";
import {
  buildCompletedNote,
  buildFailedNote,
  ensurePullRequest,
  releaseLease,
} from "./pr.js";

function nowIso() {
  return new Date().toISOString();
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

export function createJobFromClaim(claim, config) {
  if (!claim || typeof claim !== "object") {
    throw new WorkerError("claim_ticket retornou resposta vazia", { fatal: true });
  }
  const ticket = claim.ticket;
  const lease = claim.lease;
  const run = claim.run;
  const decision = claim.model_decision;
  if (!ticket || typeof ticket !== "object" || typeof ticket.ticket_id !== "string") {
    throw new WorkerError("claim_ticket sem ticket valido", { fatal: true });
  }
  if (!lease || typeof lease !== "object" || !run || typeof run !== "object") {
    throw new WorkerError("claim_ticket sem lease/run validos", { fatal: true });
  }
  const modelAlias = decision?.model_alias;
  if (typeof modelAlias !== "string" || modelAlias.trim() === "") {
    throw new WorkerError("claim_ticket sem model_decision.model_alias", { fatal: true });
  }
  const effort = typeof decision.effort === "string" ? decision.effort : "low";
  const attempt = Number(run.attempt ?? lease.attempt ?? ticket.attempts ?? 1);
  if (!Number.isInteger(attempt) || attempt < 1) {
    throw new WorkerError(`attempt invalido no claim: ${attempt}`, { fatal: true });
  }
  const durableTaskId = String(
    run.durable_task_id ?? lease.durable_task_id ?? `${config.projectId}/${ticket.ticket_id}/attempt-${attempt}`,
  );
  const branch = buildBranchName(ticket.ticket_id, attempt);
  const requestId = `worker:${durableTaskId}:initial`;
  const createdAt = nowIso();
  return {
    project_id: config.projectId,
    worker_id: config.workerId,
    agent_id: config.agentId,
    ticket_id: ticket.ticket_id,
    ticket,
    branch,
    attempt,
    durable_task_id: durableTaskId,
    run_id: typeof run.run_id === "string" ? run.run_id : null,
    lease,
    lease_expires_at: lease.expires_at ?? null,
    model_alias: modelAlias,
    effort,
    request_id: requestId,
    conversation_id: null,
    active_kind: "input",
    active_request_id: requestId,
    continues: 0,
    pr_id: null,
    created_at: createdAt,
    updated_at: createdAt,
  };
}

function isGitRepository(dir) {
  if (!dir || !fs.existsSync(dir)) return false;
  try {
    if (!fs.statSync(dir).isDirectory()) return false;
  } catch {
    return false;
  }
  const dotGit = path.join(dir, ".git");
  if (fs.existsSync(dotGit)) {
    try {
      if (fs.statSync(dotGit).isDirectory()) return true;
    } catch {
      return false;
    }
  }
  return (
    fs.existsSync(path.join(dir, "HEAD")) &&
    fs.existsSync(path.join(dir, "objects")) &&
    fs.existsSync(path.join(dir, "refs"))
  );
}

function isRetryableTransport(error) {
  if (isAuthError(error)) return false;
  if (error instanceof McpToolError) return false;
  if (error instanceof McpRpcError) return true;
  return error?.name === "McpTransportError";
}

export class WorkerRunner {
  constructor({ config, mcp, state, logger }) {
    this.config = config;
    this.mcp = mcp;
    this.state = state;
    this.logger = logger;
    this.home = path.join(config.dataDir, "home");
    this.shuttingDown = false;
    this.activeSession = undefined;
    this.project = undefined;
  }

  signalShutdown() {
    this.shuttingDown = true;
    if (this.activeSession) {
      this.activeSession.abort().catch(() => {});
    }
  }

  prepareHome() {
    fs.mkdirSync(this.home, { recursive: true, mode: 0o700 });
    process.env.HOME = this.home;
  }

  async fetchProject() {
    const projects = await this.mcp.callTool("list_projects", {});
    if (!Array.isArray(projects)) {
      throw new WorkerError("list_projects retornou formato inesperado", { fatal: true });
    }
    const project = projects.find((item) => item?.project_id === this.config.projectId);
    if (!project) {
      throw new WorkerError(
        `projeto ${this.config.projectId} nao visivel para o token do worker`,
        { fatal: true },
      );
    }
    this.project = project;
    return project;
  }

  resolveSourceRepo(project) {
    const candidates = [];
    if (this.config.sourceRepo) candidates.push(this.config.sourceRepo);
    candidates.push(path.join(this.config.workspaceRoot, "repos", this.config.projectId));
    const repoPath = project?.repo_path;
    if (typeof repoPath === "string" && repoPath.trim() !== "") {
      candidates.push(repoPath);
      const orchestratorPrefix = "/data/workspace/";
      if (repoPath.startsWith(orchestratorPrefix)) {
        candidates.push(
          path.join(this.config.workspaceRoot, repoPath.slice(orchestratorPrefix.length)),
        );
      }
    }
    for (const candidate of candidates) {
      if (isGitRepository(candidate)) return candidate;
    }
    throw new WorkerError(
      `repositorio fonte do projeto ${this.config.projectId} nao esta visivel ao worker ` +
        `(candidatos: ${candidates.join(", ") || "nenhum"})`,
      { fatal: true },
    );
  }

  async claimNext() {
    const args = {
      project_id: this.config.projectId,
      lease_seconds: this.config.leaseSeconds,
    };
    if (this.config.ticketId) args.ticket_id = this.config.ticketId;
    return this.mcp.callTool("claim_ticket", args);
  }

  async getTicket(ticketId) {
    const tickets = await this.mcp.callTool("get_tickets", {
      project_id: this.config.projectId,
      filter: { id: ticketId },
    });
    if (!Array.isArray(tickets)) return undefined;
    return tickets.find((ticket) => ticket?.ticket_id === ticketId);
  }

  async finalizeStaleCompleted(job, ticket) {
    // O ticket saiu de in_progress (PR aberta e revisao/merge encaminhados),
    // mas o worker caiu antes de liberar o lease/limpar o estado local.
    // Tenta encerrar o run como completed de forma idempotente para nao
    // deixar lease/run pendurados; qualquer recusa de ferramenta e ignorada
    // porque o ticket ja nao pertence a este job.
    try {
      await releaseLease({
        mcp: this.mcp,
        job,
        finalStatus: "completed",
        note: buildCompletedNote(
          job,
          { pr: job.pr_id ? { pr_id: job.pr_id } : undefined },
          "",
        ),
      });
    } catch (error) {
      if (isAuthError(error)) throw error;
      if (!(error instanceof McpToolError)) throw error;
      this.logger?.debug("release_lease de estado obsoleto recusado", {
        ticket_id: job.ticket_id,
        ticket_status: ticket?.status,
        code: errorCode(error),
      });
    }
    return { status: "closed", reason: `ticket_${ticket?.status ?? "unknown"}`, ticket };
  }

  async ensureLease(job) {
    try {
      const lease = await this.mcp.callTool("renew_lease", {
        project_id: job.project_id,
        ticket_id: job.ticket_id,
        lease_seconds: this.config.leaseSeconds,
      });
      return { status: "ok", lease };
    } catch (error) {
      if (isAuthError(error)) throw error;
      const code = errorCode(error);
      if (code === "forbidden") {
        return { status: "lost", reason: code, error };
      }
      if (!["lease_expired", "not_found"].includes(code)) {
        if (error instanceof McpToolError) {
          return { status: "lost", reason: code ?? "renew_failed", error };
        }
        throw error;
      }
    }

    // Sem lease valido: distingue job que morreu no meio do trabalho
    // (re-claim explicito preservando task/branch/conversa) de job que ja
    // tinha chegado ao estado final antes do crash (limpa estado local).
    const ticket = await this.getTicket(job.ticket_id);
    if (!ticket) {
      return { status: "closed", reason: "not_found" };
    }
    if (["in_review", "changes_requested", "done", "blocked"].includes(ticket.status)) {
      return await this.finalizeStaleCompleted(job, ticket);
    }
    if (ticket.status !== "ready" && ticket.status !== "in_progress") {
      return { status: "closed", reason: `ticket_${ticket.status}`, ticket };
    }

    this.logger?.warn("lease ausente/expirado na retomada; tentando re-claim explicito", {
      ticket_id: job.ticket_id,
      durable_task_id: job.durable_task_id,
      ticket_status: ticket.status,
    });
    try {
      const claim = await this.mcp.callTool("claim_ticket", {
        project_id: job.project_id,
        ticket_id: job.ticket_id,
        lease_seconds: this.config.leaseSeconds,
        durable_task_id: job.durable_task_id,
      });
      return { status: "reclaimed", claim };
    } catch (error) {
      if (isAuthError(error)) throw error;
      const code = errorCode(error);
      if (code === "invalid_state" || code === "not_found") {
        return { status: "closed", reason: code, error };
      }
      if (error instanceof McpToolError) {
        return { status: "lost", reason: code ?? "reclaim_failed", error };
      }
      throw error;
    }
  }

  async prepareCheckoutForJob(job, { fresh }) {
    if (!this.project) await this.fetchProject();
    const sourceRepo = this.resolveSourceRepo(this.project);
    const dest = worktreePath(
      this.config.workspaceRoot,
      this.config.projectId,
      this.config.agentId,
    );
    if (!fresh) {
      const usable = await checkoutIsUsable(dest, this.home);
      if (usable) {
        const branch = await currentBranch({ cwd: dest, home: this.home });
        if (branch === job.branch) {
          return { checkoutDir: dest, sourceRepo, reused: true };
        }
        this.logger?.warn("checkout retomado esta em branch diferente; recriando", {
          ticket_id: job.ticket_id,
          expected_branch: job.branch,
          current_branch: branch,
        });
      }
    }
    const checkoutDir = await prepareCheckout({
      workspaceRoot: this.config.workspaceRoot,
      home: this.home,
      projectId: this.config.projectId,
      agentId: this.config.agentId,
      sourceRepo,
      branch: job.branch,
      baseBranch: this.config.baseBranch,
    });
    return { checkoutDir, sourceRepo, reused: false };
  }

  async finalizeFailure(job, note, reason) {
    try {
      await releaseLease({
        mcp: this.mcp,
        job,
        finalStatus: "failed",
        note,
      });
    } catch (error) {
      if (isAuthError(error)) throw error;
      if (error instanceof McpToolError) {
        this.logger?.error("release_lease failed recusado; limpando estado local", {
          ticket_id: job.ticket_id,
          code: errorCode(error),
          error: error.message,
        });
        this.state.clearJob();
        return { kind: "failed", reason };
      }
      throw error;
    }
    this.state.clearJob();
    this.logger?.warn("ticket liberado como failed", {
      ticket_id: job.ticket_id,
      reason,
      note,
    });
    return { kind: "failed", reason };
  }

  async processJob(initialJob, { fresh }) {
    let job = initialJob;

    if (!fresh) {
      const leaseResult = await this.ensureLease(job);
      if (leaseResult.status === "lost" || leaseResult.status === "closed") {
        this.logger?.warn("worker perdeu posse do ticket; descartando job local", {
          ticket_id: job.ticket_id,
          status: leaseResult.status,
          reason: leaseResult.reason,
        });
        this.state.clearJob();
        return { kind: "abandoned", reason: leaseResult.reason };
      }
      if (leaseResult.status === "reclaimed") {
        const claim = leaseResult.claim;
        const patch = {
          lease: claim.lease ?? job.lease,
          lease_expires_at: claim.lease?.expires_at ?? job.lease_expires_at ?? null,
          run_id: claim.run?.run_id ?? job.run_id,
          updated_at: nowIso(),
        };
        if (claim.ticket && typeof claim.ticket === "object") {
          patch.ticket = claim.ticket;
        }
        job = this.state.updateJob(patch);
        this.logger?.info("lease re-adquirido para a mesma task duravel", {
          ticket_id: job.ticket_id,
          durable_task_id: job.durable_task_id,
          run_id: job.run_id,
        });
      } else {
        this.logger?.debug("lease retomado ainda valido", { ticket_id: job.ticket_id });
        job = this.state.updateJob({
          lease: leaseResult.lease ?? job.lease,
          lease_expires_at: leaseResult.lease?.expires_at ?? job.lease_expires_at ?? null,
          updated_at: nowIso(),
        });
      }
    }

    const { checkoutDir, reused } = await this.prepareCheckoutForJob(job, { fresh });
    this.logger?.info("checkout pronto", {
      ticket_id: job.ticket_id,
      branch: job.branch,
      checkout_dir: checkoutDir,
      reused,
    });

    const systemPrompt = buildSystemPrompt(job);
    let abortRequested = false;
    let leaseLost;

    const extension = createWorkerToolsExtension({
      mcp: this.mcp,
      job,
      checkoutDir,
      home: this.home,
      systemPrompt,
      onPrOpened: (pr) => {
        if (!this.state.getJob()) return;
        if (pr?.pr_id) this.state.updateJob({ pr_id: pr.pr_id });
      },
      logger: this.logger,
    });

    const session = new DurableWorkerSession({
      config: this.config,
      job,
      checkoutDir,
      toolsExtension: extension,
      logger: this.logger,
      getJob: () => this.state.getJob(),
      updateJob: (patch) => {
        if (!this.state.getJob()) return undefined;
        if (!patch || Object.keys(patch).length === 0) return this.state.getJob();
        return this.state.updateJob(patch);
      },
      shouldAbort: () => abortRequested || this.shuttingDown,
    });

    let leaseKeeper;
    try {
      this.activeSession = session;
      await session.open();
      const currentJob = this.state.getJob();
      leaseKeeper = new LeaseKeeper({
        mcp: this.mcp,
        job: currentJob,
        leaseSeconds: this.config.leaseSeconds,
        intervalMs: this.config.renewIntervalMs,
        logger: this.logger,
        onRenewed: (lease) => {
          if (!this.state.getJob()) return;
          this.state.updateJob({
            lease,
            lease_expires_at: lease?.expires_at ?? null,
          });
        },
        onLost: (reason, detail) => {
          if (leaseLost) return;
          leaseLost = { reason, detail };
          abortRequested = true;
          this.logger?.warn("lease perdido durante o trabalho; abortando execucao", {
            ticket_id: this.state.getJob()?.ticket_id,
            reason,
            detail,
          });
          session.abort();
        },
      });
      leaseKeeper.start();

      const result = await session.run();
      leaseKeeper.stop();

      if (this.shuttingDown) {
        await session.abort();
        this.logger?.info("shutdown solicitado; estado duravel preservado", {
          ticket_id: this.state.getJob()?.ticket_id,
        });
        return { kind: "shutdown" };
      }

      if (leaseLost || result.status === "aborted_by_runner") {
        if (leaseLost) {
          return { kind: "lease_lost", reason: leaseLost.reason, detail: leaseLost.detail };
        }
        return { kind: "lease_lost", reason: "lease_lost" };
      }

      job = this.state.getJob();

      if (result.status === "done") {
        let prResult;
        try {
          prResult = await ensurePullRequest({
            mcp: this.mcp,
            job,
            checkoutDir,
            home: this.home,
            finalAnswer: result.answer,
            logger: this.logger,
          });
        } catch (error) {
          if (isAuthError(error)) throw error;
          if (isRetryableTransport(error)) throw error;
          this.logger?.error("falha definitiva ao abrir PR", {
            ticket_id: job.ticket_id,
            code: errorCode(error),
            error: error?.message ?? String(error),
          });
          return await this.finalizeFailure(
            job,
            `ticket=${job.ticket_id}\nbranch=${job.branch}\nresultado=pr_failed\ndetalhe=${
              error?.message ?? String(error)
            }`,
            "pr_failed",
          );
        }
        if (prResult?.pr?.pr_id) {
          job = this.state.getJob();
          if (job) job = this.state.updateJob({ pr_id: prResult.pr.pr_id });
        }
        const finalJob = this.state.getJob() ?? job;
        const note = buildCompletedNote(finalJob, prResult, result.answer);
        try {
          await releaseLease({
            mcp: this.mcp,
            job: finalJob,
            finalStatus: "completed",
            note,
          });
        } catch (error) {
          if (isAuthError(error)) throw error;
          if (error instanceof McpToolError) {
            this.logger?.error("release_lease completed recusado; limpando estado local", {
              ticket_id: finalJob.ticket_id,
              code: errorCode(error),
              error: error.message,
            });
            this.state.clearJob();
            return { kind: "failed", reason: "release_failed" };
          }
          throw error;
        }
        this.state.clearJob();
        this.logger?.info("ticket concluido e PR encaminhada", {
          ticket_id: finalJob.ticket_id,
          pr_id: prResult?.pr?.pr_id,
          pr_status: prResult?.status,
          branch: finalJob.branch,
        });
        return { kind: "completed" };
      }

      if (result.status === "failed") {
        const reason = result.settled?.reason ?? "unanswered";
        const note = buildFailedNote(job, result.settled);
        return await this.finalizeFailure(job, note, reason);
      }

      if (result.status === "aborted_by_runner") {
        return { kind: "lease_lost", reason: "aborted" };
      }

      throw new WorkerError(`resultado inesperado da sessao duravel: ${result.status}`);
    } catch (error) {
      if (leaseLost && !(error instanceof McpToolError)) {
        return { kind: "lease_lost", reason: leaseLost.reason, detail: leaseLost.detail };
      }
      throw error;
    } finally {
      leaseKeeper?.stop();
      if (this.activeSession === session) this.activeSession = undefined;
      await session.close();
    }
  }

  async run() {
    this.prepareHome();
    await this.mcp.initialize();

    const existing = this.state.load();
    if (existing) {
      this.logger?.info("retomando job duravel persistido", {
        ticket_id: existing.ticket_id,
        durable_task_id: existing.durable_task_id,
        branch: existing.branch,
      });
    }

    let onceHandled = false;
    let backoffMs = 1000;
    while (!this.shuttingDown) {
      const job = this.state.getJob();
      if (job) {
        const fresh = false;
        try {
          const outcome = await this.processJob(job, { fresh });
          if (outcome.kind === "shutdown") return 0;
          if (outcome.kind === "completed" || outcome.kind === "failed" || outcome.kind === "abandoned") {
            backoffMs = 1000;
            if (this.config.once) return 0;
            continue;
          }
          if (outcome.kind === "lease_lost") {
            this.logger?.warn("recuperando job apos perda de lease", {
              ticket_id: job.ticket_id,
              reason: outcome.reason,
            });
            await sleep(Math.min(backoffMs, 5000));
            backoffMs = Math.min(backoffMs * 2, 30_000);
            if (this.config.once) return 1;
            continue;
          }
          continue;
        } catch (error) {
          if (isAuthError(error)) {
            this.logger?.error("token do worker rejeitado pelo orquestrador", {
              error: error.message,
            });
            return 1;
          }
          if (error instanceof WorkerError && error.fatal) {
            this.logger?.error("erro fatal ao processar job", {
              ticket_id: job.ticket_id,
              error: error.message,
            });
            return 1;
          }
          if (isRetryableTransport(error)) {
            this.logger?.warn("falha transitoria no processamento; preservando estado", {
              ticket_id: job.ticket_id,
              error: error?.message ?? String(error),
            });
            if (this.config.once) return 1;
            await sleep(backoffMs);
            backoffMs = Math.min(backoffMs * 2, 30_000);
            continue;
          }
          this.logger?.error("erro ao processar job", {
            ticket_id: job.ticket_id,
            error: error?.stack ?? error?.message ?? String(error),
          });
          if (this.config.once) return 1;
          await sleep(backoffMs);
          backoffMs = Math.min(backoffMs * 2, 30_000);
          continue;
        }
      }

      if (onceHandled) {
        if (this.config.once) return 0;
      }

      try {
        const claim = await this.claimNext();
        const newJob = createJobFromClaim(claim, this.config);
        this.state.setJob(newJob);
        this.logger?.info("ticket reivindicado", {
          ticket_id: newJob.ticket_id,
          branch: newJob.branch,
          durable_task_id: newJob.durable_task_id,
          model_alias: newJob.model_alias,
          effort: newJob.effort,
          attempt: newJob.attempt,
        });
        onceHandled = true;
        backoffMs = 1000;
        const outcome = await this.processJob(newJob, { fresh: true });
        if (outcome.kind === "shutdown") return 0;
        if (outcome.kind === "lease_lost") {
          if (this.config.once) return 1;
          continue;
        }
        if (this.config.once) return 0;
      } catch (error) {
        if (isAuthError(error)) {
          this.logger?.error("token do worker rejeitado pelo orquestrador", {
            error: error.message,
          });
          return 1;
        }
        if (error instanceof WorkerError && error.fatal) {
          this.logger?.error("erro fatal ao reivindicar ticket", { error: error.message });
          return 1;
        }
        const code = errorCode(error);
        if (code === "no_ready_ticket") {
          if (this.config.once) {
            this.logger?.info("nenhum ticket pronto para claim; saindo em modo once");
            return 0;
          }
          this.logger?.debug("nenhum ticket pronto; aguardando proxima consulta", {
            poll_ms: this.config.idlePollMs,
          });
          await sleep(this.config.idlePollMs);
          continue;
        }
        if (error instanceof McpToolError) {
          this.logger?.warn("claim_ticket recusado", {
            code,
            error: error.message,
          });
          if (this.config.once) return 1;
          await sleep(this.config.idlePollMs);
          continue;
        }
        if (isRetryableTransport(error)) {
          this.logger?.warn("falha transitoria no claim; tentando novamente", {
            error: error?.message ?? String(error),
          });
          if (this.config.once) return 1;
          await sleep(backoffMs);
          backoffMs = Math.min(backoffMs * 2, 30_000);
          continue;
        }
        this.logger?.error("erro inesperado no claim", {
          error: error?.stack ?? error?.message ?? String(error),
        });
        if (this.config.once) return 1;
        await sleep(backoffMs);
        backoffMs = Math.min(backoffMs * 2, 30_000);
      }
    }
    return 0;
  }
}
