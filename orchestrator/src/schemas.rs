use serde_json::{json, Map, Value};

pub const PROJECT_PATTERN: &str = "^[a-z0-9][a-z0-9-]{0,62}$";
pub const BRANCH_PATTERN: &str = "^feat/[a-zA-Z0-9._/-]+$";
const LOCAL_HEAD_PATTERN: &str = "^[0-9a-f]{40}$";
pub const CLAIM_KEY_PATTERN: &str = "^[A-Za-z0-9._:-]{8,200}$";

pub const TOOL_NAMES: [&str; 47] = [
    "register_project",
    "list_projects",
    "get_project",
    "update_project",
    "archive_project",
    "register_profile",
    "list_profiles",
    "get_profile",
    "approve_profile",
    "select_project_profile",
    "archive_profile",
    "create_ticket",
    "get_tickets",
    "update_ticket",
    "update_ticket_status",
    "read_chat",
    "post_chat",
    "open_pr",
    "list_prs",
    "get_pr_diff",
    "wait_for_ci",
    "review_pr",
    "log_private_note",
    "claim_ticket",
    "renew_lease",
    "release_lease",
    "list_agent_runs",
    "request_approval",
    "list_approvals",
    "decide_approval",
    "request_validation",
    "claim_validation",
    "record_validation",
    "list_validations",
    "register_artifact",
    "list_artifacts",
    "read_artifact",
    "record_decision",
    "list_decisions",
    "select_model",
    "request_review",
    "claim_review",
    "release_review",
    "list_review_tasks",
    "enqueue_merge",
    "list_merge_queue",
    "process_merge_queue",
];

/// Extra repo read tools, exposed only to the `pm` role
/// (read-only, restricted to the project's own repo_path).
pub const PM_TOOL_NAMES: [&str; 3] = ["list_files", "read_file", "search_code"];

pub fn tool_description(name: &str) -> &'static str {
    match name {
        "register_project" => "Registers a multi-tenant project in the global workspace (admin).",
        "list_projects" => {
            "Lists projects visible to the token (admin/workspace operator: all, optionally filtered by status; worker: its own)."
        }
        "get_project" => "Returns one project by project_id (admin/workspace operator, or its own project token).",
        "update_project" => "Updates active project configuration (admin/workspace operator): ready mode, human approval, CI, GitHub repo; refresh_stack rescans the repository stack manifest.",
        "archive_project" => "Archives an active project by project_id after confirming project_id (admin/workspace operator). Archived projects are read-only.",
        "register_profile" => "Registers a versioned project profile as pending approval (admin).",
        "list_profiles" => "Lists versioned project profiles with status/profile filters (admin).",
        "get_profile" => "Returns a versioned project profile (admin).",
        "approve_profile" => "Approves a pending versioned project profile for operator use (admin).",
        "select_project_profile" => {
            "Selects an approved profile version as the project's effective profile snapshot (admin)."
        }
        "archive_profile" => {
            "Archives a profile version so it can no longer be approved or selected (admin)."
        }
        "create_ticket" => "Creates a structured ticket; ready status requires auto mode (PM) or admin.",
        "get_tickets" => "Lists the project's tickets with an optional filter.",
        "update_ticket" => "Edits the content of a ticket not yet started (backlog/ready/blocked; admin or PM).",
        "update_ticket_status" => {
            "Applies a validated state transition; backlog->ready requires admin or PM in auto mode."
        }
        "read_chat" => "Reads messages from the project channel since since_id.",
        "post_chat" => "Posts a message to the project channel.",
        "open_pr" => "Opens an internal PR linked to a ticket and triggers pending CI.",
        "list_prs" => "Lists the project's PRs filtered by status.",
        "get_pr_diff" => "Returns the PR diff against main.",
        "wait_for_ci" => "Returns the CI status/logs for the current head_sha.",
        "review_pr" => "Records approve/request_changes; the author cannot review their own PR.",
        "log_private_note" => "Records a private write-only note for operator auditing.",
        "claim_ticket" => "Worker atomically claims an eligible ticket and creates a lease + durable run.",
        "renew_lease" => "Worker renews the lease for the ticket it owns.",
        "release_lease" => "Worker ends the lease/run (completed/failed); failure returns the ticket to ready.",
        "list_agent_runs" => "Lists the project's durable runs (admin), with optional filtering by ticket/status.",
        "request_approval" => "Queues a human approval request for the current head_sha of a PR (admin).",
        "list_approvals" => "Lists the project's approval queue (filters status/pr_id).",
        "decide_approval" => "Operator approves/rejects pending requests in batches; validity is per head_sha.",
        "request_validation" => "Creates a pending validation for the current head_sha of a PR (admin).",
        "claim_validation" => "Atomically claims the next pending validation (or resumes its own in running) and returns checkout/config (admin/validator).",
        "record_validation" => "Records validation and phase progress/results (admin/validator).",
        "list_validations" => "Lists the project's validations (filters pr_id/status).",
        "register_artifact" => "Registers an artifact (log, screenshot, report) linked to a ticket/PR/validation.",
        "list_artifacts" => "Lists the project's artifacts with ticket/pr/validation/kind filters.",
        "read_artifact" => "Reads the content of a registered artifact (text or base64) inside the configured artifacts directory.",
        "record_decision" => "Records a deterministic model/effort decision (admin).",
        "list_decisions" => "Lists model decisions recorded in the project.",
        "select_model" => "Runs the deterministic rule engine (alias/effort) and records the decision (admin/operator or a role for itself).",
        "request_review" => "Queues a review task for the current head_sha of an open PR (admin); idempotent while pending.",
        "claim_review" => "Reviewer atomically claims the next review task (or resumes its own) with a recorded model decision and full context.",
        "release_review" => "Reviewer returns a claimed task to the queue (pending) or ends it as failed (reviewer/admin).",
        "list_review_tasks" => "Lists the project's review queue tasks with pr_id/status filters.",
        "enqueue_merge" => "Queues an approved PR for the sequential merge queue only if the current merge gate passes (admin).",
        "list_merge_queue" => "Lists the project's merge queue with status/pr_id filters.",
        "process_merge_queue" => "Processes the merge queue sequentially, revalidating gate/head/head_sha for each entry (admin).",
        "list_files" => "PM (read-only): lists files in the project's repo.",
        "read_file" => "PM (read-only): reads a file from the project's repo.",
        "search_code" => "PM (read-only): searches text in the project's repo.",
        _ => "",
    }
}

fn model_override_schema() -> Value {
    json!({
        "type": "object",
        "required": ["alias"],
        "additionalProperties": false,
        "properties": {
            "alias": {"type": "string", "minLength": 1, "maxLength": 64},
            "effort": {"type": "string", "minLength": 1, "maxLength": 32},
            "ignore_budget": {
                "type": "boolean",
                "description": "Only prevents the rule engine from downgrading to the budget alias; the model-proxy remains authoritative and blocks aliases different from the budget alias with HTTP 402 budget_exhausted while the budget is exhausted."
            }
        }
    })
}

/// Manual model override policy (per role); the deterministic engine
/// applies this override before budget/availability rules. The
/// ignore_budget only controls local selection (prevents the rule engine
/// downgrade); the actual spending block is always enforced by the model-proxy.
pub fn model_policy_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "overrides": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "worker": model_override_schema(),
                    "reviewer": model_override_schema(),
                    "validator": model_override_schema(),
                    "pm": model_override_schema()
                }
            }
        }
    })
}

fn validation_phase_schema() -> Value {
    json!({
        "type": "object",
        "required": ["name", "kind", "cmd"],
        "additionalProperties": false,
        "properties": {
            "name": {"type": "string", "minLength": 1, "maxLength": 128},
            "kind": {"enum": ["build", "lua", "server", "visual", "smoke"]},
            "cmd": {
                "oneOf": [
                    {"type": "string", "minLength": 1, "maxLength": 8192},
                    {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 64,
                        "items": {"type": "string", "maxLength": 2048}
                    }
                ]
            },
            "cwd": {"type": "string", "minLength": 1, "maxLength": 512},
            "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 7200},
            "env": {
                "type": "object",
                "maxProperties": 32,
                "additionalProperties": {"type": "string", "maxLength": 4096}
            },
            "screenshots": {"type": "boolean"}
        }
    })
}

/// Deterministic validator configuration per project; phases are
/// executed in the declared order (build/lua/server/visual/smoke).
pub fn validation_config_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "required": {"type": "boolean"},
            "phases": {
                "type": "array",
                "maxItems": 20,
                "items": validation_phase_schema()
            }
        }
    })
}

fn profile_command_schema() -> Value {
    json!({
        "oneOf": [
            {"type": "string", "minLength": 1, "maxLength": 8192},
            {
                "type": "array",
                "minItems": 1,
                "maxItems": 64,
                "items": {"type": "string", "minLength": 1, "maxLength": 2048}
            }
        ]
    })
}

fn profile_tool_list_schema() -> Value {
    let mut known: Vec<String> = TOOL_NAMES.iter().map(|s| s.to_string()).collect();
    known.extend(PM_TOOL_NAMES.iter().map(|s| s.to_string()));
    json!({
        "type": "array",
        "maxItems": 128,
        "items": {"enum": known}
    })
}

fn database_env_schema() -> Value {
    json!({
        "type": "array",
        "maxItems": 16,
        "items": {
            "enum": [
                "WORKER_DB_HOST",
                "WORKER_DB_PORT",
                "WORKER_DB_NAME",
                "WORKER_DB_USER",
                "WORKER_DB_PASSWORD"
            ]
        }
    })
}

/// Versioned project profile body. Commands, validation phases, database
/// requirements, prompts and permission surfaces are only effective after an
/// operator approves the version and selects it for a project.
pub fn profile_schema() -> Value {
    json!({
        "type": "object",
        "required": ["display_name"],
        "additionalProperties": false,
        "properties": {
            "display_name": {"type": "string", "minLength": 1, "maxLength": 200},
            "prompts": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "worker": {"type": "string", "minLength": 1, "maxLength": 12000},
                    "reviewer": {"type": "string", "minLength": 1, "maxLength": 12000},
                    "pm": {"type": "string", "minLength": 1, "maxLength": 12000}
                }
            },
            "commands": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "build": profile_command_schema(),
                    "test": profile_command_schema(),
                    "lint": profile_command_schema(),
                    "smoke": profile_command_schema(),
                    "ci": profile_command_schema()
                }
            },
            "database": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "required": {"type": "boolean"},
                    "engine": {"type": "string", "maxLength": 64},
                    "env": database_env_schema()
                }
            },
            "validation": validation_config_schema(),
            "permissions": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "worker": profile_tool_list_schema(),
                    "reviewer": profile_tool_list_schema(),
                    "pm": profile_tool_list_schema(),
                    "validator": profile_tool_list_schema(),
                    "owner": profile_tool_list_schema()
                }
            }
        }
    })
}

fn profile_ref_schema() -> Value {
    json!({
        "type": "string",
        "pattern": PROJECT_PATTERN
    })
}

/// Strict JSON schema (additionalProperties: false) for each MCP tool.
pub fn schema_for(name: &str) -> Option<Value> {
    let schema = match name {
        "register_project" => json!({
            "type": "object",
            "required": ["project_id", "repo_path", "ci_config", "smoke_test_cmd", "required_approvals"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "repo_path": {"type": "string", "minLength": 1, "maxLength": 4096},
                "ci_config": {"type": "object"},
                "smoke_test_cmd": {"type": "string", "maxLength": 4096},
                "required_approvals": {"type": "integer", "minimum": 1, "maximum": 5},
                "ticket_ready_mode": {"enum": ["auto", "manual"]},
                "human_approval_required": {"type": "boolean"},
                "github_repo": {"type": "string", "maxLength": 200},
                "model_policy": model_policy_schema(),
                "validation_config": validation_config_schema(),
                "auto_merge": {"type": "boolean"}
            }
        }),
        "list_projects" => json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "status": {"enum": ["active", "archived"]}
            }
        }),
        "get_project" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN}
            }
        }),
        "archive_project" => json!({
            "type": "object",
            "required": ["project_id", "confirm_project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "confirm_project_id": {"type": "string", "pattern": PROJECT_PATTERN}
            }
        }),
        "update_project" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "repo_path": {"type": "string", "minLength": 1, "maxLength": 4096},
                "ci_config": {"type": "object"},
                "smoke_test_cmd": {"type": "string", "maxLength": 4096},
                "required_approvals": {"type": "integer", "minimum": 1, "maximum": 5},
                "ticket_ready_mode": {"enum": ["auto", "manual"]},
                "human_approval_required": {"type": "boolean"},
                "github_repo": {"type": "string", "maxLength": 200},
                "model_policy": model_policy_schema(),
                "validation_config": validation_config_schema(),
                "auto_merge": {"type": "boolean"},
                "refresh_stack": {"type": "boolean"}
            }
        }),
        "register_profile" => json!({
            "type": "object",
            "required": ["project_id", "profile_id", "version", "profile"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "profile_id": profile_ref_schema(),
                "version": {"type": "integer", "minimum": 1, "maximum": 100000},
                "profile": profile_schema()
            }
        }),
        "list_profiles" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "profile_id": profile_ref_schema(),
                "status": {"enum": ["pending", "approved", "archived"]}
            }
        }),
        "get_profile" => json!({
            "type": "object",
            "required": ["project_id", "profile_id", "version"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "profile_id": profile_ref_schema(),
                "version": {"type": "integer", "minimum": 1, "maximum": 100000}
            }
        }),
        "approve_profile" => json!({
            "type": "object",
            "required": ["project_id", "profile_id", "version"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "profile_id": profile_ref_schema(),
                "version": {"type": "integer", "minimum": 1, "maximum": 100000}
            }
        }),
        "select_project_profile" => json!({
            "type": "object",
            "required": ["project_id", "profile_id", "version"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "profile_id": profile_ref_schema(),
                "version": {"type": "integer", "minimum": 1, "maximum": 100000}
            }
        }),
        "archive_profile" => json!({
            "type": "object",
            "required": ["project_id", "profile_id", "version"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "profile_id": profile_ref_schema(),
                "version": {"type": "integer", "minimum": 1, "maximum": 100000}
            }
        }),
        "create_ticket" => json!({
            "type": "object",
            "required": ["project_id", "payload"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "request_id": {
                    "type": "string", "minLength": 8, "maxLength": 200,
                    "pattern": CLAIM_KEY_PATTERN
                },
                "payload": {
                    "type": "object",
                    "required": ["type", "title", "description", "acceptance_criteria", "depends_on"],
                    "additionalProperties": false,
                    "properties": {
                        "type": {"enum": ["feature", "refactor", "bugfix", "removal", "hardening"]},
                        "title": {"type": "string", "minLength": 1, "maxLength": 300},
                        "description": {"type": "string", "maxLength": 20000},
                        "target_files": {"type": "array", "items": {"type": "string"}, "maxItems": 100},
                        "contracts": {"type": "object"},
                        "acceptance_criteria": {
                            "type": "array",
                            "minItems": 1,
                            "items": {"type": "string"},
                            "maxItems": 100
                        },
                        "depends_on": {"type": "array", "items": {"type": "string"}, "maxItems": 100},
                        "status": {"enum": ["backlog", "ready"]},
                        "difficulty": {"enum": ["easy", "normal", "hard"]},
                        "priority": {"enum": ["low", "medium", "high", "urgent"]}
                    }
                }
            }
        }),
        "get_tickets" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "filter": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "status": {"type": "string"},
                        "assignee": {"type": "string"},
                        "id": {"type": "string"}
                    }
                }
            }
        }),
        "update_ticket" => json!({
            "type": "object",
            "required": ["project_id", "ticket_id", "changes"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "request_id": {
                    "type": "string", "minLength": 8, "maxLength": 200,
                    "pattern": CLAIM_KEY_PATTERN
                },
                "changes": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "type": {"enum": ["feature", "refactor", "bugfix", "removal", "hardening"]},
                        "title": {"type": "string", "minLength": 1, "maxLength": 300},
                        "description": {"type": "string", "maxLength": 20000},
                        "target_files": {"type": "array", "items": {"type": "string"}, "maxItems": 100},
                        "contracts": {"type": "object"},
                        "acceptance_criteria": {
                            "type": "array",
                            "minItems": 1,
                            "items": {"type": "string"},
                            "maxItems": 100
                        },
                        "depends_on": {"type": "array", "items": {"type": "string"}, "maxItems": 100},
                        "difficulty": {"enum": ["easy", "normal", "hard"]},
                        "priority": {"enum": ["low", "medium", "high", "urgent"]}
                    }
                }
            }
        }),
        "update_ticket_status" => json!({
            "type": "object",
            "required": ["project_id", "ticket_id", "status"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string"},
                "status": {"enum": ["backlog", "ready", "in_progress", "in_review", "changes_requested", "blocked", "done"]},
                "reason": {"type": "string", "maxLength": 4000},
                "request_id": {
                    "type": "string", "minLength": 8, "maxLength": 200,
                    "pattern": CLAIM_KEY_PATTERN
                }
            }
        }),
        "read_chat" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "since_id": {"type": "integer", "minimum": 0}
            }
        }),
        "post_chat" => json!({
            "type": "object",
            "required": ["project_id", "sender", "message"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "sender": {"type": "string", "maxLength": 128},
                "message": {"type": "string", "minLength": 1, "maxLength": 20000},
                "expected_run_id": {"type": "string", "minLength": 1, "maxLength": 128},
                "request_id": {
                    "type": "string", "minLength": 8, "maxLength": 200,
                    "pattern": CLAIM_KEY_PATTERN
                }
            }
        }),
        "open_pr" => json!({
            "type": "object",
            "required": ["project_id", "ticket_id", "branch", "title", "description"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string"},
                "branch": {"type": "string", "pattern": BRANCH_PATTERN},
                "expected_local_head": {"type": "string", "pattern": LOCAL_HEAD_PATTERN},
                "bolt_checkpoint": {"type": "boolean"},
                "expected_attempt": {"type": "integer", "minimum": 1},
                "expected_run_id": {"type": "string", "minLength": 1, "maxLength": 128},
                "title": {"type": "string", "maxLength": 300},
                "description": {"type": "string", "maxLength": 20000}
            }
        }),
        "list_prs" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "status": {"enum": ["open", "merged", "closed"]}
            }
        }),
        "get_pr_diff" => json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string"}
            }
        }),
        "wait_for_ci" => json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string"}
            }
        }),
        "review_pr" => json!({
            "type": "object",
            "required": ["project_id", "pr_id", "reviewer_id", "decision", "comments"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string"},
                "reviewer_id": {"type": "string"},
                "decision": {"enum": ["approve", "request_changes"]},
                "review_task_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "comments": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["file", "line", "issue"],
                        "additionalProperties": false,
                        "properties": {
                            "file": {"type": "string"},
                            "line": {"type": "integer", "minimum": 1},
                            "issue": {"type": "string", "minLength": 1}
                        }
                    },
                    "maxItems": 500
                }
            }
        }),
        "log_private_note" => json!({
            "type": "object",
            "required": ["project_id", "agent_id", "turn_phase", "note"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "agent_id": {"type": "string", "minLength": 1, "maxLength": 128},
                "turn_phase": {"type": "string", "minLength": 1, "maxLength": 128},
                "note": {"type": "string", "minLength": 2, "maxLength": 4000}
            }
        }),
        "list_files" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "path": {"type": "string", "maxLength": 4096},
                "limit": {"type": "integer", "minimum": 1, "maximum": 2000}
            }
        }),
        "read_file" => json!({
            "type": "object",
            "required": ["project_id", "path"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "path": {"type": "string", "minLength": 1, "maxLength": 4096}
            }
        }),
        "search_code" => json!({
            "type": "object",
            "required": ["project_id", "query"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "query": {"type": "string", "minLength": 1, "maxLength": 300},
                "path": {"type": "string", "maxLength": 4096},
                "limit": {"type": "integer", "minimum": 1, "maximum": 500}
            }
        }),
        "claim_ticket" => json!({
            "type": "object",
            "required": ["project_id"],
            "dependentRequired": {"expected_previous_attempt": ["ticket_id", "claim_key"]},
            "additionalProperties": false,
            "properties": {
                "expected_previous_attempt": {"type": "integer", "minimum": 1},
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "lease_seconds": {"type": "integer", "minimum": 30, "maximum": 3600},
                "durable_task_id": {"type": "string", "minLength": 1, "maxLength": 200},
                "claim_key": {"type": "string", "minLength": 8, "maxLength": 200, "pattern": CLAIM_KEY_PATTERN}
            }
        }),
        "renew_lease" => json!({
            "type": "object",
            "required": ["project_id", "ticket_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "lease_seconds": {"type": "integer", "minimum": 30, "maximum": 3600},
                "expected_attempt": {"type": "integer", "minimum": 1},
                "expected_run_id": {"type": "string", "minLength": 1, "maxLength": 128},
                "begin_bolt": {"type": "boolean"}
            }
        }),
        "release_lease" => json!({
            "type": "object",
            "required": ["project_id", "ticket_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "final_status": {"enum": ["completed", "failed"]},
                "expected_attempt": {"type": "integer", "minimum": 1},
                "expected_run_id": {"type": "string", "minLength": 1, "maxLength": 128},
                "request_id": {
                    "type": "string", "minLength": 8, "maxLength": 200,
                    "pattern": CLAIM_KEY_PATTERN
                },
                "note": {"type": "string", "maxLength": 4000}
            }
        }),
        "list_agent_runs" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string"},
                "status": {"enum": ["running", "completed", "failed", "abandoned"]}
            }
        }),
        "request_approval" => json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "minLength": 1}
            }
        }),
        "list_approvals" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "status": {"enum": ["pending", "approved", "rejected", "stale"]},
                "pr_id": {"type": "string"}
            }
        }),
        "decide_approval" => json!({
            "type": "object",
            "required": ["project_id", "approval_ids", "decision"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "approval_ids": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 100,
                    "items": {"type": "string", "minLength": 1, "maxLength": 64}
                },
                "decision": {"enum": ["approve", "reject"]},
                "note": {"type": "string", "maxLength": 4000}
            }
        }),
        "request_validation" => json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "minLength": 1}
            }
        }),
        "claim_validation" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "validation_id": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        }),
        "record_validation" => json!({
            "type": "object",
            "required": ["project_id", "validation_id", "status"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "validation_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "status": {"enum": ["pending", "running", "pass", "fail"]},
                "phases": {
                    "type": "array",
                    "maxItems": 50,
                    "items": {
                        "type": "object",
                        "required": ["name", "status"],
                        "additionalProperties": false,
                        "properties": {
                            "name": {"type": "string", "minLength": 1, "maxLength": 128},
                            "status": {"enum": ["pending", "running", "pass", "fail", "skip"]},
                            "summary": {"type": "string", "maxLength": 4000},
                            "artifacts": {
                                "type": "array",
                                "maxItems": 100,
                                "items": {"type": "string", "maxLength": 200}
                            }
                        }
                    }
                },
                "summary": {"type": "string", "maxLength": 8000}
            }
        }),
        "list_validations" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string"},
                "status": {"enum": ["pending", "running", "pass", "fail"]}
            }
        }),
        "register_artifact" => json!({
            "type": "object",
            "required": ["project_id", "ticket_id", "kind", "path"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "pr_id": {"type": "string", "maxLength": 64},
                "validation_id": {"type": "string", "maxLength": 64},
                "kind": {"type": "string", "minLength": 1, "maxLength": 64},
                "path": {"type": "string", "minLength": 1, "maxLength": 4096},
                "mime": {"type": "string", "maxLength": 128},
                "metadata": {"type": "object"}
            }
        }),
        "list_artifacts" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string"},
                "pr_id": {"type": "string"},
                "validation_id": {"type": "string"},
                "kind": {"type": "string"}
            }
        }),
        "read_artifact" => json!({
            "type": "object",
            "required": ["project_id", "artifact_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "artifact_id": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        }),
        "record_decision" => json!({
            "type": "object",
            "required": ["project_id", "role", "stage", "model_alias", "effort", "rule_applied"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string", "maxLength": 64},
                "agent_id": {"type": "string", "maxLength": 128},
                "role": {"type": "string", "minLength": 1, "maxLength": 64},
                "stage": {"type": "string", "minLength": 1, "maxLength": 64},
                "model_alias": {"type": "string", "minLength": 1, "maxLength": 128},
                "effort": {"type": "string", "minLength": 1, "maxLength": 32},
                "rule_applied": {"type": "string", "minLength": 1, "maxLength": 256},
                "context_policy": {"type": "string", "maxLength": 64},
                "fallback_alias": {"type": "string", "maxLength": 128},
                "details": {"type": "object"}
            }
        }),
        "list_decisions" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string"},
                "role": {"type": "string"},
                "stage": {"type": "string"}
            }
        }),
        "select_model" => json!({
            "type": "object",
            "required": ["project_id", "role"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "role": {"enum": ["worker", "reviewer", "validator", "pm"]},
                "stage": {"type": "string", "maxLength": 64},
                "ticket_id": {"type": "string", "maxLength": 64},
                "pr_id": {"type": "string", "maxLength": 64},
                "difficulty": {"enum": ["easy", "normal", "hard"]},
                "attempts": {"type": "integer", "minimum": 0, "maximum": 1000},
                "failures": {"type": "integer", "minimum": 0, "maximum": 1000},
                "diff_lines": {"type": "integer", "minimum": 0, "maximum": 100000000},
                "diff_files": {"type": "integer", "minimum": 0, "maximum": 1000000},
                "areas": {
                    "type": "array",
                    "maxItems": 50,
                    "items": {"type": "string", "minLength": 1, "maxLength": 64}
                },
                "visual_validation": {"type": "boolean"},
                "manual_override": {"type": "string", "minLength": 1, "maxLength": 160}
            }
        }),
        "request_review" => json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        }),
        "claim_review" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "review_task_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "lease_seconds": {"type": "integer", "minimum": 30, "maximum": 3600}
            }
        }),
        "release_review" => json!({
            "type": "object",
            "required": ["project_id", "review_task_id", "status"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "review_task_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "status": {"enum": ["pending", "failed"]},
                "reason": {"type": "string", "maxLength": 2000}
            }
        }),
        "list_review_tasks" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "maxLength": 64},
                "status": {"enum": ["pending", "claimed", "completed", "failed", "stale"]}
            }
        }),
        "enqueue_merge" => json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        }),
        "list_merge_queue" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "maxLength": 64},
                "status": {"enum": ["queued", "processing", "merged", "blocked", "stale", "cancelled"]}
            }
        }),
        "process_merge_queue" => json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000}
            }
        }),
        _ => return None,
    };
    Some(schema)
}

#[derive(Debug, Clone)]
pub struct ValidationError(pub String);

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ValidationError {}

fn pattern_matches(pattern: &str, value: &str) -> bool {
    match pattern {
        PROJECT_PATTERN => {
            let chars: Vec<char> = value.chars().collect();
            if chars.is_empty() || chars.len() > 63 {
                return false;
            }
            let first = chars[0];
            if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
                return false;
            }
            chars[1..]
                .iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        }
        CLAIM_KEY_PATTERN => {
            let size = value.len();
            (8..=200).contains(&size)
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c))
        }
        LOCAL_HEAD_PATTERN => {
            value.len() == 40
                && value
                    .bytes()
                    .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        }
        BRANCH_PATTERN => {
            let Some(rest) = value.strip_prefix("feat/") else {
                return false;
            };
            !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
        }
        _ => false,
    }
}

fn type_ok(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        _ => true,
    }
}

fn check_string_lengths(
    schema: &Map<String, Value>,
    value: &str,
    path: &str,
) -> Result<(), ValidationError> {
    let len = value.chars().count() as i64;
    if let Some(min) = schema.get("minLength").and_then(Value::as_i64) {
        if len < min {
            return Err(ValidationError(format!("{path}: minimum {min} characters")));
        }
    }
    if let Some(max) = schema.get("maxLength").and_then(Value::as_i64) {
        if len > max {
            return Err(ValidationError(format!("{path}: maximum {max} characters")));
        }
    }
    if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
        if !pattern_matches(pattern, value) {
            return Err(ValidationError(format!("{path}: invalid format")));
        }
    }
    Ok(())
}

fn check_number_bounds(
    schema: &Map<String, Value>,
    value: &Value,
    path: &str,
) -> Result<(), ValidationError> {
    let Some(num) = value.as_f64() else {
        return Ok(());
    };
    if let Some(min) = schema.get("minimum").and_then(Value::as_f64) {
        if num < min {
            return Err(ValidationError(format!("{path}: minimum {min}")));
        }
    }
    if let Some(max) = schema.get("maximum").and_then(Value::as_f64) {
        if num > max {
            return Err(ValidationError(format!("{path}: maximum {max}")));
        }
    }
    Ok(())
}

pub fn validate(schema: &Value, value: &Value, path: &str) -> Result<(), ValidationError> {
    let Some(schema_obj) = schema.as_object() else {
        return Ok(());
    };
    if let Some(expected_const) = schema_obj.get("const") {
        if value != expected_const {
            return Err(ValidationError(format!("{path}: must be {expected_const}")));
        }
    }
    if let Some(Value::Array(options)) = schema_obj.get("oneOf") {
        let matches = options
            .iter()
            .filter(|option| validate(option, value, path).is_ok())
            .count();
        if matches != 1 {
            return Err(ValidationError(format!(
                "{path}: must match exactly one allowed shape"
            )));
        }
    }
    if let Some(Value::Array(options)) = schema_obj.get("anyOf") {
        if !options
            .iter()
            .any(|option| validate(option, value, path).is_ok())
        {
            return Err(ValidationError(format!(
                "{path}: must match at least one allowed shape"
            )));
        }
    }
    if let Some(Value::Array(options)) = schema_obj.get("enum") {
        if !options.iter().any(|opt| opt == value) {
            return Err(ValidationError(format!(
                "{path}: value must be one of {}",
                serde_json::to_string(options).unwrap_or_default()
            )));
        }
    }
    if let Some(expected) = schema_obj.get("type").and_then(Value::as_str) {
        if !type_ok(value, expected) {
            return Err(ValidationError(format!("{path}: expected {expected}")));
        }
    }
    if let Some(text) = value.as_str() {
        check_string_lengths(schema_obj, text, path)?;
    }
    if value.is_number() {
        check_number_bounds(schema_obj, value, path)?;
    }
    if let Some(items) = value.as_array() {
        let len = items.len() as i64;
        if let Some(min) = schema_obj.get("minItems").and_then(Value::as_i64) {
            if len < min {
                return Err(ValidationError(format!("{path}: minimum {min} items")));
            }
        }
        if let Some(max) = schema_obj.get("maxItems").and_then(Value::as_i64) {
            if len > max {
                return Err(ValidationError(format!("{path}: maximum {max} items")));
            }
        }
        if let Some(item_schema) = schema_obj.get("items") {
            for (idx, item) in items.iter().enumerate() {
                validate(item_schema, item, &format!("{path}[{idx}]"))?;
            }
        }
    }
    if let Some(map) = value.as_object() {
        if let Some(min) = schema_obj.get("minProperties").and_then(Value::as_i64) {
            if (map.len() as i64) < min {
                return Err(ValidationError(format!("{path}: minimum {min} properties")));
            }
        }
        if let Some(max) = schema_obj.get("maxProperties").and_then(Value::as_i64) {
            if (map.len() as i64) > max {
                return Err(ValidationError(format!("{path}: maximum {max} properties")));
            }
        }
        let props = schema_obj.get("properties").and_then(Value::as_object);
        let dependencies = schema_obj
            .get("dependentRequired")
            .and_then(Value::as_object);
        let active = dependencies
            .into_iter()
            .flatten()
            .filter(|(key, _)| map.contains_key(*key))
            .map(|(_, fields)| fields);
        for required in schema_obj
            .get("required")
            .into_iter()
            .chain(active)
            .filter_map(Value::as_array)
        {
            for req in required {
                if let Some(key) = req.as_str() {
                    if !map.contains_key(key) {
                        return Err(ValidationError(format!(
                            "{path}: missing required field: {key}"
                        )));
                    }
                }
            }
        }
        if schema_obj.get("additionalProperties") == Some(&Value::Bool(false)) {
            let allowed: Vec<&String> = props.map(|p| p.keys().collect()).unwrap_or_default();
            let mut extra: Vec<&String> = map
                .keys()
                .filter(|key| !allowed.iter().any(|a| *a == *key))
                .collect();
            extra.sort();
            if !extra.is_empty() {
                let names = extra
                    .iter()
                    .map(|k| k.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(ValidationError(format!(
                    "{path}: disallowed fields: {names}"
                )));
            }
        }
        if let Some(extra_schema) = schema_obj
            .get("additionalProperties")
            .filter(|value| value.is_object())
        {
            let allowed: Vec<&String> = props.map(|p| p.keys().collect()).unwrap_or_default();
            let mut keys: Vec<&String> = map
                .keys()
                .filter(|key| !allowed.iter().any(|a| *a == *key))
                .collect();
            keys.sort();
            for key in keys {
                validate(extra_schema, &map[key], &format!("{path}.{key}"))?;
            }
        }
        if let Some(props) = props {
            for (key, sub) in props {
                if let Some(sub_value) = map.get(key) {
                    validate(sub, sub_value, &format!("{path}.{key}"))?;
                }
            }
        }
    }
    Ok(())
}

/// Validates a tool's arguments by name; returns None if the tool does not exist.
pub fn validate_tool(name: &str, arguments: &Value) -> Result<bool, ValidationError> {
    match schema_for(name) {
        Some(schema) => {
            validate(&schema, arguments, "$")?;
            Ok(true)
        }
        None => Ok(false),
    }
}
