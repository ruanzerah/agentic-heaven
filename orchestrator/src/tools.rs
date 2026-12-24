//! Declarative registry of MCP tool metadata.
//!
//! [`TOOL_SPECS`] is the single source for a tool's name, description,
//! listing, input schema and static access metadata. `tools/list`, the
//! profile permission schema, argument validation and the static
//! role/admin/read-only checks read from it. The handlers and their
//! per-tool domain checks stay in `call_tool`.

use crate::schemas::{
    model_policy_schema, profile_ref_schema, profile_schema, validation_config_schema,
    BRANCH_PATTERN, CLAIM_KEY_PATTERN, LOCAL_HEAD_PATTERN, PROJECT_PATTERN,
};
use serde_json::{json, Value};

/// How a tool appears in the MCP `tools/list` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolListing {
    /// Listed for every role.
    All,
    /// Listed only for the `pm` role, after the shared tools.
    PmOnly,
}

impl ToolListing {
    fn visible_to(self, role: &str) -> bool {
        match self {
            Self::All => true,
            Self::PmOnly => role == "pm",
        }
    }
}

/// Static metadata of one MCP tool.
///
/// Role checks keep their order and their separate errors in `call_tool`;
/// each field feeds exactly one of them.
#[derive(Debug)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub listing: ToolListing,
    /// The handler is restricted to operator/admin.
    pub admin_only: bool,
    /// Only reads project data, so it stays available on archived projects.
    pub read_only: bool,
    /// Project lifecycle tool of the workspace operator. It skips the
    /// project-active gate and is the one static check evaluated before the
    /// `workspace_operator` role is treated as `owner`.
    pub lifecycle: bool,
    /// Roles with a closed tool surface (`pm`, `workspace_operator`, `owner`)
    /// that list this tool. Roles without a closed surface are not affected.
    pub closed_surface: &'static [&'static str],
    /// The only non-admin roles allowed to call the tool, compared after
    /// `workspace_operator` is treated as `owner`. Empty means no restriction.
    pub exclusive_roles: &'static [&'static str],
    /// Builds the strict input schema of the tool's arguments, as listed in
    /// `tools/list` and enforced by [`crate::schemas::validate_tool`].
    input_schema: fn() -> Value,
}

impl ToolSpec {
    /// Whether a call with a `project_id` requires an active project.
    pub fn requires_active_project(&self) -> bool {
        !self.read_only && !self.lifecycle
    }

    /// The tool's input schema.
    pub fn input_schema(&self) -> Value {
        (self.input_schema)()
    }
}

/// Every tool, in `tools/list` order.
pub static TOOL_SPECS: &[ToolSpec] = &[
    ToolSpec {
        name: "register_project",
        description: "Registers a multi-tenant project in the global workspace (admin).",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: true,
        closed_surface: &["workspace_operator"],
        exclusive_roles: &[],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "list_projects",
        description: "Lists projects visible to the token (admin/workspace operator: all, optionally filtered by status; worker: its own).",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "status": {"enum": ["active", "archived"]}
            }
        }),
    },
    ToolSpec {
        name: "get_project",
        description: "Returns one project by project_id (admin/workspace operator, or its own project token).",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN}
            }
        }),
    },
    ToolSpec {
        name: "update_project",
        description: "Updates active project configuration (admin/workspace operator): ready mode, human approval, CI, GitHub repo; refresh_stack rescans the repository stack manifest.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: true,
        closed_surface: &["workspace_operator"],
        exclusive_roles: &[],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "archive_project",
        description: "Archives an active project by project_id after confirming project_id (admin/workspace operator). Archived projects are read-only.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: true,
        closed_surface: &["workspace_operator"],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "confirm_project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "confirm_project_id": {"type": "string", "pattern": PROJECT_PATTERN}
            }
        }),
    },
    ToolSpec {
        name: "register_profile",
        description: "Registers a versioned project profile as pending approval (admin).",
        listing: ToolListing::All,
        admin_only: true,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "list_profiles",
        description: "Lists versioned project profiles with status/profile filters (admin).",
        listing: ToolListing::All,
        admin_only: true,
        read_only: true,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "profile_id": profile_ref_schema(),
                "status": {"enum": ["pending", "approved", "archived"]}
            }
        }),
    },
    ToolSpec {
        name: "get_profile",
        description: "Returns a versioned project profile (admin).",
        listing: ToolListing::All,
        admin_only: true,
        read_only: true,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "profile_id", "version"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "profile_id": profile_ref_schema(),
                "version": {"type": "integer", "minimum": 1, "maximum": 100000}
            }
        }),
    },
    ToolSpec {
        name: "approve_profile",
        description: "Approves a pending versioned project profile for operator use (admin).",
        listing: ToolListing::All,
        admin_only: true,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "profile_id", "version"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "profile_id": profile_ref_schema(),
                "version": {"type": "integer", "minimum": 1, "maximum": 100000}
            }
        }),
    },
    ToolSpec {
        name: "select_project_profile",
        description: "Selects an approved profile version as the project's effective profile snapshot (admin).",
        listing: ToolListing::All,
        admin_only: true,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "profile_id", "version"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "profile_id": profile_ref_schema(),
                "version": {"type": "integer", "minimum": 1, "maximum": 100000}
            }
        }),
    },
    ToolSpec {
        name: "archive_profile",
        description: "Archives a profile version so it can no longer be approved or selected (admin).",
        listing: ToolListing::All,
        admin_only: true,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "profile_id", "version"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "profile_id": profile_ref_schema(),
                "version": {"type": "integer", "minimum": 1, "maximum": 100000}
            }
        }),
    },
    ToolSpec {
        name: "create_ticket",
        description: "Creates a structured ticket; ready status requires auto mode (PM) or admin.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &["pm"],
        exclusive_roles: &[],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "get_tickets",
        description: "Lists the project's tickets with an optional filter.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "update_ticket",
        description: "Edits the content of a ticket not yet started (backlog/ready/blocked; admin or PM).",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &["pm"],
        exclusive_roles: &["pm"],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "update_ticket_status",
        description: "Applies a validated state transition; backlog->ready requires admin or PM in auto mode.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "read_chat",
        description: "Reads messages from the project channel since since_id.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "since_id": {"type": "integer", "minimum": 0}
            }
        }),
    },
    ToolSpec {
        name: "post_chat",
        description: "Posts a message to the project channel.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "open_pr",
        description: "Opens an internal PR linked to a ticket and triggers pending CI.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &["worker"],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "list_prs",
        description: "Lists the project's PRs filtered by status.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "status": {"enum": ["open", "merged", "closed"]}
            }
        }),
    },
    ToolSpec {
        name: "get_pr_diff",
        description: "Returns the PR diff against main.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string"}
            }
        }),
    },
    ToolSpec {
        name: "wait_for_ci",
        description: "Returns the CI status/logs for the current head_sha.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string"}
            }
        }),
    },
    ToolSpec {
        name: "review_pr",
        description: "Records approve/request_changes; the author cannot review their own PR.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &["reviewer"],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "log_private_note",
        description: "Records a private write-only note for operator auditing.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &["pm"],
        exclusive_roles: &[],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "claim_ticket",
        description: "Worker atomically claims an eligible ticket and creates a lease + durable run.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &["worker"],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "renew_lease",
        description: "Worker renews the lease for the ticket it owns.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &["worker"],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "release_lease",
        description: "Worker ends the lease/run (completed/failed); failure returns the ticket to ready.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &["worker"],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "list_agent_runs",
        description: "Lists the project's durable runs (admin), with optional filtering by ticket/status.",
        listing: ToolListing::All,
        admin_only: true,
        read_only: true,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "ticket_id": {"type": "string"},
                "status": {"enum": ["running", "completed", "failed", "abandoned"]}
            }
        }),
    },
    ToolSpec {
        name: "request_approval",
        description: "Queues a human approval request for the current head_sha of a PR (admin).",
        listing: ToolListing::All,
        admin_only: true,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "minLength": 1}
            }
        }),
    },
    ToolSpec {
        name: "list_approvals",
        description: "Lists the project's approval queue (filters status/pr_id).",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "status": {"enum": ["pending", "approved", "rejected", "stale"]},
                "pr_id": {"type": "string"}
            }
        }),
    },
    ToolSpec {
        name: "decide_approval",
        description: "Operator approves/rejects pending requests in batches; validity is per head_sha.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &["workspace_operator", "owner"],
        exclusive_roles: &["owner"],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "request_validation",
        description: "Creates a pending validation for the current head_sha of a PR (admin).",
        listing: ToolListing::All,
        admin_only: true,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "minLength": 1}
            }
        }),
    },
    ToolSpec {
        name: "claim_validation",
        description: "Atomically claims the next pending validation (or resumes its own in running) and returns checkout/config (admin/validator).",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &["validator"],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "validation_id": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        }),
    },
    ToolSpec {
        name: "record_validation",
        description: "Records validation and phase progress/results (admin/validator).",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &["validator"],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "list_validations",
        description: "Lists the project's validations (filters pr_id/status).",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string"},
                "status": {"enum": ["pending", "running", "pass", "fail"]}
            }
        }),
    },
    ToolSpec {
        name: "register_artifact",
        description: "Registers an artifact (log, screenshot, report) linked to a ticket/PR/validation.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &["validator"],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "list_artifacts",
        description: "Lists the project's artifacts with ticket/pr/validation/kind filters.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "read_artifact",
        description: "Reads the content of a registered artifact (text or base64) inside the configured artifacts directory.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &["pm", "owner"],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "artifact_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "artifact_id": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        }),
    },
    ToolSpec {
        name: "record_decision",
        description: "Records a deterministic model/effort decision (admin).",
        listing: ToolListing::All,
        admin_only: true,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "list_decisions",
        description: "Lists model decisions recorded in the project.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "select_model",
        description: "Runs the deterministic rule engine (alias/effort) and records the decision (admin/operator or a role for itself).",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &["pm"],
        exclusive_roles: &[],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "request_review",
        description: "Queues a review task for the current head_sha of an open PR (admin); idempotent while pending.",
        listing: ToolListing::All,
        admin_only: true,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        }),
    },
    ToolSpec {
        name: "claim_review",
        description: "Reviewer atomically claims the next review task (or resumes its own) with a recorded model decision and full context.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &["reviewer"],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "review_task_id": {"type": "string", "minLength": 1, "maxLength": 64},
                "lease_seconds": {"type": "integer", "minimum": 30, "maximum": 3600}
            }
        }),
    },
    ToolSpec {
        name: "release_review",
        description: "Reviewer returns a claimed task to the queue (pending) or ends it as failed (reviewer/admin).",
        listing: ToolListing::All,
        admin_only: false,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &["reviewer"],
        input_schema: || json!({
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
    },
    ToolSpec {
        name: "list_review_tasks",
        description: "Lists the project's review queue tasks with pr_id/status filters.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "maxLength": 64},
                "status": {"enum": ["pending", "claimed", "completed", "failed", "stale"]}
            }
        }),
    },
    ToolSpec {
        name: "enqueue_merge",
        description: "Queues an approved PR for the sequential merge queue only if the current merge gate passes (admin).",
        listing: ToolListing::All,
        admin_only: true,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "pr_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "minLength": 1, "maxLength": 64}
            }
        }),
    },
    ToolSpec {
        name: "list_merge_queue",
        description: "Lists the project's merge queue with status/pr_id filters.",
        listing: ToolListing::All,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm", "workspace_operator", "owner"],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "pr_id": {"type": "string", "maxLength": 64},
                "status": {"enum": ["queued", "processing", "merged", "blocked", "stale", "cancelled"]}
            }
        }),
    },
    ToolSpec {
        name: "process_merge_queue",
        description: "Processes the merge queue sequentially, revalidating gate/head/head_sha for each entry (admin).",
        listing: ToolListing::All,
        admin_only: true,
        read_only: false,
        lifecycle: false,
        closed_surface: &[],
        exclusive_roles: &[],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000}
            }
        }),
    },
    ToolSpec {
        name: "list_files",
        description: "PM (read-only): lists files in the project's repo.",
        listing: ToolListing::PmOnly,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm"],
        exclusive_roles: &["pm"],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "path": {"type": "string", "maxLength": 4096},
                "limit": {"type": "integer", "minimum": 1, "maximum": 2000}
            }
        }),
    },
    ToolSpec {
        name: "read_file",
        description: "PM (read-only): reads a file from the project's repo.",
        listing: ToolListing::PmOnly,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm"],
        exclusive_roles: &["pm"],
        input_schema: || json!({
            "type": "object",
            "required": ["project_id", "path"],
            "additionalProperties": false,
            "properties": {
                "project_id": {"type": "string", "pattern": PROJECT_PATTERN},
                "path": {"type": "string", "minLength": 1, "maxLength": 4096}
            }
        }),
    },
    ToolSpec {
        name: "search_code",
        description: "PM (read-only): searches text in the project's repo.",
        listing: ToolListing::PmOnly,
        admin_only: false,
        read_only: true,
        lifecycle: false,
        closed_surface: &["pm"],
        exclusive_roles: &["pm"],
        input_schema: || json!({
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
    },

];

/// Looks a tool up by its MCP name.
pub fn tool_spec(name: &str) -> Option<&'static ToolSpec> {
    TOOL_SPECS.iter().find(|spec| spec.name == name)
}

/// Tools listed for a role, in `tools/list` order.
pub fn listed_tools<'a>(role: &'a str) -> impl Iterator<Item = &'static ToolSpec> + 'a {
    TOOL_SPECS
        .iter()
        .filter(move |spec| spec.listing.visible_to(role))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLES: [&str; 7] = [
        "admin",
        "workspace_operator",
        "owner",
        "pm",
        "worker",
        "reviewer",
        "validator",
    ];

    #[test]
    fn registry_names_are_unique_and_complete() {
        let mut names: Vec<&str> = TOOL_SPECS.iter().map(|spec| spec.name).collect();
        assert_eq!(names.len(), 50);
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), TOOL_SPECS.len());
        for spec in TOOL_SPECS {
            assert!(tool_spec(spec.name).is_some());
            assert!(!spec.description.is_empty(), "{}", spec.name);
        }
    }

    #[test]
    fn unknown_tools_have_no_spec() {
        for name in ["read_private_notes", "", "list_files "] {
            assert!(tool_spec(name).is_none(), "{name:?}");
        }
    }

    #[test]
    fn listing_is_shared_plus_pm_only_for_pm() {
        for role in ROLES {
            let listed: Vec<&str> = listed_tools(role).map(|spec| spec.name).collect();
            let expected: Vec<&str> = TOOL_SPECS
                .iter()
                .filter(|spec| spec.listing == ToolListing::All || role == "pm")
                .map(|spec| spec.name)
                .collect();
            assert_eq!(listed, expected, "{role}");
            assert_eq!(listed.contains(&"list_files"), role == "pm");
        }
    }

    #[test]
    fn role_metadata_matches_role_strings() {
        for spec in TOOL_SPECS {
            for role in spec.closed_surface {
                assert!(
                    matches!(*role, "pm" | "owner" | "workspace_operator"),
                    "{} closes the surface of unexpected role {role}",
                    spec.name
                );
            }
            for role in spec.exclusive_roles {
                assert!(
                    ROLES.contains(role) && *role != "admin",
                    "{} lists unexpected exclusive role {role}",
                    spec.name
                );
            }
            if spec.lifecycle {
                assert!(!spec.read_only, "{}", spec.name);
            }
        }
    }
}
