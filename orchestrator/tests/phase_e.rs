use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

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
            "orch-phase-e-{}-{}",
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

    fn register_project(&self, project_id: &str, extra: Value) -> Value {
        let repo = self.tmp.join(project_id);
        fs::create_dir_all(&repo).unwrap();
        let mut args = json!({
            "project_id": project_id,
            "repo_path": repo.to_string_lossy(),
            "ci_config": {"cmd": "true"},
            "smoke_test_cmd": "true",
            "required_approvals": 1
        });
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        self.service
            .call_tool(&self.admin, "register_project", &args)
            .expect("register_project")
    }

    fn token(&self, project_id: &str, worker_id: &str, agent_id: &str, role: &str) -> AuthContext {
        let token = self
            .service
            .issue_worker_token(project_id, worker_id, agent_id, role, "")
            .expect("issue token");
        self.service.authenticate(Some(&token)).expect("auth")
    }

    fn ticket(&self, project_id: &str, title: &str) -> Value {
        self.service
            .call_tool(
                &self.admin,
                "create_ticket",
                &json!({
                    "project_id": project_id,
                    "payload": {
                        "type": "feature",
                        "title": title,
                        "description": "desc",
                        "acceptance_criteria": ["works"],
                        "depends_on": [],
                        "status": "ready"
                    }
                }),
            )
            .expect("create_ticket")
    }
}

fn git_in(repo: &PathBuf, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_project(repo: &PathBuf) {
    fs::create_dir_all(repo).unwrap();
    git_in(repo, &["init", "-b", "main"]);
    git_in(repo, &["config", "user.name", "Test"]);
    git_in(repo, &["config", "user.email", "test@example.com"]);
    fs::write(repo.join("app.txt"), "v1\n").unwrap();
    git_in(repo, &["add", "."]);
    git_in(repo, &["commit", "-m", "init"]);
}

#[test]
fn project_validation_config_is_strict_and_persisted() {
    let f = Fixture::new();
    let config = json!({
        "required": true,
        "phases": [
            {"name": "build", "kind": "build", "cmd": "make build"},
            {"name": "lua", "kind": "lua", "cmd": ["lua5.1", "tests/rookgaard.lua"], "timeout_secs": 60},
            {
                "name": "visual",
                "kind": "visual",
                "cmd": "bash tests/visual.sh",
                "env": {"HD": "1"},
                "screenshots": true
            },
            {"name": "smoke", "kind": "smoke", "cmd": "true"}
        ]
    });
    let project = f.register_project("proj", json!({"validation_config": config}));
    assert_eq!(project["validation_config"], config);
    let listed = f
        .service
        .call_tool(&f.admin, "list_projects", &json!({}))
        .unwrap();
    assert_eq!(listed[0]["validation_config"], config);

    // Kind outside the enum is rejected by the strict schema.
    let err = f
        .service
        .call_tool(
            &f.admin,
            "register_project",
            &json!({
                "project_id": "badproj",
                "repo_path": f.tmp.join("badproj").to_string_lossy(),
                "ci_config": {"cmd": "true"},
                "smoke_test_cmd": "true",
                "required_approvals": 1,
                "validation_config": {"phases": [{"name": "x", "kind": "bogus", "cmd": "true"}]}
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");

    let updated = f
        .service
        .call_tool(
            &f.admin,
            "update_project",
            &json!({"project_id": "proj", "validation_config": {"required": false}}),
        )
        .unwrap();
    assert_eq!(updated["validation_config"]["required"], false);
}

#[test]
fn claim_validation_is_atomic_resumable_and_scoped() {
    let f = Fixture::new();
    f.register_project(
        "proj",
        json!({
            "ticket_ready_mode": "auto",
            "human_approval_required": false,
            "validation_config": {
                "phases": [{"name": "build", "kind": "build", "cmd": "true"}]
            }
        }),
    );
    let worker = f.token("proj", "w-1", "agent-w", "worker");
    let validator = f.token("proj", "val-1", "agent-val", "validator");
    let validator2 = f.token("proj", "val-2", "agent-val-2", "validator");

    let t1 = f.ticket("proj", "one");
    let claim = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    let pr = f
        .service
        .call_tool(
            &worker,
            "open_pr",
            &json!({
                "project_id": "proj",
                "ticket_id": t1["ticket_id"],
                "branch": "feat/t1",
                "title": "PR",
                "description": "d",
                "expected_attempt": claim["lease"]["attempt"],
                "expected_run_id": claim["run"]["run_id"]
            }),
        )
        .unwrap();
    let pr_id = pr["pr_id"].as_str().unwrap();
    f.service
        .push_observed(&f.admin, "proj", pr_id, "sha1", "diff", false)
        .unwrap();
    let val = f
        .service
        .call_tool(
            &f.admin,
            "request_validation",
            &json!({"project_id": "proj", "pr_id": pr_id}),
        )
        .unwrap();
    let val_id = val["validation_id"].as_str().unwrap();

    // Worker cannot claim.
    let err = f
        .service
        .call_tool(&worker, "claim_validation", &json!({"project_id": "proj"}))
        .unwrap_err();
    assert_eq!(err.code, "forbidden");

    let claimed = f
        .service
        .call_tool(
            &validator,
            "claim_validation",
            &json!({"project_id": "proj"}),
        )
        .unwrap();
    assert_eq!(claimed["claimed"], true);
    assert_eq!(claimed["resumed"], false);
    assert_eq!(claimed["validation"]["validation_id"], val_id);
    assert_eq!(claimed["validation"]["status"], "running");
    assert_eq!(claimed["validation"]["claimed_by"], "agent-val");
    assert_eq!(claimed["validation"]["head_sha"], "sha1");
    assert_eq!(claimed["branch"], "feat/t1");
    assert_eq!(claimed["validation_config"]["phases"][0]["kind"], "build");
    assert!(claimed["repo_path"].as_str().unwrap().ends_with("/proj"));

    // Same agent resumes its own running validation; another does not.
    let resumed = f
        .service
        .call_tool(
            &validator,
            "claim_validation",
            &json!({"project_id": "proj", "validation_id": val_id}),
        )
        .unwrap();
    assert_eq!(resumed["claimed"], true);
    assert_eq!(resumed["resumed"], true);
    let other = f
        .service
        .call_tool(
            &validator2,
            "claim_validation",
            &json!({"project_id": "proj"}),
        )
        .unwrap();
    assert_eq!(other["claimed"], false);
    let err = f
        .service
        .call_tool(
            &validator2,
            "claim_validation",
            &json!({"project_id": "proj", "validation_id": val_id}),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");

    // Finishes, and the next claim does not return the completed validation.
    let finished = f
        .service
        .call_tool(
            &validator,
            "record_validation",
            &json!({
                "project_id": "proj",
                "validation_id": val_id,
                "status": "pass",
                "phases": [{"name": "build", "status": "pass"}]
            }),
        )
        .unwrap();
    assert_eq!(finished["status"], "pass");
    assert!(finished["finished_at"].is_string());
    let empty = f
        .service
        .call_tool(
            &validator,
            "claim_validation",
            &json!({"project_id": "proj"}),
        )
        .unwrap();
    assert_eq!(empty["claimed"], false);
    assert!(empty["validation"].is_null());

    // Another project with the same token does not cross over.
    f.register_project("other", json!({}));
    let err = f
        .service
        .call_tool(
            &validator,
            "claim_validation",
            &json!({"project_id": "other"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "cross_project");
}

#[test]
fn merge_gate_enforces_validation_when_required_or_requested() {
    let f = Fixture::new();
    f.register_project(
        "proj",
        json!({
            "ticket_ready_mode": "auto",
            "human_approval_required": false,
            "validation_config": {"required": true}
        }),
    );
    let repo = f.tmp.join("proj");
    init_git_project(&repo);
    git_in(&repo, &["checkout", "-b", "feat/t1"]);
    fs::write(repo.join("app.txt"), "v2\n").unwrap();
    git_in(&repo, &["commit", "-am", "feat"]);
    let feat_sha = git_in(&repo, &["rev-parse", "HEAD"]);
    git_in(&repo, &["checkout", "main"]);

    let worker = f.token("proj", "w-1", "agent-w", "worker");
    let reviewer = f.token("proj", "r-1", "agent-rev", "reviewer");
    let validator = f.token("proj", "val-1", "agent-val", "validator");

    let t1 = f.ticket("proj", "with validation");
    let claim = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    let pr = f
        .service
        .call_tool(
            &worker,
            "open_pr",
            &json!({
                "project_id": "proj",
                "ticket_id": t1["ticket_id"],
                "branch": "feat/t1",
                "title": "PR",
                "description": "d",
                "expected_attempt": claim["lease"]["attempt"],
                "expected_run_id": claim["run"]["run_id"]
            }),
        )
        .unwrap();
    let pr_id = pr["pr_id"].as_str().unwrap().to_string();
    let push = f
        .service
        .push_observed(&f.admin, "proj", &pr_id, &feat_sha, "diff", false)
        .unwrap();
    f.service
        .complete_ci(
            &f.admin,
            "proj",
            push["ci_id"].as_str().unwrap(),
            "pass",
            "ok",
        )
        .unwrap();
    f.service
        .call_tool(
            &reviewer,
            "review_pr",
            &json!({
                "project_id": "proj",
                "pr_id": pr_id,
                "reviewer_id": "agent-rev",
                "decision": "approve",
                "comments": []
            }),
        )
        .unwrap();

    // No validation and required=true: blocks.
    let err = f
        .service
        .merge_pr_git(&f.admin, "proj", &pr_id)
        .unwrap_err();
    assert_eq!(err.code, "validation_required");

    // Pending/running validation blocks.
    let val1 = f
        .service
        .call_tool(
            &f.admin,
            "request_validation",
            &json!({"project_id": "proj", "pr_id": pr_id}),
        )
        .unwrap();
    let val1_id = val1["validation_id"].as_str().unwrap();
    let err = f
        .service
        .merge_pr_git(&f.admin, "proj", &pr_id)
        .unwrap_err();
    assert_eq!(err.code, "validation_pending");
    f.service
        .call_tool(
            &validator,
            "claim_validation",
            &json!({"project_id": "proj"}),
        )
        .unwrap();
    let err = f
        .service
        .merge_pr_git(&f.admin, "proj", &pr_id)
        .unwrap_err();
    assert_eq!(err.code, "validation_pending");

    // Fail blocks; a new passing validation allows the merge.
    f.service
        .call_tool(
            &validator,
            "record_validation",
            &json!({
                "project_id": "proj",
                "validation_id": val1_id,
                "status": "fail",
                "summary": "build failed",
                "phases": [{"name": "build", "status": "fail"}]
            }),
        )
        .unwrap();
    let err = f
        .service
        .merge_pr_git(&f.admin, "proj", &pr_id)
        .unwrap_err();
    assert_eq!(err.code, "validation_failed");

    let val2 = f
        .service
        .call_tool(
            &f.admin,
            "request_validation",
            &json!({"project_id": "proj", "pr_id": pr_id}),
        )
        .unwrap();
    assert_eq!(val2["validation_id"], "VAL-0002");
    let val2_id = val2["validation_id"].as_str().unwrap();
    f.service
        .call_tool(
            &validator,
            "claim_validation",
            &json!({"project_id": "proj"}),
        )
        .unwrap();
    f.service
        .call_tool(
            &validator,
            "record_validation",
            &json!({
                "project_id": "proj",
                "validation_id": val2_id,
                "status": "pass",
                "summary": "ok",
                "phases": [{"name": "build", "status": "pass"}]
            }),
        )
        .unwrap();
    let merged = f.service.merge_pr_git(&f.admin, "proj", &pr_id).unwrap();
    assert_eq!(merged["status"], "merged");
    assert_eq!(merged["git_merged"], true);
}

#[test]
fn validator_claim_ownership_and_artifact_binding() {
    let f = Fixture::new();
    f.register_project(
        "proj",
        json!({
            "ticket_ready_mode": "auto",
            "human_approval_required": false
        }),
    );
    let worker = f.token("proj", "w-1", "agent-w", "worker");
    let validator1 = f.token("proj", "val-1", "agent-val", "validator");
    let validator2 = f.token("proj", "val-2", "agent-val-2", "validator");

    let t1 = f.ticket("proj", "one");
    let claim = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    let pr = f
        .service
        .call_tool(
            &worker,
            "open_pr",
            &json!({
                "project_id": "proj",
                "ticket_id": t1["ticket_id"],
                "branch": "feat/t1",
                "title": "PR",
                "description": "d",
                "expected_attempt": claim["lease"]["attempt"],
                "expected_run_id": claim["run"]["run_id"]
            }),
        )
        .unwrap();
    let pr_id = pr["pr_id"].as_str().unwrap();
    f.service
        .push_observed(&f.admin, "proj", pr_id, "sha1", "diff", false)
        .unwrap();

    // Two validations: validator1 resumes its own running one before the pending one.
    let val1 = f
        .service
        .call_tool(
            &f.admin,
            "request_validation",
            &json!({"project_id": "proj", "pr_id": pr_id}),
        )
        .unwrap();
    let val1_id = val1["validation_id"].as_str().unwrap();
    f.service
        .call_tool(
            &validator1,
            "claim_validation",
            &json!({"project_id": "proj"}),
        )
        .unwrap();
    let val2 = f
        .service
        .call_tool(
            &f.admin,
            "request_validation",
            &json!({"project_id": "proj", "pr_id": pr_id}),
        )
        .unwrap();
    let val2_id = val2["validation_id"].as_str().unwrap();
    let resumed = f
        .service
        .call_tool(
            &validator1,
            "claim_validation",
            &json!({"project_id": "proj"}),
        )
        .unwrap();
    assert_eq!(resumed["resumed"], true);
    assert_eq!(resumed["validation"]["validation_id"], val1_id);

    // Another validator registers neither a result nor an artifact for someone else's validation.
    let err = f
        .service
        .call_tool(
            &validator2,
            "record_validation",
            &json!({"project_id": "proj", "validation_id": val1_id, "status": "pass"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = f
        .service
        .call_tool(
            &validator2,
            "register_artifact",
            &json!({
                "project_id": "proj",
                "ticket_id": t1["ticket_id"],
                "pr_id": pr_id,
                "validation_id": val1_id,
                "kind": "log",
                "path": "/tmp/x.log"
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");

    // Owner registers an artifact and finishes; a terminal result is not overwritten.
    f.service
        .call_tool(
            &validator1,
            "register_artifact",
            &json!({
                "project_id": "proj",
                "ticket_id": t1["ticket_id"],
                "pr_id": pr_id,
                "validation_id": val1_id,
                "kind": "log",
                "path": "/tmp/x.log"
            }),
        )
        .unwrap();
    f.service
        .call_tool(
            &validator1,
            "record_validation",
            &json!({
                "project_id": "proj",
                "validation_id": val1_id,
                "status": "pass",
                "phases": [{"name": "smoke", "status": "pass"}]
            }),
        )
        .unwrap();
    let err = f
        .service
        .call_tool(
            &validator1,
            "record_validation",
            &json!({"project_id": "proj", "validation_id": val1_id, "status": "fail"}),
        )
        .unwrap_err();
    assert_eq!(err.code, "invalid_state");
    // After finishing the first, it picks up the second pending one.
    let next = f
        .service
        .call_tool(
            &validator1,
            "claim_validation",
            &json!({"project_id": "proj"}),
        )
        .unwrap();
    assert_eq!(next["resumed"], false);
    assert_eq!(next["validation"]["validation_id"], val2_id);
}
