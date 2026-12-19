import { commitAll, exportBranchBundle } from "./git.js";
import { McpToolError, errorCode } from "./errors.js";
import { truncateText } from "./prompt.js";

const MAX_TITLE = 300;
const MAX_DESCRIPTION = 20_000;
const MAX_NOTE = 4000;

export function buildPrPayload(ticket, finalAnswer = "") {
  const title = truncateText(
    String(ticket?.title ?? "").trim() || "Implementacao de ticket",
    MAX_TITLE,
    "",
  );
  const parts = [];
  const description = String(ticket?.description ?? "").trim();
  if (description) parts.push(description);
  const answer = String(finalAnswer ?? "").trim();
  if (answer) {
    const header = "Resultado do worker:";
    const budget = MAX_DESCRIPTION - parts.join("\n\n").length - header.length - 4;
    if (budget > 16) {
      parts.push(`${header}\n${truncateText(answer, budget)}`);
    }
  }
  const ticketId = String(ticket?.ticket_id ?? "").trim();
  const fallback = ticketId ? `Ticket ${ticketId}` : "Sem descricao";
  const body = truncateText(
    parts.join("\n\n").trim() || fallback || "Sem descricao",
    MAX_DESCRIPTION,
  );
  return { title, description: body };
}

export async function findOpenPr(mcp, projectId, branch) {
  const prs = await mcp.callTool("list_prs", {
    project_id: projectId,
    status: "open",
  });
  if (!Array.isArray(prs)) return undefined;
  return prs.find((pr) => pr && pr.branch === branch && pr.status === "open");
}

async function callOpenPr(mcp, args) {
  try {
    return await mcp.callTool("open_pr", args);
  } catch (error) {
    if (error instanceof McpToolError && error.code === "conflict") {
      const existing = await findOpenPr(mcp, args.project_id, args.branch);
      if (existing) return existing;
    }
    throw error;
  }
}

function buildOpenPrArgs({ job, finalAnswer = "", title, description }) {
  const payload = buildPrPayload(job.ticket, finalAnswer);
  return {
    payload,
    args: {
      project_id: job.project_id,
      ticket_id: job.ticket_id,
      branch: job.branch,
      title: truncateText(String(title ?? "").trim() || payload.title, MAX_TITLE, ""),
      description: truncateText(
        String(description ?? "").trim() || payload.description,
        MAX_DESCRIPTION,
      ),
    },
  };
}

export async function commitForPullRequest({
  checkoutDir,
  home,
  workspaceRoot,
  sharedRoot = workspaceRoot,
  projectId,
  job,
  finalAnswer = "",
  logger,
}) {
  const { payload } = buildOpenPrArgs({ job, finalAnswer });
  const commitMessage = `Implement ${job.ticket_id}: ${payload.title}`;
  const head = await commitAll({ cwd: checkoutDir, home, message: commitMessage });
  const bundlePath = await exportBranchBundle({
    sharedRoot,
    projectId: projectId ?? job.project_id,
    branch: job.branch,
    cwd: checkoutDir,
    home,
  });
  logger?.info("commit e bundle criados no checkout do worker", {
    ticket_id: job.ticket_id,
    head_sha: head,
    bundle_path: bundlePath,
  });
  return head;
}

export async function ensurePullRequestOpened({
  mcp,
  job,
  finalAnswer = "",
  title,
  description,
  logger,
}) {
  const existing = await findOpenPr(mcp, job.project_id, job.branch);
  if (existing) {
    logger?.info("PR aberta ja existia para a branch", {
      ticket_id: job.ticket_id,
      pr_id: existing.pr_id,
    });
    return { status: "existing", pr: existing };
  }
  const { args } = buildOpenPrArgs({ job, finalAnswer, title, description });
  const pr = await callOpenPr(mcp, args);
  logger?.info("PR aberta", { ticket_id: job.ticket_id, pr_id: pr?.pr_id });
  return { status: "opened", pr };
}

export async function ensurePullRequest({
  mcp,
  job,
  checkoutDir,
  home,
  workspaceRoot,
  sharedRoot = workspaceRoot,
  projectId,
  finalAnswer = "",
  title,
  description,
  logger,
}) {
  const existing = await findOpenPr(mcp, job.project_id, job.branch);
  if (existing) {
    logger?.info("PR aberta ja existia para a branch", {
      ticket_id: job.ticket_id,
      pr_id: existing.pr_id,
    });
    return { status: "existing", pr: existing };
  }

  await commitForPullRequest({
    checkoutDir,
    home,
    sharedRoot,
    projectId,
    job,
    finalAnswer,
    logger,
  });
  const { args } = buildOpenPrArgs({ job, finalAnswer, title, description });
  const pr = await callOpenPr(mcp, args);
  logger?.info("PR aberta", { ticket_id: job.ticket_id, pr_id: pr?.pr_id });
  return { status: "opened", pr };
}

export function buildCompletedNote(job, prResult, finalAnswer) {
  const pr = prResult?.pr;
  const lines = [
    `ticket=${job.ticket_id}`,
    `branch=${job.branch}`,
    pr?.pr_id ? `pr=${pr.pr_id}` : undefined,
    pr?.github_pr_url ? `github_pr=${pr.github_pr_url}` : undefined,
    finalAnswer ? `resumo=${truncateText(finalAnswer, 1200)}` : undefined,
  ].filter(Boolean);
  return truncateText(lines.join("\n"), MAX_NOTE);
}

export function buildFailedNote(job, settled) {
  const reason = settled?.reason ?? "unanswered";
  let detail = "";
  if (settled?.detail !== undefined) {
    detail =
      typeof settled.detail === "string"
        ? settled.detail
        : JSON.stringify(settled.detail);
  }
  const text = [
    `ticket=${job.ticket_id}`,
    `branch=${job.branch}`,
    `resultado=${reason}`,
    detail ? `detalhe=${detail}` : undefined,
  ]
    .filter(Boolean)
    .join("\n");
  return truncateText(text, MAX_NOTE);
}

export async function releaseLease({ mcp, job, finalStatus, note }) {
  try {
    const result = await mcp.callTool("release_lease", {
      project_id: job.project_id,
      ticket_id: job.ticket_id,
      final_status: finalStatus,
      note: truncateText(note, MAX_NOTE),
    });
    return { released: true, result };
  } catch (error) {
    if (errorCode(error) !== "not_found") throw error;
    // Sem lease: confirma pelo estado do ticket que a liberacao ja aconteceu
    // (crash pos-release, lease expirado/limpo ou retomada idempotente).
    const tickets = await mcp.callTool("get_tickets", {
      project_id: job.project_id,
      filter: { id: job.ticket_id },
    });
    const ticket = Array.isArray(tickets)
      ? tickets.find((item) => item?.ticket_id === job.ticket_id)
      : undefined;
    const status = ticket?.status;
    const already =
      finalStatus === "completed"
        ? ["in_review", "changes_requested", "done", "blocked"].includes(status)
        : status === "ready";
    if (already) {
      return { released: true, already: true, ticket_status: status };
    }
    throw error;
  }
}
