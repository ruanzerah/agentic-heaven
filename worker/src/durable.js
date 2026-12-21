import path from "node:path";
import { BACKGROUND_CONTEXT } from "@earendil-works/chord/context";
import { Harness, createRegistry } from "@earendil-works/pi-durable";
import { openNodeSqliteStorage } from "@earendil-works/pi-durable/storage/sqlite/node";
import { CodingTools } from "@earendil-works/pi-durable/tools";
import { createCodemodeExtension } from "@earendil-works/pi-durable/codemode";
import { BoundedSandbox } from "./codemode.js";
import { NodeExecutionEnv } from "@earendil-works/pi-durable/env/node";
import { createProxyModels } from "./models.js";
import { buildInitialPrompt, extractAnswerText } from "./prompt.js";
import { normalizeThinkingLevel } from "./config.js";

const MAX_CONTINUES = 3;
const CONTEXT = BACKGROUND_CONTEXT;

function shellEnv() {
  const env = {
    PATH: process.env.PATH || "/usr/local/bin:/usr/bin:/bin",
    HOME: process.env.HOME || "/data/home",
    LANG: process.env.LANG || "C.UTF-8",
    LC_ALL: process.env.LC_ALL || "C.UTF-8",
    TERM: process.env.TERM || "dumb",
    GIT_TERMINAL_PROMPT: "0",
    GIT_CONFIG_NOSYSTEM: "1",
  };
  return env;
}

export function durableDbPath(dataDir) {
  return path.join(dataDir, "durable.sqlite");
}

export class DurableWorkerSession {
  constructor({
    config,
    job,
    checkoutDir,
    toolsExtension,
    logger,
    getJob,
    updateJob,
    shouldAbort,
  }) {
    this.config = config;
    this.job = job;
    this.checkoutDir = checkoutDir;
    this.toolsExtension = toolsExtension;
    this.logger = logger;
    this.getJob = getJob;
    this.updateJob = updateJob;
    this.shouldAbort = shouldAbort;
    this.storage = undefined;
    this.harness = undefined;
    this.conversation = undefined;
  }

  async open() {
    this.storage = await openNodeSqliteStorage(durableDbPath(this.config.dataDir));
    const models = createProxyModels({
      proxyUrl: this.config.modelProxyUrl,
      alias: this.job.model_alias,
      contextWindow: this.config.modelContextWindow,
      maxTokens: this.config.modelMaxTokens,
    });
    const registry = createRegistry();
    registry.install(CodingTools);
    registry.install(this.toolsExtension);
    this.sandbox = new BoundedSandbox({ memoryLimitBytes: 64 * 1024 * 1024 });
    registry.install(createCodemodeExtension({ sandbox: this.sandbox, models: false }));
    this.harness = await Harness.open(
      this.storage,
      {
        models,
        registry,
        env: ({ cwd }) =>
          new NodeExecutionEnv({ cwd: cwd ?? this.checkoutDir, shellEnv: shellEnv() }),
        settings: {
          progress: { partialIntervalMs: 100, outputIntervalMs: 100, persistWithinMs: 500 },
        },
      },
      CONTEXT,
    );
    this.harness.resume();
    await this.#openConversation();
  }

  async #openConversation() {
    const job = this.getJob();
    if (job.conversation_id !== null && job.conversation_id !== undefined) {
      const existing = await this.harness.conversation(job.conversation_id, CONTEXT);
      if (existing) {
        this.conversation = existing;
        this.logger?.info("durable conversation reopened", {
          ticket_id: job.ticket_id,
          conversation_id: job.conversation_id,
        });
        // Old state may have been persisted before the initial submission
        // existed; ensure the fields used to resume the active submission.
        if (!job.active_kind || !job.active_request_id) {
          this.updateJob({
            active_kind: "input",
            active_request_id: job.request_id,
          });
        }
        return;
      }
      this.logger?.warn("persisted durable conversation no longer exists; creating a new one", {
        ticket_id: job.ticket_id,
        conversation_id: job.conversation_id,
      });
    }

    const conversation = await this.harness.createConversation(
      {
        ownership: { kind: "ownerless" },
        agent: {
          model: { provider: "model-proxy", modelId: job.model_alias },
          thinkingLevel: normalizeThinkingLevel(job.effort),
          cwd: this.checkoutDir,
          maxTurns: this.config.maxTurns,
        },
      },
      CONTEXT,
    );
    this.conversation = conversation;
    this.updateJob({
      conversation_id: conversation.id,
      active_kind: "input",
      active_request_id: job.request_id,
      continues: 0,
      last_submission_id: null,
    });
    this.logger?.info("durable conversation created", {
      ticket_id: job.ticket_id,
      conversation_id: conversation.id,
    });
  }

  async #submitActive(snapshot) {
    if (snapshot.active_kind === "continue") {
      return this.conversation.submit(
        { type: "continue", requestId: snapshot.active_request_id },
        CONTEXT,
      );
    }
    return this.conversation.submit(
      {
        type: "input",
        content: buildInitialPrompt(snapshot),
        requestId: snapshot.active_request_id,
      },
      CONTEXT,
    );
  }

  async #readAnswer(settled) {
    const page = await this.conversation.entries(
      { order: "descending" },
      40,
      undefined,
      CONTEXT,
    );
    return extractAnswerText(page, settled?.answer);
  }

  /**
   * Runs (or resumes) the durable conversation's active submission until it
   * settles. Returns `{ status, settled, answer, continues }`.
   */
  async run() {
    let job = this.getJob();
    if (!job.active_kind || !job.active_request_id) {
      job = this.updateJob({
        active_kind: "input",
        active_request_id: job.request_id,
      });
    }
    let submission = await this.#submitActive(job);
    this.updateJob({ last_submission_id: submission.id });

    while (true) {
      if (this.shouldAbort?.()) {
        await this.abort();
        return { status: "aborted_by_runner" };
      }
      const settled = await submission.wait(CONTEXT);
      if (this.shouldAbort?.()) {
        return { status: "aborted_by_runner" };
      }
      if (settled.status === "done") {
        const answer = await this.#readAnswer(settled);
        return { status: "done", settled, answer, continues: job.continues ?? 0 };
      }
      if (settled.reason === "aborted" && (job.continues ?? 0) < MAX_CONTINUES) {
        const continues = (job.continues ?? 0) + 1;
        const requestId = `${job.request_id}:continue:${continues}`;
        this.logger?.info("resuming conversation after abort/interruption", {
          ticket_id: job.ticket_id,
          continues,
        });
        job = this.updateJob({
          continues,
          active_kind: "continue",
          active_request_id: requestId,
        });
        submission = await this.#submitActive(job);
        this.updateJob({ last_submission_id: submission.id });
        continue;
      }
      return { status: "failed", settled, continues: job.continues ?? 0 };
    }
  }

  async abort() {
    try {
      await this.conversation?.abort(CONTEXT, { background: true });
    } catch (error) {
      this.logger?.warn("failed to abort durable conversation", {
        error: error?.message ?? String(error),
      });
    }
  }

  async close() {
    try {
      await this.harness?.close(CONTEXT);
    } catch (error) {
      this.logger?.warn("failed to close durable harness", {
        error: error?.message ?? String(error),
      });
    } finally {
      await this.sandbox?.close();
    }
  }
}
