# U.4d: one active lease per project worker

`claim_ticket` checks for an unexpired lease held by the authenticated
`(project_id, worker_id)` after handling `claim_key` replay. Both automatic
and explicit claims return `lease_active` (409) when the worker is busy,
before ticket selection. Retry a lost response with the original key.
Release the current lease before requesting another ticket.

The check and grant share a SQLite `BEGIN IMMEDIATE` transaction. Changing
the agent or rotating a token leaves the worker's lease in place. Existing
overlapping leases remain individually releasable; new claims are blocked
until all of them have expired or been released. No schema change is needed.

`orchestrator/tests/single_lease.rs` covers concurrent connections, replay,
release, agent changes and expiration. `phase_a.rs` exercises legacy overlap
and `phase_u4c.rs` verifies that identical worker IDs in different projects
remain independent.

This limit applies to leases granted through the orchestrator. The
[queue](u4d-queue.md) still needs cross-project scheduling, process cleanup
and reconciliation of external effects after lease loss. An expired lease
alone cannot establish that the previous process stopped.
