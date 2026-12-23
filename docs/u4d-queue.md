# U.4d: automatic ticket claims

At `8a1e71052b2fb2c797ecefbb9647d776f22b5b26`, `claim` in
`native/src/bin/worker.rs` calls `claim_ticket`. Setting `WORKER_TICKET_ID`
selects a specific ticket and bypasses automatic ordering.

In `orchestrator/src/service.rs`, `claim_ticket` handles expired leases for
the requested project before selection. Automatic claims consider that
project's `ready` and `in_progress` tickets without a lease or Bolt generation.
The query sorts by priority (urgent, high, medium, low), then by text ID.
The first candidate whose dependencies are all `done` wins. The separate
admin query `next_ready` lists dependency-ready `ready` tickets by ID alone.

`orchestrator/tests/phase_u4d.rs` exercises sequential claims by distinct
workers against SQLite. It checks priority, pending dependencies, active
leases and FIFO for equal priorities when creation and readiness coincide
and IDs have the same width.

## Limits of the evidence

- Reproduced with SQLite: create two high-priority backlog tickets, mark
  `T-0002` ready before `T-0001`, then claim without a ticket ID. The first
  claim returns `T-0001`. The blueprint does not specify when FIFO starts.
  `next_prefixed` pads to at least four digits, so text order also puts
  `T-10000` before `T-9999` (inferred from code).
- Selection has no waiting-time term. A continuous supply of eligible
  higher-priority tickets can defer a lower-priority ticket indefinitely.
- These tests do not establish cross-project scheduling, one active ticket
  per worker, process and context cleanup on project changes, or project,
  attempt and external-effect reconciliation during lease recovery.
