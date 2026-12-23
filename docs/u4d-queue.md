# U.4d: automatic ticket claims

`claim_ticket` dispatches within one project. An explicit ticket ID (including
`WORKER_TICKET_ID`) bypasses queue ordering and does not advance the dispatch
clock. The admin query `next_ready` remains a dependency-ready list by ID; it
does not predict the next claim.

Explicit claims still validate the ticket: its status must be `ready`,
`in_progress` or `changes_requested`, and it must have no active lease or
pending Bolt generation (`reconcile_bolt`). A `ready` ticket with unfinished
dependencies fails with `dependency_pending`. Automatic selection with no
eligible ticket returns HTTP 404 `no_ready_ticket`.

## Ordering and progress

1. Consider `ready` and `in_progress` tickets without a lease or pending Bolt
   generation, using their queue entry and the project's dispatch clock
   (defaulting to zero dispatches). Skip candidates whose dependencies are not
   all `done`.
2. First serve tickets that have waited for at least eight successful automatic
   claims since their queue entry, oldest queue entry first. Otherwise choose
   urgent, high, medium, then other (`low`), breaking ties by queue entry order.
   The SQL `CASE` maps promoted entries
   (`COALESCE(c.dispatches, 0) - q.entered_at_dispatch >= 8`) to `-1`, then
   orders priority `urgent` (0), `high` (1), `medium` (2) and other (`low`, 3),
   with `q.seq` breaking ties.
3. Commit the clock advance, lease, run and queue changes together. A replay,
   explicit claim, renewal or rolled-back transaction does not advance the clock.

Eight is a scheduling policy, independent of heartbeat duration and wall time.
It permits short priority bursts. A backlog of promoted tickets can delay even
urgent work. Once promoted, no later entry can overtake the ticket. With N older
entries at the start of continuous eligibility, the ticket is served within
8 + N + 1 successful automatic claims if those claims continue. A failed or
expired attempt rejoins at the tail, so it cannot repeatedly consume an older
position. This bound excludes explicit selection and cross-project scheduling.

## Persistence

SQLite triggers in `orchestrator/src/schema.sql` record queue entry on creation
or a status transition into a waiting state, and on lease removal for a ticket
still in a waiting state. Before replay or selection, expiry is processed at
claim time in `expires_at, length(ticket_id), ticket_id` order: matching running
`agent_runs` become `abandoned`, the lease is deleted with a `lease_expired`
audit event, and a ticket still in a waiting state re-enters the queue. Changing
status resets the position. Edits that keep the same status preserve it. A
pending dependency does not reset the position: the ticket can already be
promoted when its last dependency completes.

`queue_entries` stores a sequence and the project's dispatch count at entry.
`queue_clock` stores the count per project. Only relative order within a project
matters. The sequence is internal and is not returned by ticket reads. Missing
entries on startup use `created_at, length(ticket_id), ticket_id` as a
deterministic fallback; older databases lack exact readiness history. Existing
entries keep their order.

These schema additions need a reviewed upgrade before use with existing data.
Use a single orchestrator version: older versions do not advance the dispatch
clock or honor promotion. Preserve the database and queue state together.
The ordering tests in `orchestrator/tests/phase_u4d.rs` use disposable SQLite
fixtures. They do not establish worker process cleanup or effect reconciliation.
