use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::tools::listed_tools;
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

static ARTIFACTS_ENV_LOCK: Mutex<()> = Mutex::new(());

struct Fixture {
    service: OrchestratorService,
    tmp: PathBuf,
    admin: AuthContext,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

impl Fixture {
    fn new() -> Self {
        let tmp = std::env::temp_dir().join(format!(
            "orch-phase-u4c-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("orchestrator.db").to_string_lossy().to_string();
        let service = OrchestratorService::new(&db_path).unwrap();
        let admin_token = service.issue_admin_token().unwrap();
        let admin = service.authenticate(Some(&admin_token)).unwrap();
        Self {
            service,
            tmp,
            admin,
        }
    }

    fn register_project(&self, project_id: &str) {
        let repo = self.tmp.join(project_id);
        fs::create_dir_all(&repo).unwrap();
        self.service
            .call_tool(
                &self.admin,
                "register_project",
                &json!({
                    "project_id": project_id,
                    "repo_path": repo.to_string_lossy(),
                    "ci_config": {"cmd": "true"},
                    "smoke_test_cmd": "true",
                    "required_approvals": 1,
                    "human_approval_required": false
                }),
            )
            .expect("register_project");
    }

    fn token(&self, project_id: &str, worker_id: &str, agent_id: &str, role: &str) -> AuthContext {
        let token = self
            .service
            .issue_worker_token(project_id, worker_id, agent_id, role, "")
            .expect("issue token");
        self.service.authenticate(Some(&token)).expect("auth")
    }

    fn operator(&self) -> AuthContext {
        let (token, _) = self.service.issue_workspace_operator_token("ops").unwrap();
        self.service.authenticate(Some(&token)).unwrap()
    }

    fn call(&self, ctx: &AuthContext, tool: &str, args: &Value) -> Value {
        self.service.call_tool(ctx, tool, args).unwrap()
    }

    fn queue_review_and_validation(&self, project: &str) -> Value {
        self.register_project(project);
        let worker = self.token(project, "worker-1", "agent-1", "worker");
        let ticket = self.ticket(project, "ready");
        let mut args = json!({"project_id": project, "ticket_id": ticket});
        let claim = self.call(&worker, "claim_ticket", &args);
        args["branch"] = json!(format!("feat/{project}"));
        args["title"] = json!(project);
        args["description"] = json!("isolation");
        args["expected_attempt"] = claim["lease"]["attempt"].clone();
        args["expected_run_id"] = claim["run"]["run_id"].clone();
        let pr = self.call(&worker, "open_pr", &args);
        let id = pr["pr_id"].as_str().unwrap();
        let push = self
            .service
            .push_observed(
                &self.admin,
                project,
                id,
                "shared-head",
                &format!("diff for {project}"),
                false,
            )
            .unwrap();
        let validation = self.call(
            &self.admin,
            "request_validation",
            &json!({"project_id": project, "pr_id": id}),
        );
        json!({"ticket_id": ticket, "pr_id": id,
            "review_task_id": push["review_task"]["review_task_id"].as_str().unwrap(),
            "validation_id": validation["validation_id"].as_str().unwrap()})
    }

    fn ticket(&self, project_id: &str, status: &str) -> String {
        let ticket = self
            .service
            .call_tool(
                &self.admin,
                "create_ticket",
                &json!({
                    "project_id": project_id,
                    "payload": {
                        "type": "feature",
                        "title": "isolation",
                        "description": "desc",
                        "acceptance_criteria": ["works"],
                        "depends_on": [],
                        "status": "backlog"
                    }
                }),
            )
            .expect("create_ticket");
        let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();
        if status != "backlog" {
            self.service
                .call_tool(
                    &self.admin,
                    "update_ticket_status",
                    &json!({
                        "project_id": project_id,
                        "ticket_id": ticket_id,
                        "status": status
                    }),
                )
                .expect("update_ticket_status");
        }
        ticket_id
    }
}

#[test]
fn github_repo_is_validated_before_registration_and_update() {
    let f = Fixture::new();
    let mut args = json!({
        "project_id": "sample", "repo_path": f.tmp, "ci_config": {"cmd": "true"},
        "smoke_test_cmd": "true", "required_approvals": 1, "github_repo": "org/repo/issues"
    });
    let err = f.service.register_project(&args, &f.admin).unwrap_err();
    assert_eq!(err.code, "validation_error");
    args["github_repo"] = json!("org/sample.git");
    let created = f.service.register_project(&args, &f.admin).unwrap();
    assert_eq!(created["github_repo"], "org/sample");

    let update = |repo: &str| {
        f.service.update_project(
            &json!({"project_id": "sample", "github_repo": repo}),
            &f.admin,
        )
    };
    assert_eq!(
        update("other/sample.git").unwrap()["github_repo"],
        "other/sample"
    );
    assert_eq!(update("invalid").unwrap_err().code, "validation_error");
    assert_eq!(
        update("org/sample.git.git").unwrap_err().code,
        "validation_error"
    );
    let saved = f
        .service
        .get_project(&json!({"project_id": "sample"}), &f.admin)
        .unwrap();
    assert_eq!(saved["github_repo"], "other/sample");
    assert_eq!(update("").unwrap()["github_repo"], "");
}

#[test]
fn repo_path_can_be_updated_before_work_starts() {
    let f = Fixture::new();
    let repo_a = f.tmp.join("repo-a");
    let repo_b = f.tmp.join("repo-b");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    f.service
        .register_project(
            &json!({
                "project_id": "sample",
                "repo_path": repo_a.to_string_lossy(),
                "ci_config": {"cmd": "true"},
                "smoke_test_cmd": "true",
                "required_approvals": 1
            }),
            &f.admin,
        )
        .unwrap();
    let updated = f
        .service
        .update_project(
            &json!({"project_id": "sample", "repo_path": repo_b.to_string_lossy()}),
            &f.admin,
        )
        .unwrap();
    assert_eq!(updated["repo_path"], repo_b.to_string_lossy().as_ref());
    assert_eq!(
        f.service
            .update_project(
                &json!({"project_id": "sample", "repo_path": "   "}),
                &f.admin
            )
            .unwrap_err()
            .code,
        "validation_error"
    );
    f.ticket("sample", "ready");
    assert_eq!(
        f.service
            .update_project(
                &json!({"project_id": "sample", "repo_path": repo_a.to_string_lossy()}),
                &f.admin
            )
            .unwrap_err()
            .code,
        "invalid_state"
    );
    // Repeating the current path is a no-op metadata update, not a move.
    let same = f
        .service
        .update_project(
            &json!({"project_id": "sample", "repo_path": repo_b.to_string_lossy(), "smoke_test_cmd": "false"}),
            &f.admin,
        )
        .unwrap();
    assert_eq!(same["repo_path"], repo_b.to_string_lossy().as_ref());
    assert_eq!(same["smoke_test_cmd"], "false");
}

#[test]
fn linked_pr_keeps_its_project_repository() {
    let f = Fixture::new();
    f.register_project("alpha");
    let update = |repo: &str| {
        f.service
            .update_project(&json!({"project_id":"alpha", "github_repo":repo}), &f.admin)
    };
    update("org/sample").unwrap();
    let ticket = f.ticket("alpha", "backlog");
    f.service.db.with_tx(|conn| {
        conn.execute(
            "INSERT INTO prs(project_id, pr_id, ticket_id, author_agent_id, branch, base_branch, title, description, head_sha, diff_text, status, ci_status, merge_conflict, github_pr_number, created_at, updated_at) \
             VALUES('alpha','PR-1',?1,'worker','feat/test','main','title','desc','sha','diff','closed','pending',0,42,'now','now')",
            [ticket],
        ).map_err(orchestrator::db::db_err)?;
        Ok(())
    }).unwrap();
    update("ORG/sample.git").unwrap();
    for repo in ["other/sample", ""] {
        assert_eq!(update(repo).unwrap_err().code, "invalid_state");
    }
    assert_eq!(
        f.service
            .github_repo_for_sync("alpha", "org/sample")
            .unwrap()
            .to_lowercase(),
        "org/sample"
    );
}

#[test]
fn sync_repo_checks_active_project_binding_before_loading_the_app() {
    let f = Fixture::new();
    let sync = |repo: &str, direction: &str| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_orchestrator"))
            .env_clear()
            .arg("--db")
            .arg(f.tmp.join("orchestrator.db"))
            .args(["sync-repo", "--workspace-root"])
            .arg(f.tmp.join("workspace"))
            .args([
                "--project-id",
                "sample",
                "--github-repo",
                repo,
                "--direction",
                direction,
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let err: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        err["code"].clone()
    };
    assert_eq!(sync("org/sample", "pull"), "not_found");
    f.register_project("sample");
    assert_eq!(sync("org/sample", "pull"), "forbidden");
    f.service
        .update_project(
            &json!({"project_id": "sample", "github_repo": "org/sample"}),
            &f.admin,
        )
        .unwrap();
    for direction in ["pull", "push"] {
        assert_eq!(sync("other/sample", direction), "forbidden");
        assert_eq!(sync("org/other", direction), "forbidden");
        assert_eq!(sync("invalid", direction), "validation_error");
        assert_eq!(sync("Org/Sample.git", direction), "github_config");
    }
    f.service
        .archive_project(
            &json!({"project_id": "sample", "confirm_project_id": "sample"}),
            &f.admin,
        )
        .unwrap();
    assert_eq!(sync("org/sample", "push"), "invalid_state");
}

struct EnvGuard {
    key: &'static str,
    old: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: Option<&str>) -> Self {
        let old = std::env::var(key).ok();
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        Self { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

fn allowed_roles(role: &str, name: &str) -> bool {
    let admin_only = [
        "register_profile",
        "list_profiles",
        "get_profile",
        "approve_profile",
        "select_project_profile",
        "archive_profile",
        "request_review",
        "list_agent_runs",
        "request_approval",
        "request_validation",
        "record_decision",
        "enqueue_merge",
        "process_merge_queue",
    ];
    let lifecycle = ["register_project", "update_project", "archive_project"];
    let pm_only = ["update_ticket", "list_files", "read_file", "search_code"];
    let worker_only = ["open_pr", "claim_ticket", "renew_lease", "release_lease"];
    let reviewer_only = ["review_pr", "claim_review", "release_review"];
    let validator_only = ["claim_validation", "record_validation", "register_artifact"];
    match role {
        "admin" => true,
        "workspace_operator" => matches!(
            name,
            "list_projects"
                | "get_project"
                | "register_project"
                | "update_project"
                | "archive_project"
                | "get_tickets"
                | "update_ticket_status"
                | "read_chat"
                | "post_chat"
                | "list_prs"
                | "get_pr_diff"
                | "wait_for_ci"
                | "list_approvals"
                | "decide_approval"
                | "list_validations"
                | "list_review_tasks"
                | "list_merge_queue"
                | "list_artifacts"
                | "read_artifact"
                | "list_decisions"
        ),
        "owner" => matches!(
            name,
            "list_projects"
                | "get_project"
                | "get_tickets"
                | "update_ticket_status"
                | "read_chat"
                | "post_chat"
                | "list_prs"
                | "get_pr_diff"
                | "wait_for_ci"
                | "list_approvals"
                | "decide_approval"
                | "list_validations"
                | "list_review_tasks"
                | "list_merge_queue"
                | "list_artifacts"
                | "read_artifact"
                | "list_decisions"
        ),
        "pm" => matches!(
            name,
            "list_projects"
                | "create_ticket"
                | "get_tickets"
                | "update_ticket"
                | "update_ticket_status"
                | "read_chat"
                | "post_chat"
                | "list_prs"
                | "get_pr_diff"
                | "wait_for_ci"
                | "list_approvals"
                | "list_validations"
                | "list_review_tasks"
                | "list_merge_queue"
                | "list_artifacts"
                | "read_artifact"
                | "log_private_note"
                | "list_decisions"
                | "select_model"
                | "list_files"
                | "read_file"
                | "search_code"
        ),
        "worker" => {
            !admin_only.contains(&name)
                && !lifecycle.contains(&name)
                && !pm_only.contains(&name)
                && !reviewer_only.contains(&name)
                && !validator_only.contains(&name)
                && !matches!(name, "read_artifact" | "decide_approval")
        }
        "reviewer" => {
            !admin_only.contains(&name)
                && !lifecycle.contains(&name)
                && !pm_only.contains(&name)
                && !worker_only.contains(&name)
                && !validator_only.contains(&name)
                && !matches!(name, "read_artifact" | "decide_approval")
        }
        "validator" => {
            !admin_only.contains(&name)
                && !lifecycle.contains(&name)
                && !pm_only.contains(&name)
                && !worker_only.contains(&name)
                && !reviewer_only.contains(&name)
                && !matches!(name, "read_artifact" | "decide_approval")
        }
        _ => false,
    }
}

#[test]
fn role_tool_matrix_is_closed_before_schema_validation() {
    let f = Fixture::new();
    f.register_project("alpha");
    let operator = f.operator();
    let roles = [
        ("admin", f.admin.clone()),
        ("workspace_operator", operator),
        ("owner", f.token("alpha", "owner-1", "owner", "owner")),
        ("pm", f.token("alpha", "pm-1", "pm-agent", "pm")),
        ("worker", f.token("alpha", "w-1", "agent-w", "worker")),
        ("reviewer", f.token("alpha", "r-1", "agent-r", "reviewer")),
        ("validator", f.token("alpha", "v-1", "agent-v", "validator")),
    ];
    for (role, ctx) in roles {
        for spec in listed_tools("admin") {
            let name = spec.name;
            let args = if name == "list_projects" {
                json!({})
            } else {
                json!({"project_id": "alpha"})
            };
            let result = f.service.call_tool(&ctx, name, &args);
            if allowed_roles(role, name) {
                if let Err(err) = result {
                    // claim_ticket has a handler-level worker-only check that
                    // also rejects admin; all other role restrictions are
                    // enforced before schema validation.
                    let handler_worker_only = role == "admin" && name == "claim_ticket";
                    assert!(
                        err.code != "forbidden" || handler_worker_only,
                        "role {role} should reach schema validation for {name}, got {err:?}"
                    );
                }
            } else {
                let err =
                    result.expect_err(&format!("role {role} must be forbidden from tool {name}"));
                assert_eq!(
                    err.code, "forbidden",
                    "role {role} must be forbidden from tool {name}, got {err:?}"
                );
            }
        }
    }
}

#[test]
fn equal_ticket_and_run_ids_keep_leases_and_receipts_project_local() {
    let f = Fixture::new();
    f.register_project("alpha");
    f.register_project("beta");
    let alpha = f.token("alpha", "worker-1", "agent-1", "worker");
    let beta = f.token("beta", "worker-1", "agent-1", "worker");
    let ticket = f.ticket("alpha", "ready");
    assert_eq!(f.ticket("beta", "ready"), ticket);

    // Only the project distinguishes these claims, including on retry.
    let claim = |project: &str| {
        json!({
            "project_id": project, "ticket_id": ticket, "claim_key": "shared-claim",
            "durable_task_id": "shared-task", "lease_seconds": 300
        })
    };
    let a = f.call(&alpha, "claim_ticket", &claim("alpha"));
    let b = f.call(&beta, "claim_ticket", &claim("beta"));
    for (project, result) in [("alpha", &a), ("beta", &b)] {
        for field in ["ticket", "lease", "run"] {
            assert_eq!(result[field]["project_id"], project);
            assert_eq!(result[field]["ticket_id"], ticket);
        }
        assert_eq!(result["lease"]["durable_task_id"], "shared-task");
        assert_eq!(result["run"]["attempt"], 1);
    }
    let run = a["run"]["run_id"].as_str().unwrap();
    assert_eq!(b["run"]["run_id"], run);
    let renew = |project: &str| {
        json!({
            "project_id": project, "ticket_id": ticket, "expected_run_id": run,
            "expected_attempt": 1, "lease_seconds": 3600
        })
    };
    let release = |project: &str| {
        json!({
            "project_id": project, "ticket_id": ticket, "expected_run_id": run,
            "expected_attempt": 1, "request_id": "shared-release", "final_status": "failed"
        })
    };
    for (tool, args) in [
        ("claim_ticket", claim("beta")),
        ("renew_lease", renew("beta")),
        ("release_lease", release("beta")),
    ] {
        let err = f.service.call_tool(&alpha, tool, &args).unwrap_err();
        assert_eq!(err.code, "cross_project", "{tool}");
    }

    let renewed = f.call(&alpha, "renew_lease", &renew("alpha"));
    assert_eq!(renewed["project_id"], "alpha");
    assert_ne!(renewed["expires_at"], a["lease"]["expires_at"]);
    assert_eq!(f.call(&beta, "claim_ticket", &claim("beta")), b);
    let receipt = f.call(&alpha, "release_lease", &release("alpha"));
    assert_eq!(receipt["project_id"], "alpha");
    assert_eq!(receipt["runs_updated"], 1);
    assert_eq!(receipt["ticket_status"], "ready");
    assert_eq!(f.call(&beta, "claim_ticket", &claim("beta")), b);
    let renewed = f.call(&beta, "renew_lease", &renew("beta"));
    assert_eq!(renewed["project_id"], "beta");
    let other = f.call(&beta, "release_lease", &release("beta"));
    assert_eq!(other["project_id"], "beta");
    assert_eq!(other["runs_updated"], 1);
    assert_eq!(f.call(&alpha, "release_lease", &release("alpha")), receipt);
    assert_eq!(f.call(&beta, "release_lease", &release("beta")), other);
}

#[test]
fn equal_pr_ids_return_only_the_requested_projects_diff_for_each_role() {
    let f = Fixture::new();
    let ids = f.queue_review_and_validation("alpha");
    assert_eq!(ids, f.queue_review_and_validation("beta"));
    let args = |project: &str| json!({"project_id": project, "pr_id": ids["pr_id"]});
    for (local, foreign) in [("alpha", "beta"), ("beta", "alpha")] {
        for role in ["owner", "pm", "worker", "reviewer", "validator"] {
            let ctx = f.token(local, role, role, role);
            let diff = f.call(&ctx, "get_pr_diff", &args(local));
            assert_eq!(diff["project_id"], local, "{role}");
            assert_eq!(diff["diff"], format!("diff for {local}"), "{role}");
            let err = f
                .service
                .call_tool(&ctx, "get_pr_diff", &args(foreign))
                .unwrap_err();
            assert_eq!(err.code, "cross_project", "{role}");
        }
    }
}

#[test]
fn equal_review_and_validation_ids_keep_claims_and_results_project_local() {
    let f = Fixture::new();
    let ids = f.queue_review_and_validation("alpha");
    assert_eq!(ids, f.queue_review_and_validation("beta"));
    let reviewer = |project| f.token(project, "rev", "agent-rev", "reviewer");
    let validator = |project| f.token(project, "val", "agent-val", "validator");
    let review =
        |project: &str| json!({"project_id": project, "review_task_id": ids["review_task_id"]});
    let validation =
        |project: &str| json!({"project_id": project, "validation_id": ids["validation_id"]});
    let rev_a = reviewer("alpha");
    let val_a = validator("alpha");
    let rev_b = reviewer("beta");
    let val_b = validator("beta");
    let mut review_runs = Vec::new();
    for (project, rev, val) in [("alpha", &rev_a, &val_a), ("beta", &rev_b, &val_b)] {
        let check = f.call(val, "claim_validation", &validation(project));
        assert_eq!(check["resumed"], false);
        assert_eq!(check["validation"]["project_id"], project);
        assert_eq!(check["branch"], format!("feat/{project}"));
        assert_eq!(check["repo_path"].as_str(), f.tmp.join(project).to_str());
        let task = f.call(rev, "claim_review", &review(project));
        assert_eq!(task["resumed"], false);
        for field in ["ticket", "task", "pr"] {
            assert_eq!(task[field]["project_id"], project);
        }
        assert_eq!(task["diff"], format!("diff for {project}"));
        assert_eq!(task["validations"], json!([check["validation"]]));
        review_runs.push(task["task"]["run_id"].as_str().unwrap().to_owned());
    }
    assert_eq!(review_runs[0], review_runs[1]);
    let record = |project: &str| {
        json!({"project_id": project, "validation_id": ids["validation_id"],
        "status": "pass", "phases": [{"name": "build", "status": "pass"}]})
    };
    let approve = |project: &str| {
        json!({"project_id": project, "pr_id": ids["pr_id"],
        "review_task_id": ids["review_task_id"], "reviewer_id": "agent-rev", "decision": "approve", "comments": []})
    };
    for (ctx, tool, args) in [
        (&rev_a, "claim_review", review("beta")),
        (&val_a, "claim_validation", validation("beta")),
        (&rev_a, "review_pr", approve("beta")),
        (&val_a, "record_validation", record("beta")),
    ] {
        let err = f.service.call_tool(ctx, tool, &args).unwrap_err();
        assert_eq!(err.code, "cross_project", "{tool}");
    }
    assert_eq!(
        f.call(&val_a, "record_validation", &record("alpha"))["status"],
        "pass"
    );
    assert_eq!(
        f.call(&rev_a, "review_pr", &approve("alpha"))["decision"],
        "approve"
    );
    let check = f.call(&val_b, "claim_validation", &validation("beta"));
    assert_eq!(check["resumed"], true);
    assert_eq!(check["validation"]["status"], "running");
    let task = f.call(&rev_b, "claim_review", &review("beta"));
    assert_eq!(task["resumed"], true);
    assert_eq!(task["task"]["run_id"], review_runs[1]);
    assert_eq!(task["validations"], json!([check["validation"]]));

    // A resumable task alone does not establish that its run is still active.
    for (project, expected) in [("alpha", "completed"), ("beta", "running")] {
        let runs = f.call(
            &f.admin,
            "list_agent_runs",
            &json!({"project_id": project, "ticket_id": ids["ticket_id"]}),
        );
        let run = runs
            .as_array()
            .unwrap()
            .iter()
            .find(|run| run["run_id"] == review_runs[0])
            .unwrap();
        assert_eq!(run["project_id"], project);
        assert_eq!(run["role"], "reviewer");
        assert_eq!(run["status"], expected, "{project}");
    }
}

#[test]
fn review_and_pr_tools_enforce_role_and_project_scope() {
    let f = Fixture::new();
    f.register_project("alpha");
    f.register_project("beta");
    let worker = f.token("alpha", "w-1", "agent-w", "worker");
    let reviewer = f.token("alpha", "r-1", "agent-r", "reviewer");
    let validator = f.token("alpha", "v-1", "agent-v", "validator");
    let beta_worker = f.token("beta", "w-2", "agent-bw", "worker");
    let beta_reviewer = f.token("beta", "r-2", "agent-br", "reviewer");

    let ticket_id = f.ticket("alpha", "ready");
    let claim = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "alpha", "ticket_id": ticket_id}),
        )
        .unwrap();
    let pr_args = json!({
        "project_id": "alpha",
        "ticket_id": ticket_id,
        "branch": "feat/isolation",
        "title": "isolation",
        "description": "desc",
        "expected_attempt": claim["lease"]["attempt"],
        "expected_run_id": claim["run"]["run_id"]
    });
    for ctx in [&reviewer, &validator] {
        let err = f.service.call_tool(ctx, "open_pr", &pr_args).unwrap_err();
        assert_eq!(err.code, "forbidden");
    }
    let err = f
        .service
        .call_tool(&beta_worker, "open_pr", &pr_args)
        .unwrap_err();
    assert_eq!(err.code, "cross_project");
    let pr = f.service.call_tool(&worker, "open_pr", &pr_args).unwrap();
    let pr_id = pr["pr_id"].as_str().unwrap().to_string();
    f.service
        .push_observed(&f.admin, "alpha", &pr_id, "sha1", "diff", false)
        .unwrap();
    let review_args = json!({
        "project_id": "alpha",
        "pr_id": pr_id,
        "reviewer_id": "agent-w",
        "decision": "approve",
        "comments": []
    });
    for ctx in [&worker, &validator] {
        let err = f
            .service
            .call_tool(ctx, "review_pr", &review_args)
            .unwrap_err();
        assert_eq!(err.code, "forbidden");
    }
    let err = f
        .service
        .call_tool(&beta_reviewer, "review_pr", &review_args)
        .unwrap_err();
    assert_eq!(err.code, "cross_project");
    let wrong_reviewer = f
        .service
        .call_tool(
            &reviewer,
            "review_pr",
            &json!({
                "project_id": "alpha",
                "pr_id": pr_id,
                "reviewer_id": "agent-other",
                "decision": "approve",
                "comments": []
            }),
        )
        .unwrap_err();
    assert_eq!(wrong_reviewer.code, "forbidden");
    let review = f
        .service
        .call_tool(
            &reviewer,
            "review_pr",
            &json!({
                "project_id": "alpha",
                "pr_id": pr_id,
                "reviewer_id": "agent-r",
                "decision": "approve",
                "comments": []
            }),
        )
        .unwrap();
    assert_eq!(review["reviewer_id"], "agent-r");
}

#[test]
fn artifacts_are_confined_to_the_project_subdirectory() {
    let _lock = ARTIFACTS_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new();
    f.register_project("alpha");
    f.register_project("beta");
    let pm = f.token("alpha", "pm-1", "pm-agent", "pm");
    let beta_pm = f.token("beta", "pm-2", "pm-beta", "pm");
    let ticket_id = f.ticket("alpha", "backlog");
    let beta_ticket = f.ticket("beta", "backlog");

    let root = f.tmp.join("artifacts");
    let alpha_dir = root.join("alpha").join("VAL-0001");
    let beta_dir = root.join("beta").join("VAL-0001");
    fs::create_dir_all(&alpha_dir).unwrap();
    fs::create_dir_all(&beta_dir).unwrap();
    let alpha_file = alpha_dir.join("report.json");
    fs::write(&alpha_file, "{\"project\":\"alpha\"}\n").unwrap();
    let beta_file = beta_dir.join("secret.txt");
    fs::write(&beta_file, "beta secret\n").unwrap();

    let _guard = EnvGuard::set("ORCHESTRATOR_ARTIFACTS_ROOT", Some(&root.to_string_lossy()));
    let alpha_artifact = f
        .service
        .call_tool(
            &f.admin,
            "register_artifact",
            &json!({
                "project_id": "alpha",
                "ticket_id": ticket_id,
                "kind": "report",
                "path": alpha_file.to_string_lossy(),
                "mime": "application/json"
            }),
        )
        .unwrap();
    let alpha_read = f
        .service
        .call_tool(
            &pm,
            "read_artifact",
            &json!({"project_id": "alpha", "artifact_id": alpha_artifact["artifact_id"]}),
        )
        .unwrap();
    assert_eq!(alpha_read["encoding"], "utf8");

    // A relative path under alpha is also accepted.
    let relative = f
        .service
        .call_tool(
            &f.admin,
            "register_artifact",
            &json!({
                "project_id": "alpha",
                "ticket_id": ticket_id,
                "kind": "report",
                "path": "alpha/VAL-0001/report.json",
                "mime": "application/json"
            }),
        )
        .unwrap();
    assert!(f
        .service
        .call_tool(
            &pm,
            "read_artifact",
            &json!({"project_id": "alpha", "artifact_id": relative["artifact_id"]}),
        )
        .is_ok());

    // Registering another project's path in alpha metadata must not grant a read.
    let cross_artifact = f
        .service
        .call_tool(
            &f.admin,
            "register_artifact",
            &json!({
                "project_id": "alpha",
                "ticket_id": ticket_id,
                "kind": "log",
                "path": beta_file.to_string_lossy(),
                "mime": "text/plain"
            }),
        )
        .unwrap();
    let err = f
        .service
        .call_tool(
            &pm,
            "read_artifact",
            &json!({"project_id": "alpha", "artifact_id": cross_artifact["artifact_id"]}),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");

    // Beta's own metadata and project scope still work.
    let beta_artifact = f
        .service
        .call_tool(
            &f.admin,
            "register_artifact",
            &json!({
                "project_id": "beta",
                "ticket_id": beta_ticket,
                "kind": "log",
                "path": beta_file.to_string_lossy(),
                "mime": "text/plain"
            }),
        )
        .unwrap();
    let beta_read = f
        .service
        .call_tool(
            &beta_pm,
            "read_artifact",
            &json!({"project_id": "beta", "artifact_id": beta_artifact["artifact_id"]}),
        )
        .unwrap();
    assert_eq!(beta_read["content"], "beta secret\n");

    // A symlinked project directory is rejected fail-closed even when the
    // artifact path itself looks like it lives under that project.
    let symlink_target = f.tmp.join("artifacts-link-target");
    fs::create_dir_all(symlink_target.join("VAL-0002")).unwrap();
    fs::write(
        symlink_target.join("VAL-0002").join("secret.txt"),
        "another secret\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(&symlink_target, root.join("gamma")).unwrap();
    f.register_project("gamma");
    let gamma = f.token("gamma", "pm-3", "pm-gamma", "pm");
    let gamma_ticket = f.ticket("gamma", "backlog");
    let gamma_artifact = f
        .service
        .call_tool(
            &f.admin,
            "register_artifact",
            &json!({
                "project_id": "gamma",
                "ticket_id": gamma_ticket,
                "kind": "log",
                "path": root.join("gamma").join("VAL-0002").join("secret.txt").to_string_lossy(),
                "mime": "text/plain"
            }),
        )
        .unwrap();
    let err = f
        .service
        .call_tool(
            &gamma,
            "read_artifact",
            &json!({"project_id": "gamma", "artifact_id": gamma_artifact["artifact_id"]}),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
}
