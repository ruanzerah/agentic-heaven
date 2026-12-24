-- Multi-tenant state store for the SDLC orchestrator.
-- Every domain table is scoped by project_id NOT NULL.
PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;

CREATE TABLE IF NOT EXISTS admins (
  token_hash TEXT PRIMARY KEY,
  created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS projects (
  project_id TEXT NOT NULL PRIMARY KEY CHECK (project_id GLOB '[a-z0-9][a-z0-9-]*'),
  repo_path TEXT NOT NULL,
  ci_config_json TEXT NOT NULL,
  smoke_test_cmd TEXT NOT NULL,
  required_approvals INTEGER NOT NULL DEFAULT 1 CHECK (required_approvals BETWEEN 1 AND 5),
  ticket_ready_mode TEXT NOT NULL DEFAULT 'manual' CHECK (ticket_ready_mode IN ('auto','manual')),
  human_approval_required INTEGER NOT NULL DEFAULT 1 CHECK (human_approval_required IN (0,1)),
  github_repo TEXT NOT NULL DEFAULT '',
  model_policy_json TEXT NOT NULL DEFAULT '{}',
  validation_config_json TEXT NOT NULL DEFAULT '{}',
  auto_merge INTEGER NOT NULL DEFAULT 0 CHECK (auto_merge IN (0,1)),
  profile_id TEXT NOT NULL DEFAULT '',
  profile_version INTEGER NOT NULL DEFAULT 0 CHECK (profile_version >= 0),
  profile_json TEXT NOT NULL DEFAULT '',
  stack_json TEXT NOT NULL DEFAULT '',
  round INTEGER NOT NULL DEFAULT 0,
  status TEXT NOT NULL DEFAULT 'active',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

-- Workspace operator credentials (Phase U.4b): trusted console tokens allowed
-- to manage projects (create/edit/archive/select) and act as owner inside an
-- explicitly selected project_id. Stored only as token hashes.
CREATE TABLE IF NOT EXISTS workspace_operators (
  operator_id TEXT PRIMARY KEY CHECK (
    length(operator_id) BETWEEN 1 AND 63
    AND operator_id GLOB '[a-z0-9]*'
    AND operator_id NOT GLOB '*[^a-z0-9-]*'
  ),
  token_hash TEXT NOT NULL UNIQUE,
  status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','revoked')),
  created_at TEXT NOT NULL,
  revoked_at TEXT
);

CREATE TABLE IF NOT EXISTS workspace_audit_log (
  event_id INTEGER PRIMARY KEY AUTOINCREMENT,
  operator_id TEXT NOT NULL,
  action TEXT NOT NULL,
  resource_id TEXT,
  details_json TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS profiles (
  project_id TEXT NOT NULL,
  profile_id TEXT NOT NULL CHECK (
    length(profile_id) BETWEEN 1 AND 63
    AND profile_id GLOB '[a-z0-9]*'
    AND profile_id NOT GLOB '*[^a-z0-9-]*'
  ),
  version INTEGER NOT NULL CHECK (version >= 1),
  status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','approved','archived')),
  display_name TEXT NOT NULL,
  profile_json TEXT NOT NULL,
  content_hash TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  approved_at TEXT,
  approved_by TEXT,
  PRIMARY KEY (project_id, profile_id, version),
  FOREIGN KEY (project_id) REFERENCES projects(project_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS workers (
  project_id TEXT NOT NULL,
  worker_id TEXT NOT NULL,
  agent_id TEXT NOT NULL,
  token_hash TEXT NOT NULL UNIQUE,
  role TEXT NOT NULL DEFAULT 'worker',
  worktree_path TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL DEFAULT 'active',
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, worker_id),
  FOREIGN KEY (project_id) REFERENCES projects(project_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS tickets (
  project_id TEXT NOT NULL,
  ticket_id TEXT NOT NULL,
  type TEXT NOT NULL CHECK (type IN ('feature','refactor','bugfix','removal','hardening')),
  title TEXT NOT NULL,
  description TEXT NOT NULL,
  target_files_json TEXT NOT NULL,
  contracts_json TEXT NOT NULL,
  acceptance_json TEXT NOT NULL,
  depends_on_json TEXT NOT NULL,
  difficulty TEXT NOT NULL DEFAULT 'normal' CHECK (difficulty IN ('easy','normal','hard')),
  priority TEXT NOT NULL DEFAULT 'medium' CHECK (priority IN ('low','medium','high','urgent')),
  attempts INTEGER NOT NULL DEFAULT 0,
  assignee TEXT,
  status TEXT NOT NULL CHECK (status IN ('backlog','ready','in_progress','in_review','changes_requested','blocked','done')),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (project_id, ticket_id),
  FOREIGN KEY (project_id) REFERENCES projects(project_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS chat_messages (
  project_id TEXT NOT NULL,
  message_id INTEGER NOT NULL,
  sender TEXT NOT NULL,
  message TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, message_id),
  FOREIGN KEY (project_id) REFERENCES projects(project_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS prs (
  project_id TEXT NOT NULL,
  pr_id TEXT NOT NULL,
  ticket_id TEXT NOT NULL,
  author_agent_id TEXT NOT NULL,
  branch TEXT NOT NULL,
  base_branch TEXT NOT NULL DEFAULT 'main',
  title TEXT NOT NULL DEFAULT '',
  description TEXT NOT NULL DEFAULT '',
  head_sha TEXT NOT NULL,
  diff_text TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL CHECK (status IN ('open','merged','closed')),
  ci_status TEXT NOT NULL DEFAULT 'pending' CHECK (ci_status IN ('pending','pass','fail')),
  merge_conflict INTEGER NOT NULL DEFAULT 0,
  github_pr_number INTEGER,
  github_pr_url TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (project_id, pr_id),
  FOREIGN KEY (project_id, ticket_id) REFERENCES tickets(project_id, ticket_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS reviews (
  project_id TEXT NOT NULL,
  review_id INTEGER NOT NULL,
  pr_id TEXT NOT NULL,
  reviewer_id TEXT NOT NULL,
  head_sha TEXT NOT NULL,
  decision TEXT NOT NULL CHECK (decision IN ('approve','request_changes')),
  comments_json TEXT NOT NULL,
  valid INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, review_id),
  FOREIGN KEY (project_id, pr_id) REFERENCES prs(project_id, pr_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS ci_runs (
  project_id TEXT NOT NULL,
  ci_id TEXT NOT NULL,
  pr_id TEXT NOT NULL,
  head_sha TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending','pass','fail')),
  logs_text TEXT NOT NULL DEFAULT '',
  logs_path TEXT,
  github_check_run_id INTEGER,
  started_at TEXT NOT NULL,
  finished_at TEXT,
  PRIMARY KEY (project_id, ci_id),
  FOREIGN KEY (project_id, pr_id) REFERENCES prs(project_id, pr_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS private_notes (
  project_id TEXT NOT NULL,
  note_id INTEGER NOT NULL,
  agent_id TEXT NOT NULL,
  turn_phase TEXT NOT NULL,
  note TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, note_id),
  FOREIGN KEY (project_id) REFERENCES projects(project_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS smoke_runs (
  project_id TEXT NOT NULL,
  run_id INTEGER NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pass','fail')),
  logs_text TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, run_id),
  FOREIGN KEY (project_id) REFERENCES projects(project_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS audit_log (
  project_id TEXT NOT NULL,
  event_id INTEGER NOT NULL,
  actor TEXT NOT NULL,
  action TEXT NOT NULL,
  resource_id TEXT,
  details_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, event_id),
  FOREIGN KEY (project_id) REFERENCES projects(project_id) ON DELETE CASCADE
);


-- ============================================================
-- Phase A: leases, durable runs, approvals, validations, artifacts, and decisions
-- ============================================================

CREATE TABLE IF NOT EXISTS leases (
  project_id TEXT NOT NULL,
  ticket_id TEXT NOT NULL,
  worker_id TEXT NOT NULL,
  agent_id TEXT NOT NULL,
  attempt INTEGER NOT NULL,
  durable_task_id TEXT NOT NULL,
  acquired_at TEXT NOT NULL,
  renewed_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  PRIMARY KEY (project_id, ticket_id),
  FOREIGN KEY (project_id, ticket_id) REFERENCES tickets(project_id, ticket_id) ON DELETE CASCADE
);

-- Survives lease expiry: losing a heartbeat does not prove a prompt was unused.
CREATE TABLE IF NOT EXISTS bolt_generations (
  project_id TEXT NOT NULL,
  ticket_id TEXT NOT NULL,
  attempt INTEGER NOT NULL,
  PRIMARY KEY (project_id, ticket_id),
  FOREIGN KEY (project_id, ticket_id) REFERENCES tickets(project_id, ticket_id) ON DELETE CASCADE
);

-- Automatic dispatch is a per-project clock. Tickets retain their position
-- while waiting for dependencies; eligibility is checked at claim time.
CREATE TABLE IF NOT EXISTS queue_clock (
  project_id TEXT NOT NULL PRIMARY KEY REFERENCES projects(project_id) ON DELETE CASCADE,
  dispatches INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS queue_entries (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id TEXT NOT NULL,
  ticket_id TEXT NOT NULL,
  entered_at_dispatch INTEGER NOT NULL,
  UNIQUE (project_id, ticket_id),
  FOREIGN KEY (project_id, ticket_id) REFERENCES tickets(project_id, ticket_id) ON DELETE CASCADE
);

CREATE VIEW IF NOT EXISTS queue_pending AS
SELECT t.project_id, t.ticket_id, COALESCE(c.dispatches, 0) AS dispatches, t.created_at
FROM tickets t LEFT JOIN queue_clock c USING (project_id)
WHERE t.status IN ('ready', 'in_progress')
  AND NOT EXISTS (SELECT 1 FROM leases l WHERE l.project_id=t.project_id AND l.ticket_id=t.ticket_id);

CREATE TRIGGER IF NOT EXISTS queue_created AFTER INSERT ON tickets
BEGIN
  INSERT INTO queue_entries(project_id, ticket_id, entered_at_dispatch)
    SELECT project_id, ticket_id, dispatches FROM queue_pending
    WHERE project_id=NEW.project_id AND ticket_id=NEW.ticket_id;
END;

CREATE TRIGGER IF NOT EXISTS queue_transition AFTER UPDATE OF status ON tickets
WHEN OLD.status <> NEW.status
BEGIN
  DELETE FROM queue_entries WHERE project_id=NEW.project_id AND ticket_id=NEW.ticket_id;
  INSERT INTO queue_entries(project_id, ticket_id, entered_at_dispatch)
    SELECT project_id, ticket_id, dispatches FROM queue_pending
    WHERE project_id=NEW.project_id AND ticket_id=NEW.ticket_id;
END;

CREATE TRIGGER IF NOT EXISTS queue_claimed AFTER INSERT ON leases
BEGIN
  DELETE FROM queue_entries WHERE project_id=NEW.project_id AND ticket_id=NEW.ticket_id;
END;

CREATE TRIGGER IF NOT EXISTS queue_released AFTER DELETE ON leases
BEGIN
  INSERT INTO queue_entries(project_id, ticket_id, entered_at_dispatch)
    SELECT project_id, ticket_id, dispatches FROM queue_pending
    WHERE project_id=OLD.project_id AND ticket_id=OLD.ticket_id;
END;

-- Older snapshots lack readiness history. Never resequence existing entries.
INSERT INTO queue_entries(project_id, ticket_id, entered_at_dispatch)
SELECT p.project_id, p.ticket_id, p.dispatches FROM queue_pending p
WHERE NOT EXISTS (SELECT 1 FROM queue_entries q WHERE q.project_id=p.project_id AND q.ticket_id=p.ticket_id)
ORDER BY p.created_at, length(p.ticket_id), p.ticket_id;

CREATE TABLE IF NOT EXISTS agent_runs (
  project_id TEXT NOT NULL,
  run_id TEXT NOT NULL,
  ticket_id TEXT NOT NULL,
  role TEXT NOT NULL,
  agent_id TEXT NOT NULL,
  worker_id TEXT NOT NULL DEFAULT '',
  attempt INTEGER NOT NULL,
  durable_task_id TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('running','completed','failed','abandoned')),
  started_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  finished_at TEXT,
  PRIMARY KEY (project_id, run_id),
  FOREIGN KEY (project_id, ticket_id) REFERENCES tickets(project_id, ticket_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS approval_requests (
  project_id TEXT NOT NULL,
  approval_id TEXT NOT NULL,
  ticket_id TEXT NOT NULL,
  pr_id TEXT NOT NULL,
  head_sha TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending','approved','rejected','stale')),
  requested_by TEXT NOT NULL,
  requested_at TEXT NOT NULL,
  decided_by TEXT,
  decided_at TEXT,
  decision_note TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (project_id, approval_id),
  FOREIGN KEY (project_id, pr_id) REFERENCES prs(project_id, pr_id) ON DELETE CASCADE,
  FOREIGN KEY (project_id, ticket_id) REFERENCES tickets(project_id, ticket_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS validations (
  project_id TEXT NOT NULL,
  validation_id TEXT NOT NULL,
  ticket_id TEXT NOT NULL,
  pr_id TEXT NOT NULL,
  head_sha TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending','running','pass','fail')),
  phases_json TEXT NOT NULL DEFAULT '[]',
  summary TEXT NOT NULL DEFAULT '',
  requested_at TEXT NOT NULL,
  started_at TEXT,
  finished_at TEXT,
  claimed_by TEXT NOT NULL DEFAULT '',
  claimed_at TEXT,
  PRIMARY KEY (project_id, validation_id),
  FOREIGN KEY (project_id, pr_id) REFERENCES prs(project_id, pr_id) ON DELETE CASCADE,
  FOREIGN KEY (project_id, ticket_id) REFERENCES tickets(project_id, ticket_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS artifacts (
  project_id TEXT NOT NULL,
  artifact_id TEXT NOT NULL,
  ticket_id TEXT NOT NULL,
  pr_id TEXT NOT NULL DEFAULT '',
  validation_id TEXT NOT NULL DEFAULT '',
  kind TEXT NOT NULL,
  path TEXT NOT NULL,
  mime TEXT NOT NULL DEFAULT '',
  metadata_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, artifact_id),
  FOREIGN KEY (project_id, ticket_id) REFERENCES tickets(project_id, ticket_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS decisions (
  project_id TEXT NOT NULL,
  decision_id INTEGER NOT NULL,
  ticket_id TEXT NOT NULL DEFAULT '',
  agent_id TEXT NOT NULL DEFAULT '',
  role TEXT NOT NULL,
  stage TEXT NOT NULL,
  model_alias TEXT NOT NULL,
  effort TEXT NOT NULL,
  rule_applied TEXT NOT NULL,
  context_policy TEXT NOT NULL DEFAULT 'clean',
  fallback_alias TEXT NOT NULL DEFAULT '',
  details_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, decision_id),
  FOREIGN KEY (project_id) REFERENCES projects(project_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_leases_expires ON leases(project_id, expires_at);
CREATE INDEX IF NOT EXISTS idx_agent_runs_ticket ON agent_runs(project_id, ticket_id, run_id);
CREATE INDEX IF NOT EXISTS idx_approvals_pr ON approval_requests(project_id, pr_id, head_sha, status);
CREATE INDEX IF NOT EXISTS idx_validations_pr ON validations(project_id, pr_id, head_sha, status);
CREATE INDEX IF NOT EXISTS idx_artifacts_ticket ON artifacts(project_id, ticket_id, created_at);
CREATE INDEX IF NOT EXISTS idx_decisions_ticket ON decisions(project_id, ticket_id, created_at);
CREATE INDEX IF NOT EXISTS idx_tickets_status ON tickets(project_id, status);
-- Idempotency of claim_ticket: the original response is bound to claim_key
-- so a retry after a lost response returns the same claim without
-- claiming another ticket.
CREATE TABLE IF NOT EXISTS claim_requests (
  project_id TEXT NOT NULL,
  claim_key TEXT NOT NULL,
  worker_id TEXT NOT NULL,
  agent_id TEXT NOT NULL,
  ticket_id TEXT NOT NULL,
  run_id TEXT NOT NULL,
  model_decision_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, claim_key),
  FOREIGN KEY (project_id) REFERENCES projects(project_id) ON DELETE CASCADE
);

-- Phase F: review queue (reviewer with clean context) and sequential merge queue.
CREATE TABLE IF NOT EXISTS review_tasks (
  project_id TEXT NOT NULL,
  review_task_id TEXT NOT NULL,
  pr_id TEXT NOT NULL,
  ticket_id TEXT NOT NULL,
  head_sha TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('pending','claimed','completed','failed','stale')),
  attempt INTEGER NOT NULL DEFAULT 0,
  claimed_by TEXT NOT NULL DEFAULT '',
  claimed_at TEXT,
  lease_expires_at TEXT,
  model_decision_json TEXT NOT NULL DEFAULT '{}',
  run_id TEXT NOT NULL DEFAULT '',
  completed_review_id INTEGER,
  result_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (project_id, review_task_id),
  FOREIGN KEY (project_id, pr_id) REFERENCES prs(project_id, pr_id) ON DELETE CASCADE,
  FOREIGN KEY (project_id, ticket_id) REFERENCES tickets(project_id, ticket_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS merge_queue (
  project_id TEXT NOT NULL,
  queue_id INTEGER NOT NULL,
  pr_id TEXT NOT NULL,
  ticket_id TEXT NOT NULL,
  head_sha TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('queued','processing','merged','blocked','stale','cancelled')),
  reason TEXT NOT NULL DEFAULT '',
  result_json TEXT NOT NULL DEFAULT '{}',
  enqueued_by TEXT NOT NULL DEFAULT '',
  queued_at TEXT NOT NULL,
  started_at TEXT,
  claim_token TEXT NOT NULL DEFAULT '',
  finished_at TEXT,
  PRIMARY KEY (project_id, queue_id),
  FOREIGN KEY (project_id, pr_id) REFERENCES prs(project_id, pr_id) ON DELETE CASCADE,
  FOREIGN KEY (project_id, ticket_id) REFERENCES tickets(project_id, ticket_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_review_tasks_pr ON review_tasks(project_id, pr_id, head_sha, status);
CREATE INDEX IF NOT EXISTS idx_merge_queue_status ON merge_queue(project_id, status, queue_id);

-- Idempotency of PM/operator mutations: deterministic request_id returns
-- the original response without repeating the effect (e.g., creating a duplicate
-- ticket after a runner crash/restart between the MCP call and writing local state).
CREATE TABLE IF NOT EXISTS mutation_requests (
  project_id TEXT NOT NULL,
  request_id TEXT NOT NULL,
  tool TEXT NOT NULL,
  args_hash TEXT NOT NULL,
  response_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (project_id, request_id),
  FOREIGN KEY (project_id) REFERENCES projects(project_id) ON DELETE CASCADE
);

-- Durable intents for external side effects. `open_pr` records a fence-bound
-- intent before pushing a branch or creating a GitHub PR so a lost lease,
-- crash, or ambiguous API response can be reconciled without orphaned PRs
-- or duplicate effects. `applied` means the local PR row committed with the
-- effect; `reconciled` means a local PR already represents it.
CREATE TABLE IF NOT EXISTS external_effects (
  project_id TEXT NOT NULL,
  effect_id TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('github_open_pr')),
  ticket_id TEXT NOT NULL,
  agent_id TEXT NOT NULL,
  worker_id TEXT NOT NULL DEFAULT '',
  branch TEXT NOT NULL,
  base_branch TEXT NOT NULL DEFAULT 'main',
  expected_attempt INTEGER,
  expected_run_id TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL CHECK (status IN ('pending','applied','reconciled','compensated','superseded','failed')),
  generation INTEGER NOT NULL DEFAULT 1 CHECK (generation >= 1),
  github_repo TEXT NOT NULL DEFAULT '',
  head_sha TEXT NOT NULL DEFAULT '',
  pr_number INTEGER,
  pr_url TEXT NOT NULL DEFAULT '',
  last_error TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (project_id, effect_id),
  FOREIGN KEY (project_id) REFERENCES projects(project_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_external_effects_status ON external_effects(project_id, status, created_at);
