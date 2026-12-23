import assert from "node:assert/strict";
import test from "node:test";
import { contextPayload, matchesContext } from "../src/job-context.js";

const job = {
  project_id: "alpha", worker_id: "worker", agent_id: "agent", ticket_id: "T-1",
  durable_task_id: "shared-id", attempt: 1, run_id: "run-1", conversation_id: null,
};
const saved = contextPayload({ ...job, conversation_id: "conversation-1" });

test("a reclaimed attempt can recover its conversation before the supervisor recorded it", () => {
  assert.equal(matchesContext({ ...job, run_id: "run-2" }, saved), true);
  assert.equal(matchesContext({ ...job, conversation_id: "conversation-2" }, saved), false);
  assert.equal(matchesContext(job, { durable_task_id: job.durable_task_id }), false);
});

test("recovery requires every scope field even with identical Durable IDs", () => {
  for (const key of ["project_id", "worker_id", "agent_id", "ticket_id", "attempt", "durable_task_id"]) {
    assert.equal(matchesContext(job, { ...saved, [key]: key === "attempt" ? 2 : "other" }), false, key);
    assert.equal(matchesContext({ ...job, [key]: undefined }, { ...saved, [key]: undefined }), false, key);
  }
});
