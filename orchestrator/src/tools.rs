//! Declarative registry of MCP tool metadata.
//!
//! [`TOOL_SPECS`] is the single source for a tool's name, description,
//! listing and static access metadata. `tools/list`, the profile permission
//! schema and the static role/admin/read-only checks read from it. Input
//! schemas stay in [`crate::schemas::schema_for`], the handlers and their
//! per-tool domain checks stay in `call_tool`.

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
}

impl ToolSpec {
    /// Whether a call with a `project_id` requires an active project.
    pub fn requires_active_project(&self) -> bool {
        !self.read_only && !self.lifecycle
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
            assert!(
                crate::schemas::schema_for(spec.name).is_some(),
                "{} has no schema",
                spec.name
            );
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
            assert_eq!(
                spec.requires_active_project(),
                !spec.read_only && !spec.lifecycle
            );
        }
    }
}
