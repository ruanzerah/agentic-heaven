# Worker harness parity — Q (Pi Durable) vs Pi-Bolt + Durable

Scope: read-only static analysis of immutable revision
`ef2d2af695723c7c29bac74e32bc0970d10af605` (clean tree), docs also read at
`c3a7f7656696b7941b7cb712d4a7b2dc1d0ef4d5` (`docs/product-vision.md`, `rules.md`,
`desired-architecture.md`; the `worker/` tree is identical in both commits).
No test was executed, no network, no credentials. Line numbers refer to
`ef2d2af695723c7c29bac74e32bc0970d10af605`.

**Verdict: not safe to retire Q.** Bolt is stronger on tooling, confinement and delivery
fencing, but it cannot resume an interrupted attempt, cannot run attempts > 1 and has no
graceful failure path. Four blocking gaps (G1–G4) must close first.

Legend: OK = parity or Bolt superset · DIV = recorded divergence · GAP = Bolt lacks it ·
UNVERIFIED = depends on runtime behavior not checked here.

## 1. Capability matrix

| # | Capability | Q (current, default) | Bolt + Durable (current, opt-in) | Status |
|---|---|---|---|---|
| 1 | Code tools | `CodingTools` from pi-durable (`worker/src/durable.js:66`); no path confinement, container is the limit | `read/write/edit/bash/ls/find/grep`; file and search paths confined to the real checkout, fail closed (`worker/bolt/paths.js:13`, `worker/bolt/worker.js:53-77`) | OK |
| 2 | MCP tools/resources | None; child may only call `open_pr/list_prs/post_chat` through the supervisor (`worker/src/agent-child.js:12,104`) | Project `.pi/mcp.json` via `builtin:mcp` as agent UID; `tool_search` discovers tools; both blocked after `open_pr` (`native/src/bin/worker/bolt.rs:281-284`, `worker/bolt/worker.js:8-10`) | OK (Bolt-only) |
| 3 | Code Mode | pi-durable codemode, 64 MiB sandbox, 60 s deadline (`durable.js:68-69`, `worker/src/codemode.js:3`) | `builtin:codemode` + `tool_search`, 256 MiB, 60 s forced (`worker/bolt/budget.js:1,22`) | DIV (memory, already recorded) |
| 4 | Marketplace/plugins/extensions/skills | None: only `worker-tools` extension (`worker/src/tools.js:118-122`) | `--no-extensions` + builtins + one image extension; project `.pi/skills` and `AGENTS.md` kept only inside the checkout (`worker.js:25-51`). No catalog, quarantine or marketplace in either path (rules I11: planned) | OK (neither has it) |
| 5 | Long sessions/checkpoints | Durable SQLite journal per worker (`durable.js:29-31,70-84`); conversation resumed by id; up to 3 auto-continues (`durable.js:13,194-209`) | New JSONL session per attempt, outside the checkout, diagnostic only, never resumed (`bolt.rs:154-158,281`; `docs/bolt-worker.md:75-82`). Durable is used only for the CI wait (`worker/bolt/ci.js`) | GAP (phase T.6 open, `docs/blueprint.md:506-508`) |
| 6 | Crash/restart/lease fencing | `renew_lease` with attempt/run fences (`worker.rs:385-394,402-404`); lease loss aborts; expiry → ticket re-claimed with a new run and the same Durable task (`worker.rs:442-473,480-543`) | Generation reserved with `begin_bolt` and six-field lease check (`bolt.rs:114-128,310-319`); orchestrator holds `bolt_generations` so an expired lease cannot start another generation and rejects `begin_bolt` for GitHub-linked projects (`orchestrator/src/service.rs:7567-7577`). After `bolt_started`, any interruption → reconciliation, worker exits, manual `update_ticket_status` (`worker.rs:429-447,551-558`; `docs/bolt-worker.md:200-205`) | GAP (G1, G2) |
| 7 | Model/config behavior | Alias and effort from `model_decision`; effort normalized to `off…max` (`worker/src/config.js:100-104`); context window and max tokens from env; `maxTurns` → `turn_limit` → attempt `failed` | `--model agentic-heaven/<alias> --thinking <effort>`; Rust rejects a mismatched state before prompting (`bolt.rs:298-305`); same env limits. `maxTurns` → error without release (`bolt.rs:357-363`) | GAP (G3) |
| 8 | Git checkout/delivery | Clone, branch `feat/<slug>-attempt-<n>`, commit `--allow-empty`, bundle written without head check (`worker/src/git.js:141-221,249-299`; `worker/src/pr.js:73-99`) | Same helpers, always a fresh clone; branch or gitdir divergence → stop; hooks disabled and local config replaced before commit; bundle verified against the saved head; 3 export attempts (`worker/bolt/git.js:35-51`; `bolt.rs:175-218`) | OK (Bolt stricter) |
| 9 | `open_pr`/reconciliation | Explicit call renews, sends fences, validates the receipt (`worker.rs:754-793,1126-1144`); finalizer re-lists on `conflict`/`invalid_state`, rejects foreign or divergent PRs (`worker.rs:1165-1245`) | Explicit call stops the tree, commits, exports, opens and resumes Bolt (`bolt.rs:388-422`); automatic delivery after the answer; PR must match `bolt_commit.head` (`worker.rs:1146-1163`); release replayed by `release_intent` (`worker.rs:1246-1282`) | OK for local projects; GAP for GitHub-linked (G4) |
| 10 | Idempotency | Claim key persisted before `claim_ticket`; chat `request_id` derived from the Durable call id with `replay:"safe"` and up to 32 receipts in job state (`worker.rs:308-384,948-1000`; `tools.js:84,96`) | Same claim code; chat id `bolt-chat:<run_id>:<seq>` kept in memory, no persisted receipt; a lost response fails the attempt instead of resending (`bolt.rs:342,426-438`) | DIV (fail-stop vs replay); see G6 |
| 11 | Secret/UID isolation | Token only in the supervisor; child as uid/gid 10001; bash env from a fixed allowlist (`worker/src/durable.js:16-27`). Control fields come from agent-writable `job-context.json` and `durable.sqlite` and are only type-checked (`agent-child.js:71-101`; `worker.rs:683-702`) | Token only in the supervisor; agent as uid/gid 10001; per-attempt HOME; no agent-writable input drives control after start. `--approve` executes project `.pi/mcp.json` automatically (`bolt.rs:281`; `docs/bolt-worker.md:105-113`) | OK for secrets; UNVERIFIED U4, U6 |
| 12 | Visual validation | Not implemented in the harness; image has Xvfb/XFCE/scrot and both paths forward `DISPLAY` (`worker/Dockerfile:16`, `worker/entrypoint.sh:3-14`, `worker.rs:852`) | Same | OK (neither has it); UNVERIFIED U7 |
| 13 | SIGKILL/SIGTERM recovery | SIGTERM keeps state and exits (`worker/test/worker.recovery.test.js:842`). SIGKILL mid-`bash` or mid-`codemode` resumes without repeating the effect (`worker.recovery.test.js:139-141`) | SIGKILL before `bolt_started` → attempt `failed`, next attempt uses Q; bundle recoverable by saved SHA (`worker.e2e.test.js:971`); otherwise reconciliation | GAP (G1) |
| 14 | Replay without duplicate effects | Durable journal: an interrupted tool is not re-executed; chat receipts and PR re-list prevent duplicates. Only `bash` and `codemode` are tested | Bundle re-export and PR re-list are idempotent; a repeated model prompt or tool call after a crash is not possible because the attempt never restarts | GAP (G1) |
| 15 | Supervisor barriers | Commit runs inside the agent child, with agent-writable git config and hooks; no process-tree barrier; bundle head not checked (`git.js:43-58,192-221`; `pr.js:85-92`) | `stop_tree` freezes Bolt and descendants, kills writers before Git, resumes only Bolt (`bolt.rs:7-112`); subreaper cleanup before the automatic commit (`worker.rs:107-139,570-572`) | OK (Bolt stricter) |

## 2. Blocking gaps (Bolt must gain these before Q is removed)

- **G1 — resume the same attempt.** Q: `durable.js:83,87-137`, `worker.rs:480-543`. Bolt:
  `worker.rs:551-558` returns reconciliation; `docs/bolt-worker.md:200-205` requires an
  administrator. Consequence: every SIGKILL, host restart or lease loss stalls the worker.
- **G2 — attempts after the first.** `worker.rs:357-361` selects Bolt only for attempt 1 and
  `worker.rs:483-488` forbids reclaim for Bolt. Rework (`changes_requested`) cannot run.
- **G3 — failure mapping.** `bolt.rs:191-201` maps only startup failure to `failed`. A turn
  limit (`bolt.rs:359-362`), missing answer (`bolt.rs:460`) or unexpected event exits with
  code 1 and no `release_lease`; the ticket stays `in_progress`. Q releases `failed` and the
  ticket returns to `ready` (`worker.e2e.test.js:1663`).
- **G4 — GitHub-linked projects.** `docs/bolt-worker.md:175-176` says Bolt is local-only.
  The orchestrator already fails closed: `renew_lease` with `begin_bolt` rejects a
  project with a non-empty `github_repo` (`orchestrator/src/service.rs:7567-7573`,
  returning `reconciliation_required` 409 at `:817-823`) before any prompt is sent
  (`bolt.rs:310-318` precedes `:333`). Since `bolt_started` is persisted first
  (`bolt.rs:306`), the attempt most likely stalls for administrator reconciliation
  rather than falling back to Q (static reading; not executed). The gap is Bolt support
  for GitHub-linked projects plus a clean, tested fallback/recovery outcome, not a
  missing guard. Bolt `deliver` always sends `expected_local_head`
  (`worker.rs:1224-1232`); Q omits it for linked projects (`worker.rs:1204,1233-1235`).

## 3. Divergences needing an owner decision

- **G5 — prompt content.** Q sends the profile prompt, approved commands, stack endpoints
  and the full ticket as a pretty-printed JSON block with explicit workflow instructions
  (`worker/src/prompt.js:59-92`). Bolt sends the profile prompt plus one fixed line with
  the full ticket serialized as compact JSON (`bolt.rs:324-332`), so the title and
  description are already present; it omits approved commands, stack endpoints and Q's
  workflow instructions. An owner decision is required on the format and missing content.
- **G6 — chat idempotency.** Q persists chat receipts; Bolt relies on not restarting. If G1
  adds restart, Bolt needs persisted receipts or a deterministic id.
- **G7 — bash environment.** Q builds the shell env from an allowlist; Bolt's process
  receives `WORKER_DB_PASSWORD`, `DISPLAY` and stack endpoint variables
  (`worker.rs:848-883`, asserted in `worker.e2e.test.js:409-426`).
- **G8 — CI wait exists only for Bolt** (`native/src/bin/worker/ci_wait.rs:4-14`). Nothing is
  lost, but Q tests cover none of it.

## 4. Unverified runtime assumptions

- **U1** Pi-Bolt is not pinned; each run resolves the latest release
  (`docs/bolt-worker.md:26-33`). RPC events the supervisor depends on (`extension_ui_request`,
  `agent_settled`, `turn_start`, `get_state` shape) may change between runs.
- **U2** Whether Q's `bash` receives only `shellEnv` or a merged `process.env` depends on
  pi-durable 1.11.0, which was not inspected (the installed copy elsewhere is 1.10.0).
- **U3** The exact tool list of `CodingTools` in 1.11.0.
- **U4** Whether project MCP servers inherit `MODEL_PROXY_TOKEN` or `WORKER_DB_PASSWORD`.
  The extension deletes the proxy token from its own environment
  (`worker/bolt/worker.js:16-17`), but the spawn order is not tested.
- **U5** Bolt's behavior when the supervisor is SIGKILLed (stdin closes) and whether its
  descendants exit; no test found.
- **U6** Whether the agent can alter delivery by writing `job-context.json` or
  `durable.sqlite` (both agent-owned) on the Q path.
- **U7** Visual validation is not exercised by any worker test.
- **U8** Runtime ticket state after `begin_bolt` is refused for a GitHub-linked project.
  The refusal itself is confirmed statically (`orchestrator/src/service.rs:7567-7573`,
  returning `reconciliation_required` 409 at `:817-823`); whether the persisted
  `bolt_started` attempt then stalls for administrator reconciliation or has another
  recovery path is unverified because no test exercises it.
- **U9** Most Bolt supervisor tests use a fake `pi` script (`worker.e2e.test.js:132,432,463`,
  `489,550,574`). Real-Bolt tests cover tools, MCP, skills, Code Mode and delivery
  (`:446,607,971-1265`), not crash recovery.
- **U10** Compaction and context limits in long sessions: no configuration found in either path.

## 5. Golden transcript fixtures

Format: one versioned JSON per case under `worker/test/fixtures/golden/`, holding the proxy
request bodies, the MCP call log (name and arguments), tool effects (files written, chat
rows, PR rows, proxy usage counters), `state.json` after the run and the exit code.
Normalize timestamps, UUIDs, PIDs and temp paths. A comparator reports any difference
outside an explicit allowlist.

| Fixture | Content | Must match between Q and Bolt |
|---|---|---|
| F1 | Full task: `write` → `bash` → Code Mode → `post_chat` → answer → automatic PR | Effect set, chat row, PR row, release status, usage counter count |
| F2 | Explicit `open_pr` with a project MCP server and a detached background writer | One PR, bundle head equals PR head, no writer alive at publication |
| F3 | SIGKILL at: after claim; after generation start; mid-`bash`; after commit; after bundle; after `open_pr`; after release intent; after release | No duplicated model prompt, tool effect, chat, PR or release; final ticket state |
| F4 | SIGTERM at the same points | Same as F3 after restart |
| F5 | Lease expiry and reassignment to another worker during each phase | Old run makes no further mutation; new run completes |
| F6 | Lost MCP response for `post_chat` and `open_pr` | One chat row, one PR |
| F7 | System and user prompts for one ticket and profile | Text, or a recorded accepted difference (G5) |
| F8 | CI wait interrupted and resumed (Bolt only) | One release, terminal CI result |

F3 and F4 are captured first on Q (the reference) and must then pass on Bolt; today they
cannot (G1).

## 6. Migration slices (smallest first; each ships with a failing test first)

1. **S0 — capture goldens.** Record F1–F7 from Q with the fixture provider and mock MCP; add
   the comparator. No behavior change.
2. **S1 — split shared code.** `worker/bolt/git.js:4-5` imports `worker/src/checkout.js` and
   `git.js`, which import `errors.js`. Move these three to a shared directory; update
   `worker/Dockerfile:36-39` and the checks in `.github/workflows/ci.yml:72-74,135-136`.
   Bolt tests must stay green.
3. **S2 — failure mapping (G3).** Map turn limit, missing answer and abort to `failed` plus a
   release intent. Test: fake `pi` emits `maxTurns + 1` `turn_start` events; ticket ends
   `ready`.
4. **S3 — prompt parity (G5).** Add approved-command lines, stack-endpoint lines and Q's
   workflow instructions to the Bolt prompt (the full ticket JSON is already present),
   with an owner decision on the final format/content. Test: F7.
5. **S4 — project kind (G4).** Decide whether to support GitHub-linked projects or keep
   the existing fail-closed `begin_bolt` refusal; make the resulting ticket state cleanly
   recoverable instead of stalling for reconciliation. Test the refusal, ticket state and
   chosen fallback/recovery path.
6. **S5 — attempts > 1 (G2).** Allow Bolt on any attempt with a fresh HOME and session. Test:
   `changes_requested` runs attempt 2 on Bolt.
7. **S6 — durable Bolt loop (G1).** Journal turns, tool calls and results per
   `durable_task_id`; resume only safe operations. Tests: F3 with real Bolt and the Rust proxy.
8. **S7 — Bolt reclaim.** Replace manual reconciliation in `recover` (`worker.rs:443-447`)
   with a fenced reclaim on top of S6. Tests: F4, F5.
9. **S8 — chat receipts (G6).** Persist Bolt chat receipts. Test: F6.
10. **S9 — shadow period.** Make Bolt the default, run the goldens on both executors in CI.
11. **S10 — delete Q.** Only after S0–S9 pass twice consecutively on the reviewed SHA. Remove
    `agent-child.js`, `durable.js`, `tools.js`, `prompt.js`, `models.js`, `codemode.js`,
    `config.js`, `job-context.js`, `log.js`, `pr.js`; the Q branch of `agent()`
    (`worker.rs:648-846`), `reclaim_q` and the chat receipt helpers; the Q-only tests in
    `native/tests/worker.rs`; `pi-codemode` from `worker/package.json`; the Q reference in
    `e2e/pi-lab/probe.mjs:38`. Keep `pi-durable`, `chord`, `pi-schema` and `pi-ai`: the CI
    wait and the Bolt extension import them.

## 7. Deletion gate

Do not delete Q until: G1–G4 are closed with tests that failed before the fix; F1–F7 pass
on Bolt with the real signed Bolt binary; every Q test removed in S10 has a named Bolt
replacement; G5–G7 have a recorded owner decision; and `docs/worker.md`,
`docs/bolt-worker.md` and `docs/desired-architecture.md` describe the single runtime.
