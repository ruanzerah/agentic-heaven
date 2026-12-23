export const DURABLE_FIELDS = [
  "conversation_id", "active_kind", "active_request_id", "continues", "last_submission_id",
];

// A reclaimed lease may have a different run_id for the same Durable attempt.
const scope = ["project_id", "worker_id", "agent_id", "ticket_id", "durable_task_id"];

export function contextPayload(job) {
  const payload = { attempt: job.attempt };
  for (const field of [...scope, ...DURABLE_FIELDS]) {
    if (job[field] !== undefined) payload[field] = job[field];
  }
  return payload;
}

export function matchesContext(job, saved) {
  return Number.isSafeInteger(job.attempt) && job.attempt > 0 && saved?.attempt === job.attempt &&
    scope.every(key => typeof job[key] === "string" && job[key].length > 0 && saved[key] === job[key]) &&
    (job.conversation_id == null || saved.conversation_id === job.conversation_id);
}
