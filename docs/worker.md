# Worker execution and recovery

The worker supervisor (`native/src/bin/worker.rs`) holds the MCP token, binds
`open_pr`/`post_chat` arguments to the claimed ticket/branch/identity and
launches the Node child (`worker/src/agent-child.js`) with a closed
environment as uid/gid `10001`. Q (Pi Durable) is the default and the
fallback; `WORKER_EXECUTOR=bolt` uses Pi-Bolt only on attempt 1 with the
limits in [Pi-Bolt worker](bolt-worker.md). Q must not be retired until the
[worker harness parity contract](specs/worker-harness-parity.md) gates pass.

- **Claim and state:** a claim key is persisted in `state.json` (`0600`)
  before `claim_ticket`, so a lost response replays the same key without
  duplicating a ticket. The job stores ticket, branch, attempt, lease, run,
  model decision and deterministic delivery `request_id`
  (`worker:<durable_task_id>:initial`).
- **Startup validation:** persisted state is validated before doing work.
  Out-of-scope project/worker/agent/claim, missing claim key, invalid state or
  unknown fields fail closed; persisted `chat_receipts` are validated (known
  fields, matching project/sender, unique request IDs, bounded count); for root
  containers the data directory layout and ownership are checked.
- **Recovery:** a still-valid lease is renewed immediately before resuming;
  a pending `claim_ticket` is replayed with the same key. A committed
  `release_lease` receipt is replayed before renewal (after a lost response)
  and checked for matching project, ticket, run, attempt, final status and
  terminal ticket state, rather than repeating the attempt. Q persists a
  `reclaim_intent` (claim key, expected previous attempt and original
  arguments) before the reclaim request; an exact replay runs before reading
  preconditions or mutating state, the server checks the previous attempt
  fence (`checkpoint_mismatch`, 409 on divergence), and a successful replay
  renews immediately before resuming. For an expired/absent lease, Q claims
  with `ticket_id`, `lease_seconds` and `durable_task_id` when the ticket is
  still claimable; if it already reached a terminal state, local state is shut
  down idempotently without another claim, and a transferred lease stops with
  reconciliation required. Q uses Pi Durable checkpoint/resume so an
  interrupted tool effect is not repeated; `SIGKILL`, lease expiry, replay
  and post-release recovery are covered in `worker/test/`.
- **Heartbeat:** renewal starts after child checkout and is bounded by the
  lease interval (`WORKER_RENEW_INTERVAL_MS`, capped at lease/3; a slow
  checkout still gets a renewal before the initial lease expires). The
  renewal acceptance check is derived from the same effective heartbeat,
  startup wait and second-precision server timestamps, and still rejects
  genuinely insufficient renewals. Lease loss aborts the attempt;
  authentication errors are fatal. `SIGTERM` preserves state and exits.
- **Chat posting:** the child marks `post_chat` `replay: "safe"` and derives a
  deterministic sanitized `request_id` from the durable call ID
  (`q-chat:<sha256(api.callId)>`). The supervisor validates the child-supplied
  `request_id` (pattern and length), injects `expected_run_id` from the active
  job run, renews the lease immediately before posting, verifies the
  orchestrator response (project, sender, message, `message_id`, `created_at`)
  and persists up to 32 receipts in job state (`chat_receipts`). Replaying the
  same `request_id` returns the persisted receipt without a second chat;
  orchestrator `mutation_requests` dedupe covers a lost response or receipt.
  The orchestrator rejects worker chat without a non-empty `expected_run_id`
  (`lease_expired`, 409) or with a sender other than the authenticated agent
  (`forbidden`, 403). Lease loss or an inactive run fails closed without
  posting under a stale run.
- **Delivery/idempotent finalization:** for Q delivery renews the lease before
  publishing and lists project metadata to detect a GitHub-linked project, then
  looks for an open PR on the claimed branch/ticket, verifies
  author/head/ticket where applicable and reuses it. Otherwise it calls
  `open_pr` with `expected_attempt`, `expected_run_id` and, for local
  projects only, `expected_local_head`, retrying on `conflict`/`invalid_state`.
  GitHub-linked projects omit `expected_local_head` and rely on the
  attempt/run fence because their head is managed remotely. For Q it records
  the opened head (`q_opened_head`) and validates the complete PR receipt
  (project, head, branch, ticket, author and open PR ID); it re-lists once
  after a conflict or `invalid_state` (including the `in_review` race), and
  missing, ambiguous, foreign or divergent PRs return `checkpoint_mismatch`
  without releasing the job, checkpoint or attempt. Final release reports
  `completed`/`failed` and always identifies run and attempt; worker renewal
  and release calls with missing or mismatched fences are rejected before
  mutation. After a committed release with a lost response or during terminal
  recovery of an expired lease, `not_found`/`lease_expired` is accepted only
  when the ticket already reached the matching terminal state. Bolt additionally records `bolt_started`,
  `bolt_commit` and `release_intent`; ambiguous Bolt states stop with
  `Bolt interrupted: reconciliation required` rather than guessing. Neither
  path claims safety for external side effects outside Pi Durable/receipts;
  check external state after interruptions.
- **Checkout and isolation:** the checkout lives in the worker volume,
  branches are `feat/<slug>-attempt-<n>`, and PR delivery exports an atomic
  git bundle to `incoming/<project>/` for the orchestrator to import into the
  control-plane cache. Agents never receive GitHub App or provider
  credentials. See [desired architecture](desired-architecture.md)
  for the single-worker target and [Pi-Bolt worker](bolt-worker.md)
  for the experimental Bolt candidate, delivery fencing and CI wait.
