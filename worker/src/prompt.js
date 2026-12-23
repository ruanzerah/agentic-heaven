const DEFAULT_WORKER_PROMPT = "You are an implementation worker for a software project.";

function profileWorkerPrompt(profile) {
  const value = profile?.prompts?.worker;
  return typeof value === "string" && value.trim() !== "" ? value.trim() : "";
}

function commandText(command) {
  if (typeof command === "string") return command.trim();
  if (Array.isArray(command) && command.length > 0) {
    return command.map((part) => String(part)).join(" ");
  }
  return "";
}

function profileCommandLines(profile) {
  const commands = profile?.commands;
  if (!commands || typeof commands !== "object") return [];
  const lines = [];
  for (const key of ["build", "test", "lint", "smoke", "ci"]) {
    const text = commandText(commands[key]);
    if (text) lines.push(`- ${key}: ${text}`);
  }
  return lines.length > 0
    ? ["Approved project commands (from the operator-approved profile):", ...lines]
    : [];
}

function stackLines(stack) {
  if (!stack || typeof stack !== "object" || stack.mode === "generic") return [];
  const services = Array.isArray(stack.services)
    ? stack.services
        .filter((item) => item && typeof item.name === "string" && typeof item.role === "string")
        .map((item) => `${item.name} (${item.role})`)
    : [];
  const endpoints = Array.isArray(stack.endpoints)
    ? stack.endpoints.filter(
        (item) =>
          item &&
          typeof item.service === "string" &&
          typeof item.host_env === "string" &&
          typeof item.port_env === "string" &&
          Number.isInteger(item.port),
      )
    : [];
  if (services.length === 0) return [];
  const lines = [`Project worker stack (${stack.mode}): ${services.join(", ")}.`];
  for (const endpoint of endpoints) {
    lines.push(
      `- Service ${endpoint.service}: ${endpoint.host_env} provides its host name and ${endpoint.port_env} provides port ${endpoint.port}.`,
    );
  }
  lines.push(
    "The project repository supplies this stack; the platform owns the validator, agents and control plane. Never invent or embed stack credentials or secrets.",
  );
  return lines;
}

export function buildSystemPrompt(job, profile, stack) {
  return [
    profileWorkerPrompt(profile) || DEFAULT_WORKER_PROMPT,
    ...profileCommandLines(profile),
    ...stackLines(stack),
    "Work exclusively inside the git checkout given in cwd.",
    "Implement the ticket with small, verifiable changes aligned with the repository.",
    "Read AGENTS.md and relevant files before editing; run tests proportional to the change.",
    "Never look for or expose credentials, provider keys, GitHub App tokens or infrastructure secrets.",
    "Do not push or call GitHub directly: the runner/orchestrator handles commit, PR, lease and CI.",
    "Use the read/write/edit/bash tools for the work.",
    "Use codemode to combine reads, filter data and return only relevant results. Serialize changes and verify state before repeating an interrupted action.",
    "When done, reply with an objective summary of what changed and the tests run.",
    "The open_pr tool commits all changes and opens the ticket's internal PR; if you do not call it, the runner opens the PR automatically when your answer ends.",
    "The post_chat tool posts a short message to the project channel, if needed.",
    `Current ticket: ${job.ticket_id}. Work branch: ${job.branch}.`,
  ].join("\n");
}

export function buildInitialPrompt(job) {
  const ticket = job.ticket ?? {};
  return [
    `Implement ticket ${job.ticket_id} in the current checkout (branch ${job.branch}).`,
    "",
    "Ticket data:",
    JSON.stringify(ticket, null, 2),
    "",
    "Expected flow:",
    "1. Inspect the repository and relevant tests.",
    "2. Implement the solution and validate locally.",
    "3. If you want to open the PR explicitly, call open_pr with title/description; otherwise, just reply at the end.",
    "4. Reply with a concise summary of changes and validations.",
  ].join("\n");
}

function entryText(entry) {
  const messages = Array.isArray(entry?.model) ? entry.model : [];
  const texts = [];
  for (const message of messages) {
    if (!message || message.role !== "assistant") continue;
    const content = message.content;
    if (typeof content === "string") {
      if (content.trim()) texts.push(content.trim());
      continue;
    }
    if (!Array.isArray(content)) continue;
    for (const block of content) {
      if (block && block.type === "text" && typeof block.text === "string") {
        const text = block.text.trim();
        if (text) texts.push(text);
      }
    }
  }
  return texts.join("\n").trim();
}

export function extractAnswerText(page, answerEntryId) {
  const items = Array.isArray(page?.items) ? page.items : [];
  if (answerEntryId !== undefined && answerEntryId !== null) {
    const exact = items.find((entry) => entry.id === answerEntryId);
    if (exact) {
      const text = entryText(exact);
      if (text) return text;
    }
  }
  for (const entry of items) {
    if (entry?.kind !== "pi.assistant") continue;
    const text = entryText(entry);
    if (text) return text;
  }
  return "";
}

export function truncateText(value, maxLength, suffix = "…") {
  const text = String(value ?? "");
  if (text.length <= maxLength) return text;
  if (maxLength <= suffix.length) return text.slice(0, maxLength);
  return `${text.slice(0, maxLength - suffix.length)}${suffix}`;
}
