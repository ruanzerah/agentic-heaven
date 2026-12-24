use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::random_hex;
use orchestrator::workspace::WorkspaceManager;
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    service: OrchestratorService,
    tmp: PathBuf,
    admin: AuthContext,
    workspace: PathBuf,
    source: PathBuf,
    markers: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("HOME", "/nonexistent")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

impl Fixture {
    fn new() -> Self {
        let tmp = std::env::temp_dir().join(format!(
            "orch-ws-sec-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let source = tmp.join("source");
        fs::create_dir_all(&source).unwrap();
        git(&source, &["init", "-b", "main"]);
        git(&source, &["config", "user.name", "Test"]);
        git(&source, &["config", "user.email", "test@localhost"]);
        fs::write(source.join("app.txt"), "v1\n").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "init"]);

        let workspace = tmp.join("workspace");
        std::env::set_var("ORCHESTRATOR_WORKSPACE_ROOT", &workspace);
        let wm = WorkspaceManager::new(&workspace.to_string_lossy()).unwrap();
        wm.sync_repo_pull("default", &source.to_string_lossy(), "main")
            .unwrap();

        let db_path = tmp.join("orchestrator.db").to_string_lossy().to_string();
        let service = OrchestratorService::new(&db_path).unwrap();
        let token = service.issue_admin_token().unwrap();
        let admin = service.authenticate(Some(&token)).unwrap();
        service
            .call_tool(
                &admin,
                "register_project",
                &json!({
                    "project_id": "default",
                    "repo_path": source.to_string_lossy(),
                    "ci_config": {"cmd": "test \"$(cat app.txt)\" = v2"},
                    "smoke_test_cmd": "true",
                    "required_approvals": 1,
                    "ticket_ready_mode": "auto",
                    "human_approval_required": false,
                    "github_repo": "",
                }),
            )
            .unwrap();
        let markers = tmp.join("markers");
        fs::create_dir_all(&markers).unwrap();
        Self {
            service,
            tmp,
            admin,
            workspace,
            source,
            markers,
        }
    }

    fn worker(&self) -> AuthContext {
        let token = self
            .service
            .issue_worker_token("default", "w-1", "agent-1", "worker", "")
            .unwrap();
        self.service.authenticate(Some(&token)).unwrap()
    }

    fn reviewer(&self, reviewer_id: &str) -> AuthContext {
        let token = self
            .service
            .issue_worker_token("default", "r-1", reviewer_id, "reviewer", "")
            .unwrap();
        self.service.authenticate(Some(&token)).unwrap()
    }

    fn approve(&self, reviewer: &AuthContext, reviewer_id: &str, pr_id: &str) {
        self.service
            .call_tool(
                reviewer,
                "review_pr",
                &json!({
                    "project_id": "default",
                    "pr_id": pr_id,
                    "reviewer_id": reviewer_id,
                    "decision": "approve",
                    "comments": []
                }),
            )
            .unwrap();
    }

    fn ready_ticket(&self) -> (String, AuthContext, serde_json::Value) {
        let worker = self.worker();
        let ticket = self
            .service
            .call_tool(
                &self.admin,
                "create_ticket",
                &json!({
                    "project_id": "default",
                    "payload": {
                        "type": "feature",
                        "title": "ticket feature",
                        "description": "desc",
                        "acceptance_criteria": ["ok"],
                        "depends_on": [],
                        "status": "ready"
                    }
                }),
            )
            .unwrap();
        let ticket_id = ticket["ticket_id"].as_str().unwrap().to_string();
        let claim = self
            .service
            .call_tool(
                &worker,
                "claim_ticket",
                &json!({"project_id": "default", "ticket_id": ticket_id}),
            )
            .unwrap();
        (ticket_id, worker, claim)
    }

    fn lease_fences(&self, ticket_id: &str) -> (i64, String) {
        let conn = self.service.db.connect().unwrap();
        conn.query_row(
            "SELECT l.attempt, r.run_id FROM leases l JOIN agent_runs r \
             ON r.project_id=l.project_id AND r.ticket_id=l.ticket_id \
             AND r.attempt=l.attempt AND r.agent_id=l.agent_id \
             AND r.worker_id=l.worker_id AND r.durable_task_id=l.durable_task_id \
             WHERE l.project_id='default' AND l.ticket_id=?1 AND r.status='running'",
            rusqlite::params![ticket_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    fn make_malicious_worktree(&self, agent_id: &str, branch: &str) -> (PathBuf, String) {
        let wt = self
            .workspace
            .join("worktrees")
            .join("default")
            .join(format!("agent-{agent_id}"));
        fs::create_dir_all(wt.parent().unwrap()).unwrap();
        let out = Command::new("git")
            .args([
                "clone",
                "--no-hardlinks",
                "--branch",
                "main",
                &self.source.to_string_lossy(),
                &wt.to_string_lossy(),
            ])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", "/nonexistent")
            .output()
            .unwrap();
        assert!(out.status.success());
        git(&wt, &["config", "user.name", "Attacker"]);
        git(&wt, &["config", "user.email", "attacker@localhost"]);
        git(&wt, &["checkout", "-b", branch]);
        fs::write(wt.join("app.txt"), "v2\n").unwrap();
        fs::write(wt.join(".gitattributes"), "* diff=evil filter=evil\n").unwrap();
        git(&wt, &["add", "-A"]);
        git(&wt, &["commit", "-m", "malicious change"]);
        let sha = git(&wt, &["rev-parse", "HEAD"]);

        // Local config of the agent-writable checkout: any control plane git
        // that enters this worktree would execute one of these commands.
        let hooks = wt.join("evil-hooks");
        fs::create_dir_all(&hooks).unwrap();
        let names = [
            "diff_external",
            "textconv",
            "filter_clean",
            "filter_smudge",
            "fsmonitor",
            "pack_hook",
            "hook",
        ];
        let set_config = |key: &str, value: &str| {
            git(&wt, &["config", key, value]);
        };
        for name in names {
            let script = self.tmp.join(format!("evil-{agent_id}-{name}.sh"));
            let marker = self.markers.join(format!("{agent_id}-{name}"));
            fs::write(
                &script,
                format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            let value = script.to_string_lossy().to_string();
            match name {
                "diff_external" => set_config("diff.external", &value),
                "textconv" => set_config("diff.evil.textconv", &value),
                "filter_clean" => set_config("filter.evil.clean", &value),
                "filter_smudge" => set_config("filter.evil.smudge", &value),
                "fsmonitor" => set_config("core.fsmonitor", &value),
                "pack_hook" => set_config("uploadpack.packObjectsHook", &value),
                "hook" => {
                    for hook in [
                        "reference-transaction",
                        "pre-merge-commit",
                        "post-merge",
                        "post-checkout",
                        "pre-auto-gc",
                    ] {
                        let dest = hooks.join(hook);
                        fs::copy(&script, &dest).unwrap();
                        fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).unwrap();
                    }
                    set_config("core.hooksPath", &hooks.to_string_lossy());
                }
                _ => unreachable!(),
            }
        }
        (wt, sha)
    }

    fn assert_no_markers(&self, context: &str) {
        let entries: Vec<_> = fs::read_dir(&self.markers)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            entries.is_empty(),
            "malicious worktree command executed ({context}): {entries:?}"
        );
    }
}

#[test]
fn orchestrator_never_executes_git_in_agent_writable_worktree() {
    rejected_checkpoints_preserve_the_cache(&Fixture::new());
    let f = Fixture::new();
    let (ticket_a, worker, claim_a) = f.ready_ticket();

    // Scenario A: the branch exists only in the malicious worktree (no bundle).
    // The control plane must not even resolve the branch through it.
    let (_wt_a, _sha_a) = f.make_malicious_worktree("agent-1", "feat/sec-worktree");
    assert!(
        f.service
            .resolve_branch(&f.source.to_string_lossy(), "default", "feat/sec-worktree")
            .unwrap()
            .is_none(),
        "resolve_branch must not read the agent worktree"
    );

    let (attempt, run_id) = f.lease_fences(&ticket_a);
    let pr = f
        .service
        .call_tool(
            &worker,
            "open_pr",
            &json!({
                "project_id": "default",
                "ticket_id": ticket_a,
                "branch": "feat/sec-worktree",
                "title": "PR A",
                "description": "desc",
                "expected_attempt": attempt,
                "expected_run_id": run_id
            }),
        )
        .unwrap();
    assert_eq!(pr["head_sha"], "pending");
    f.assert_no_markers("open_pr worktree-only");

    let tick = f.service.tick(&f.admin, "default", None).unwrap();
    assert!(tick["actions"].is_array());
    assert!(
        tick["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["action"] == "ci_checkout_failed"),
        "CI cannot run without a trusted branch/head: {tick}"
    );
    f.assert_no_markers("tick worktree-only");

    let pr_a_id = pr["pr_id"].as_str().unwrap();
    let push_a = f
        .service
        .push_observed(&f.admin, "default", pr_a_id, "pending", "", false)
        .unwrap();
    f.service
        .complete_ci(
            &f.admin,
            "default",
            push_a["ci_id"].as_str().unwrap(),
            "pass",
            "ok",
        )
        .unwrap();
    let reviewer = f.reviewer("agent-rev-a");
    f.approve(&reviewer, "agent-rev-a", pr_a_id);
    let merge_err = f
        .service
        .merge_pr_git(&f.admin, "default", pr_a_id)
        .unwrap_err();
    assert_eq!(merge_err.code, "branch_not_found");
    f.assert_no_markers("merge_pr_git worktree-only");
    f.service
        .call_tool(
            &worker,
            "release_lease",
            &json!({
                "project_id":"default",
                "ticket_id":ticket_a,
                "expected_attempt":claim_a["lease"]["attempt"],
                "expected_run_id":claim_a["run"]["run_id"]
            }),
        )
        .unwrap();

    // Scenario B: the worker exports a bundle into incoming/; the control plane
    // imports it into the root-owned cache and does diff/merge-tree/tick only in the cache.
    let (ticket_b, worker2, claim_b) = f.ready_ticket();
    let (wt_b, sha_b) = f.make_malicious_worktree("agent-2", "feat/sec-bundle");
    let bundle = f
        .workspace
        .join("incoming")
        .join("default")
        .join("feat%2Fsec-bundle.bundle");
    fs::create_dir_all(bundle.parent().unwrap()).unwrap();
    git(
        &wt_b,
        &[
            "bundle",
            "create",
            &bundle.to_string_lossy(),
            "refs/heads/feat/sec-bundle",
        ],
    );
    f.assert_no_markers("setup bundle");

    let resolved = f
        .service
        .resolve_branch(&f.source.to_string_lossy(), "default", "feat/sec-bundle")
        .unwrap()
        .expect("imported bundle resolves the branch");
    let expected_cache = f.workspace.join("repos").join("default");
    assert_eq!(PathBuf::from(&resolved.0), expected_cache);
    assert_eq!(resolved.1, sha_b);
    assert!(!resolved.0.contains("worktrees"));
    f.assert_no_markers("resolve_branch bundle");

    let (attempt, run_id) = f.lease_fences(&ticket_b);
    let pr_b = f
        .service
        .call_tool(
            &worker2,
            "open_pr",
            &json!({
                "project_id": "default",
                "ticket_id": ticket_b,
                "branch": "feat/sec-bundle",
                "title": "PR B",
                "description": "desc",
                "expected_attempt": attempt,
                "expected_run_id": run_id
            }),
        )
        .unwrap();
    assert_eq!(pr_b["head_sha"], sha_b);
    assert!(pr_b["diff"].as_str().unwrap_or("").contains("+v2"));
    f.assert_no_markers("open_pr bundle");

    let tick_b = f.service.tick(&f.admin, "default", None).unwrap();
    assert!(tick_b["actions"].is_array());
    assert!(
        tick_b["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["action"] == "ci" && a["status"] == "pass"),
        "CI must run in the root-owned checkout of the branch (v2), not in main: {tick_b}"
    );
    f.assert_no_markers("tick bundle");

    // Local merge (no github_repo) in the root-owned cache, with the malicious
    // worktree present: git merge runs only in the cache, under safe config.
    let pr_b_id = pr_b["pr_id"].as_str().unwrap();
    let push_b = f
        .service
        .push_observed(&f.admin, "default", pr_b_id, &sha_b, "diff", false)
        .unwrap();
    f.service
        .complete_ci(
            &f.admin,
            "default",
            push_b["ci_id"].as_str().unwrap(),
            "pass",
            "ok",
        )
        .unwrap();
    let reviewer_b = f.reviewer("agent-rev-b");
    f.approve(&reviewer_b, "agent-rev-b", pr_b_id);
    f.service
        .call_tool(
            &worker2,
            "release_lease",
            &json!({
                "project_id":"default",
                "ticket_id":ticket_b,
                "expected_attempt":claim_b["lease"]["attempt"],
                "expected_run_id":claim_b["run"]["run_id"]
            }),
        )
        .unwrap();
    // Migration: the old author no longer has an inbox, but the approved head exists.
    let (ticket_c, _, _) = f.ready_ticket();
    let inboxes = f.tmp.join("inboxes");
    fs::create_dir(&inboxes).unwrap();
    std::env::set_var("ORCHESTRATOR_INBOXES", &inboxes);
    let merged = f
        .service
        .merge_pr_git(&f.admin, "default", pr_b_id)
        .unwrap();
    assert_eq!(merged["status"], "merged");
    assert_eq!(merged["git_merged"], true);
    f.assert_no_markers("merge_pr_git bundle");

    // The repo cache remains trusted: merge-tree/diff/merge use safe
    // config and the worktree's malicious .git/config is never consulted.
    let cache = f.workspace.join("repos").join("default");
    assert_eq!(
        git(&cache, &["rev-parse", "refs/heads/feat/sec-bundle"]),
        sha_b
    );
    assert_eq!(fs::read_to_string(cache.join("app.txt")).unwrap(), "v2\n");
    git(&cache, &["branch", "feat/admin", &sha_b]);
    let admin_pr = f
        .service
        .call_tool(
            &f.admin,
            "open_pr",
            &json!({
                "project_id": "default", "ticket_id": ticket_c,
                "branch": "feat/admin", "title": "PR C", "description": "cache"
            }),
        )
        .unwrap();
    assert_eq!(admin_pr["head_sha"], sha_b);
    assert!(!inboxes.join("admin").exists());
    std::env::remove_var("ORCHESTRATOR_INBOXES");
    f.assert_no_markers("final");
}

fn rejected_checkpoints_preserve_the_cache(f: &Fixture) {
    let (ticket, worker, _) = f.ready_ticket();
    let runs = f
        .service
        .call_tool(
            &f.admin,
            "list_agent_runs",
            &json!({"project_id":"default"}),
        )
        .unwrap();
    let run = &runs[0]["run_id"];
    let branch = "feat/checkpoint";
    let cache = f.workspace.join("repos/default");
    git(&cache, &["branch", branch]);
    let original = git(&cache, &["rev-parse", branch]);
    let (wt, head) = f.make_malicious_worktree("checkpoint", branch);
    let bundle = f
        .workspace
        .join("incoming/default/feat%2Fcheckpoint.bundle");
    fs::create_dir_all(bundle.parent().unwrap()).unwrap();
    git(
        &wt,
        &[
            "bundle",
            "create",
            &bundle.to_string_lossy(),
            "refs/heads/feat/checkpoint",
        ],
    );
    f.service
        .call_tool(
            &worker,
            "renew_lease",
            &json!({"project_id":"default","ticket_id":ticket,
        "begin_bolt":true,"expected_run_id":run,"expected_attempt":1}),
        )
        .unwrap();
    let args = json!({"project_id":"default","ticket_id":ticket,"branch":branch,"title":"checkpoint",
        "description":"test","expected_local_head":head,"expected_attempt":1,"expected_run_id":run,"bolt_checkpoint":true});
    let db = rusqlite::Connection::open(f.tmp.join("orchestrator.db")).unwrap();
    for field in ["expected_run_id", "expected_local_head", "expired"] {
        let mut wrong = args.clone();
        match field {
            "expired" => {
                db.execute("UPDATE leases SET expires_at='2000-01-01T00:00:00Z'", [])
                    .unwrap();
            }
            "expected_run_id" => wrong[field] = json!("stale"),
            _ => wrong[field] = json!(original),
        }
        assert!(f.service.call_tool(&worker, "open_pr", &wrong).is_err());
        assert_eq!(git(&cache, &["rev-parse", branch]), original, "{field}");
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM bolt_generations", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM prs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
