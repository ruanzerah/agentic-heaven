use orchestrator::rule_engine::{
    parse_manual_override, select, Availability, ManualOverride, RuleInput,
};
use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

static SERVICE_LOCK: Mutex<()> = Mutex::new(());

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
            "orch-phase-c-{}-{}",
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

    fn register_project(&self, project_id: &str, extra: Value) {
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
            .expect("register_project");
    }

    fn token(&self, project_id: &str, worker_id: &str, agent_id: &str, role: &str) -> AuthContext {
        let token = self
            .service
            .issue_worker_token(project_id, worker_id, agent_id, role, "")
            .expect("issue token");
        self.service.authenticate(Some(&token)).expect("auth")
    }

    fn ticket(&self, ctx: &AuthContext, project_id: &str, title: &str, extra: Value) -> Value {
        let mut payload = json!({
            "type": "feature",
            "title": title,
            "description": "desc",
            "acceptance_criteria": ["works"],
            "depends_on": [],
            "status": "ready"
        });
        for (k, v) in extra.as_object().unwrap() {
            payload[k] = v.clone();
        }
        self.service
            .call_tool(
                ctx,
                "create_ticket",
                &json!({"project_id": project_id, "payload": payload}),
            )
            .expect("create_ticket")
    }
}

fn base_input(role: &str) -> RuleInput {
    RuleInput {
        role: role.to_string(),
        ..RuleInput::default()
    }
}

#[test]
fn rule_engine_is_deterministic_for_roles_tiers_and_escalation() {
    let mut worker = base_input("worker");
    worker.difficulty = "normal".to_string();
    let d = select(&worker).unwrap();
    assert_eq!(d.model_alias, "worker-fast");
    assert_eq!(d.effort, "low");
    assert_eq!(d.rule_applied, "worker_tier_fast");
    assert_eq!(d.fallback_alias, "worker-standard");
    assert_eq!(d.context_policy, "clean");

    worker.diff_lines = 700;
    let d = select(&worker).unwrap();
    assert_eq!(d.model_alias, "worker-standard");
    assert_eq!(d.effort, "medium");
    assert_eq!(d.rule_applied, "worker_tier_standard");
    assert_eq!(d.details["inputs"]["score"], 4);

    worker.areas = vec!["server".to_string(), "protocol".to_string()];
    let d = select(&worker).unwrap();
    assert_eq!(d.model_alias, "worker-deep");
    assert_eq!(d.effort, "high");
    assert_eq!(d.rule_applied, "worker_tier_deep");
    assert_eq!(d.details["inputs"]["score"], 5);

    let mut hard_visual = base_input("worker");
    hard_visual.difficulty = "hard".to_string();
    hard_visual.areas = vec!["client".to_string()];
    hard_visual.visual_validation = true;
    assert_eq!(select(&hard_visual).unwrap().model_alias, "worker-deep");

    let mut retry = base_input("worker");
    retry.difficulty = "easy".to_string();
    retry.attempts = 3;
    let d = select(&retry).unwrap();
    assert_eq!(d.model_alias, "worker-deep");
    assert_eq!(d.effort, "high");
    assert_eq!(d.rule_applied, "worker_retry_escalation");

    let mut failed_twice = base_input("worker");
    failed_twice.difficulty = "easy".to_string();
    failed_twice.failures = 2;
    let d = select(&failed_twice).unwrap();
    assert_eq!(d.model_alias, "worker-deep");
    assert_eq!(d.rule_applied, "worker_retry_escalation");

    let reviewer = select(&base_input("reviewer")).unwrap();
    assert_eq!(reviewer.model_alias, "reviewer");
    assert_eq!(reviewer.effort, "high");
    assert_eq!(reviewer.rule_applied, "reviewer_baseline");

    let mut deep_review = base_input("reviewer");
    deep_review.diff_lines = 700;
    let d = select(&deep_review).unwrap();
    assert_eq!(d.model_alias, "reviewer-deep");
    assert_eq!(d.effort, "high");
    assert_eq!(d.rule_applied, "reviewer_deep_complex");

    let validator = select(&base_input("validator")).unwrap();
    assert_eq!(validator.model_alias, "validator");
    assert_eq!(validator.effort, "low");
    assert_eq!(validator.rule_applied, "validator_baseline");
    let mut visual_validator = base_input("validator");
    visual_validator.visual_validation = true;
    let d = select(&visual_validator).unwrap();
    assert_eq!(d.model_alias, "validator");
    assert_eq!(d.effort, "medium");
    assert_eq!(d.rule_applied, "validator_visual");

    let planner = select(&base_input("pm")).unwrap();
    assert_eq!(planner.model_alias, "planner");
    assert_eq!(planner.effort, "high");
    assert_eq!(planner.rule_applied, "planner_baseline");
    assert_eq!(planner.details["inputs"]["stage"], "plan");

    let mut unknown = base_input("ops");
    unknown.stage = "audit".to_string();
    let d = select(&unknown).unwrap();
    assert_eq!(d.model_alias, "worker-standard");
    assert_eq!(d.rule_applied, "unknown_role_default");
    assert_eq!(d.details["inputs"]["stage"], "audit");
}

#[test]
fn unavailable_primary_selects_the_next_available_profile_per_role() {
    for (role, primary, alternate) in [
        ("worker", "worker-fast", "worker-standard"),
        ("reviewer", "reviewer", "reviewer-deep"),
        ("pm", "planner", "worker-deep"),
        ("brainstormer", "planner", "worker-deep"),
        ("validator", "validator", "worker-fast"),
    ] {
        let mut input = base_input(role);
        assert_eq!(select(&input).unwrap().model_alias, primary);
        input.availability = Some(Availability {
            aliases: BTreeMap::from([
                (primary.to_string(), false),
                (alternate.to_string(), true),
                ("budget".to_string(), true),
            ]),
            budget_exhausted: false,
            budget_alias: None,
        });
        let decision = select(&input).unwrap();
        assert_eq!(decision.model_alias, alternate, "{role}");
        assert_eq!(decision.details["availability"]["fallback_from"], primary);
        input.availability.as_mut().unwrap().aliases.clear();
        assert_eq!(select(&input).unwrap_err().code, "model_unavailable");
    }
}

#[test]
fn rule_engine_honors_manual_override_budget_and_availability() {
    let mut hard = base_input("worker");
    hard.difficulty = "hard".to_string();
    hard.stage = "implement".to_string();
    hard.manual_override =
        Some(parse_manual_override("worker-fast:low", "request", false).unwrap());
    let d = select(&hard).unwrap();
    assert_eq!(d.model_alias, "worker-fast");
    assert_eq!(d.effort, "low");
    assert_eq!(d.rule_applied, "manual_override");
    assert_eq!(d.details["base"]["alias"], "worker-standard");

    // Override without effort uses the chosen alias's canonical effort.
    hard.manual_override = Some(parse_manual_override("worker-fast", "request", false).unwrap());
    let d = select(&hard).unwrap();
    assert_eq!(d.model_alias, "worker-fast");
    assert_eq!(d.effort, "low");

    // Unknown-alias override without effort keeps the base effort (medium).
    hard.manual_override =
        Some(parse_manual_override("my-custom-model", "project_policy", false).unwrap());
    let d = select(&hard).unwrap();
    assert_eq!(d.model_alias, "my-custom-model");
    assert_eq!(d.effort, "medium");
    assert_eq!(d.rule_applied, "project_policy_override");

    assert!(parse_manual_override("Bad Alias", "request", false).is_err());
    assert!(parse_manual_override("ok:LOUD", "request", false).is_err());
    assert!(parse_manual_override("", "request", false).is_err());

    let mut aliases = BTreeMap::new();
    aliases.insert("worker-standard".to_string(), true);
    aliases.insert("budget".to_string(), true);
    aliases.insert("worker-deep".to_string(), false);
    let availability = Availability {
        aliases: aliases.clone(),
        budget_exhausted: false,
        budget_alias: Some("budget".to_string()),
    };

    let mut input = base_input("worker");
    input.difficulty = "hard".to_string();
    input.areas = vec!["server".to_string()];
    input.areas.push("database".to_string());
    input.diff_lines = 700;
    input.availability = Some(availability.clone());
    // score: hard 3 + diff 2 + risky 1 = 6 -> deep, unavailable -> standard.
    let d = select(&input).unwrap();
    assert_eq!(d.model_alias, "worker-standard");
    assert_eq!(d.effort, "medium");
    assert_eq!(d.rule_applied, "worker_tier_deep_availability_fallback");
    assert_eq!(d.fallback_alias, "worker-fast");
    assert_eq!(d.details["availability"]["fallback_from"], "worker-deep");
    assert_eq!(d.details["availability"]["checked"], true);

    // Exhausted budget forces the downgrade alias.
    let exhausted = Availability {
        aliases: aliases.clone(),
        budget_exhausted: true,
        budget_alias: Some("budget".to_string()),
    };
    input.availability = Some(exhausted.clone());
    let d = select(&input).unwrap();
    assert_eq!(d.model_alias, "budget");
    assert_eq!(d.effort, "low");
    assert_eq!(d.rule_applied, "budget_downgrade");
    assert_eq!(d.details["budget"]["downgraded"], true);

    // Manual override without ignore_budget is also downgraded.
    input.manual_override = Some(ManualOverride {
        alias: "worker-deep".to_string(),
        effort: Some("high".to_string()),
        source: "request".to_string(),
        ignore_budget: false,
    });
    let d = select(&input).unwrap();
    assert_eq!(d.model_alias, "budget");
    assert_eq!(d.rule_applied, "budget_downgrade_after_override");

    // Explicit override with ignore_budget=true takes precedence over the budget
    // (and with the alias available again in the proxy, it does not fall back).
    let mut override_aliases = aliases.clone();
    override_aliases.insert("worker-deep".to_string(), true);
    input.availability = Some(Availability {
        aliases: override_aliases,
        budget_exhausted: true,
        budget_alias: Some("budget".to_string()),
    });
    input.manual_override = Some(ManualOverride {
        alias: "worker-deep".to_string(),
        effort: Some("high".to_string()),
        source: "request".to_string(),
        ignore_budget: true,
    });
    let d = select(&input).unwrap();
    assert_eq!(d.model_alias, "worker-deep");
    assert_eq!(d.rule_applied, "manual_override");
    assert_eq!(d.details["budget"]["override_ignored_budget"], true);

    // No alias available -> fail-closed error.
    let mut none = BTreeMap::new();
    none.insert("worker-standard".to_string(), false);
    none.insert("worker-fast".to_string(), false);
    none.insert("budget".to_string(), false);
    let mut unavailable = base_input("worker");
    unavailable.difficulty = "easy".to_string();
    unavailable.availability = Some(Availability {
        aliases: none,
        budget_exhausted: false,
        budget_alias: Some("budget".to_string()),
    });
    let err = select(&unavailable).unwrap_err();
    assert_eq!(err.code, "model_unavailable");
    assert!(err.message.contains("worker-fast"));
}

#[test]
fn select_model_persists_decisions_and_enforces_role_permissions() {
    let _lock = SERVICE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new();
    f.register_project(
        "proj",
        json!({
            "ticket_ready_mode": "auto",
            "model_policy": {
                "overrides": {
                    "reviewer": {"alias": "custom-review", "effort": "high"}
                }
            }
        }),
    );
    let worker = f.token("proj", "w-1", "worker-1", "worker");
    let reviewer = f.token("proj", "r-1", "reviewer-1", "reviewer");
    let pm = f.token("proj", "pm-1", "pm-1", "pm");

    let easy = f.ticket(&pm, "proj", "simple fix", json!({"difficulty": "easy"}));
    let easy_id = easy["ticket_id"].as_str().unwrap();
    let decision = f
        .service
        .call_tool(
            &worker,
            "select_model",
            &json!({"project_id": "proj", "role": "worker", "ticket_id": easy_id}),
        )
        .unwrap();
    assert_eq!(decision["model_alias"], "worker-fast");
    assert_eq!(decision["effort"], "low");
    assert_eq!(decision["rule_applied"], "worker_tier_fast");
    assert_eq!(decision["details"]["inputs"]["attempts"], 1);
    assert_eq!(decision["details"]["proxy"]["configured"], false);

    let hard = f.ticket(
        &pm,
        "proj",
        "visual protocol",
        json!({
            "difficulty": "hard",
            "description": "change render and validate screenshot",
            "target_files": ["server/src/protocol.lua", "client/src/ui.lua"]
        }),
    );
    let hard_id = hard["ticket_id"].as_str().unwrap();
    let decision = f
        .service
        .call_tool(
            &worker,
            "select_model",
            &json!({"project_id": "proj", "role": "worker", "ticket_id": hard_id}),
        )
        .unwrap();
    assert_eq!(decision["model_alias"], "worker-deep");
    assert_eq!(decision["effort"], "high");
    assert_eq!(decision["rule_applied"], "worker_tier_deep");
    assert_eq!(decision["details"]["inputs"]["visual_validation"], true);
    let areas = decision["details"]["inputs"]["areas"].as_array().unwrap();
    assert!(areas.iter().any(|a| a == "server"));
    assert!(areas.iter().any(|a| a == "client"));

    // Each role only selects for its own role; override requires admin.
    let err = f
        .service
        .call_tool(
            &worker,
            "select_model",
            &json!({"project_id": "proj", "role": "reviewer", "ticket_id": easy_id}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = f
        .service
        .call_tool(
            &reviewer,
            "select_model",
            &json!({"project_id": "proj", "role": "worker", "ticket_id": easy_id}),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = f
        .service
        .call_tool(
            &worker,
            "select_model",
            &json!({
                "project_id": "proj", "role": "worker", "ticket_id": easy_id,
                "manual_override": "worker-deep:high"
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "forbidden");

    // Project policy applies to the reviewer.
    let decision = f
        .service
        .call_tool(
            &reviewer,
            "select_model",
            &json!({"project_id": "proj", "role": "reviewer", "stage": "review", "ticket_id": easy_id}),
        )
        .unwrap();
    assert_eq!(decision["model_alias"], "custom-review");
    assert_eq!(decision["effort"], "high");
    assert_eq!(decision["rule_applied"], "project_policy_override");
    assert_eq!(
        decision["details"]["manual_override"]["source"],
        "project_policy"
    );

    // Explicit admin override takes precedence over the policy.
    let decision = f
        .service
        .call_tool(
            &f.admin,
            "select_model",
            &json!({
                "project_id": "proj", "role": "reviewer", "ticket_id": easy_id,
                "manual_override": "reviewer:medium"
            }),
        )
        .unwrap();
    assert_eq!(decision["model_alias"], "reviewer");
    assert_eq!(decision["effort"], "medium");
    assert_eq!(decision["rule_applied"], "manual_override");
    assert_eq!(decision["agent_id"], "admin");

    // Invalid override fails engine validation.
    let err = f
        .service
        .call_tool(
            &f.admin,
            "select_model",
            &json!({
                "project_id": "proj", "role": "worker", "ticket_id": easy_id,
                "manual_override": "Invalid!"
            }),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");

    let decisions = f
        .service
        .call_tool(&worker, "list_decisions", &json!({"project_id": "proj"}))
        .unwrap();
    assert_eq!(decisions.as_array().unwrap().len(), 4);
    assert_eq!(decisions[0]["model_alias"], "worker-fast");
    assert_eq!(decisions[2]["model_alias"], "custom-review");

    // update_project also persists model_policy and returns it on the project.
    let updated = f
        .service
        .call_tool(
            &f.admin,
            "update_project",
            &json!({
                "project_id": "proj",
                "model_policy": {
                    "overrides": {
                        "validator": {"alias": "validator", "effort": "medium"}
                    }
                }
            }),
        )
        .unwrap();
    assert_eq!(
        updated["model_policy"]["overrides"]["validator"]["effort"],
        "medium"
    );
    let validator = f.token("proj", "val-1", "validator-1", "validator");
    let decision = f
        .service
        .call_tool(
            &validator,
            "select_model",
            &json!({"project_id": "proj", "role": "validator", "stage": "validate"}),
        )
        .unwrap();
    assert_eq!(decision["rule_applied"], "project_policy_override");
    assert_eq!(decision["effort"], "medium");
}

#[test]
fn claim_ticket_logs_worker_decision_and_derives_inputs_from_ticket_and_pr() {
    let _lock = SERVICE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new();
    f.register_project("proj", json!({"ticket_ready_mode": "auto"}));
    let worker = f.token("proj", "w-1", "worker-1", "worker");
    let reviewer = f.token("proj", "r-1", "reviewer-1", "reviewer");
    let pm = f.token("proj", "pm-1", "pm-1", "pm");

    let ticket = f.ticket(&pm, "proj", "easy", json!({"difficulty": "easy"}));
    let ticket_id = ticket["ticket_id"].as_str().unwrap();
    let claimed = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": ticket_id}),
        )
        .unwrap();
    assert_eq!(claimed["model_decision"]["model_alias"], "worker-fast");
    assert_eq!(claimed["model_decision"]["effort"], "low");
    assert_eq!(
        claimed["model_decision"]["rule_applied"],
        "worker_tier_fast"
    );
    assert_eq!(
        claimed["model_decision"]["details"]["inputs"]["attempts"],
        1
    );
    let decisions = f
        .service
        .call_tool(&worker, "list_decisions", &json!({"project_id": "proj"}))
        .unwrap();
    assert_eq!(decisions.as_array().unwrap().len(), 1);
    assert_eq!(decisions[0]["ticket_id"], ticket_id);
    assert_eq!(decisions[0]["role"], "worker");

    // Opens a PR and observes a large diff: reviewer's select_model derives diff from the PR.
    let pr = f
        .service
        .call_tool(
            &worker,
            "open_pr",
            &json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "branch": "feat/t1",
                "title": "PR t1",
                "description": "desc",
                "expected_attempt": claimed["lease"]["attempt"],
                "expected_run_id": claimed["run"]["run_id"]
            }),
        )
        .unwrap();
    let pr_id = pr["pr_id"].as_str().unwrap();
    let mut diff = String::new();
    for i in 0..650 {
        if i % 100 == 0 {
            diff.push_str(&format!("diff --git a/f{i}.rs b/f{i}.rs\n"));
        }
        diff.push_str(&format!("+line {i}\n"));
    }
    f.service
        .push_observed(&f.admin, "proj", pr_id, "sha-2", &diff, false)
        .unwrap();
    let decision = f
        .service
        .call_tool(
            &reviewer,
            "select_model",
            &json!({"project_id": "proj", "role": "reviewer", "pr_id": pr_id}),
        )
        .unwrap();
    assert_eq!(decision["model_alias"], "reviewer-deep");
    assert_eq!(decision["rule_applied"], "reviewer_deep_complex");
    assert_eq!(decision["ticket_id"], ticket_id);
    assert_eq!(decision["details"]["inputs"]["diff_lines"], 650);
    assert_eq!(decision["details"]["inputs"]["diff_files"], 7);
    assert_eq!(decision["details"]["inputs"]["attempts"], 1);

    // Project policy override also applies on claim.
    f.service
        .call_tool(
            &worker,
            "release_lease",
            &json!({
                "project_id": "proj",
                "ticket_id": ticket_id,
                "expected_attempt": claimed["lease"]["attempt"],
                "expected_run_id": claimed["run"]["run_id"]
            }),
        )
        .unwrap();
    f.service
        .call_tool(
            &f.admin,
            "update_project",
            &json!({
                "project_id": "proj",
                "model_policy": {
                    "overrides": {
                        "worker": {"alias": "worker-deep", "effort": "high"}
                    }
                }
            }),
        )
        .unwrap();
    let second = f.ticket(&pm, "proj", "other", json!({"difficulty": "easy"}));
    let claimed = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "proj", "ticket_id": second["ticket_id"]}),
        )
        .unwrap();
    assert_eq!(claimed["model_decision"]["model_alias"], "worker-deep");
    assert_eq!(
        claimed["model_decision"]["rule_applied"],
        "project_policy_override"
    );
}

struct MockProxy {
    url: String,
    response: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockProxy {
    fn start(expected_auth: &'static str, initial: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let response = Arc::new(Mutex::new(initial.to_string()));
        let stop = Arc::new(AtomicBool::new(false));
        let response_thread = response.clone();
        let stop_thread = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_millis(500)))
                            .ok();
                        let mut buffer = [0u8; 8192];
                        let read = stream.read(&mut buffer).unwrap_or(0);
                        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                        let lower = request.to_ascii_lowercase();
                        let authorized = lower
                            .contains(&format!("authorization: bearer {}", expected_auth))
                            && lower.lines().any(|line| line == "x-model-project: prox");
                        let body = if authorized {
                            response_thread.lock().unwrap().clone()
                        } else {
                            r#"{"error":"unauthorized"}"#.to_string()
                        };
                        let status = if authorized {
                            "200 OK"
                        } else {
                            "401 Unauthorized"
                        };
                        let reply = format!(
                            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(reply.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/admin/status"),
            response,
            stop,
            handle: Some(handle),
        }
    }

    fn set(&self, value: Value) {
        *self.response.lock().unwrap() = value.to_string();
    }
}

impl Drop for MockProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct EnvGuard {
    previous: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn set(values: &[(&'static str, &str)]) -> Self {
        let mut previous = Vec::new();
        for (key, value) in values {
            previous.push((*key, std::env::var(key).ok()));
            std::env::set_var(key, value);
        }
        Self { previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.previous {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[test]
fn rule_engine_uses_proxy_availability_and_budget_and_fails_closed() {
    let _lock = SERVICE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let proxy = MockProxy::start(
        "proxy-admin-token",
        json!({
            "status": "ok",
            "aliases": {
                "worker-fast": {"available": true},
                "worker-standard": {"available": true},
                "worker-deep": {"available": false},
                "budget": {"available": true},
                "reviewer": {"available": true}
            },
            "budget": {"limit_usd": 20.0, "spent_usd": 0.0, "exhausted": false, "alias": "budget"}
        }),
    );
    let _env = EnvGuard::set(&[
        ("MODEL_PROXY_ADMIN_URL", &proxy.url),
        ("MODEL_PROXY_ADMIN_TOKEN", "proxy-admin-token"),
        ("ORCHESTRATOR_MODEL_PROXY_TIMEOUT_MS", "1000"),
    ]);
    let f = Fixture::new();
    f.register_project("prox", json!({"ticket_ready_mode": "auto"}));
    let worker = f.token("prox", "w-1", "worker-1", "worker");
    let pm = f.token("prox", "pm-1", "pm-1", "pm");
    let ticket = f.ticket(
        &pm,
        "prox",
        "hard protocol",
        json!({
            "difficulty": "hard",
            "target_files": ["server/src/protocol.lua"],
            "description": "visual render"
        }),
    );
    let ticket_id = ticket["ticket_id"].as_str().unwrap();
    let decision = f
        .service
        .call_tool(
            &worker,
            "select_model",
            &json!({"project_id": "prox", "role": "worker", "ticket_id": ticket_id}),
        )
        .unwrap();
    assert_eq!(decision["model_alias"], "worker-standard");
    assert_eq!(decision["effort"], "medium");
    assert_eq!(
        decision["rule_applied"],
        "worker_tier_deep_availability_fallback"
    );
    assert_eq!(decision["details"]["proxy"]["checked"], true);
    assert_eq!(
        decision["details"]["proxy"]["unavailable_aliases"][0],
        "worker-deep"
    );
    assert_eq!(
        decision["details"]["availability"]["fallback_from"],
        "worker-deep"
    );

    // Budget exhausted in the proxy: downgrade to the budget alias.
    proxy.set(json!({
        "status": "ok",
        "aliases": {
            "worker-fast": {"available": true},
            "worker-standard": {"available": true},
            "worker-deep": {"available": true},
            "budget": {"available": true}
        },
        "budget": {"limit_usd": 20.0, "spent_usd": 20.5, "exhausted": true, "alias": "budget"}
    }));
    let decision = f
        .service
        .call_tool(
            &worker,
            "select_model",
            &json!({"project_id": "prox", "role": "worker", "ticket_id": ticket_id}),
        )
        .unwrap();
    assert_eq!(decision["model_alias"], "budget");
    assert_eq!(decision["effort"], "low");
    assert_eq!(decision["rule_applied"], "budget_downgrade");
    assert_eq!(decision["details"]["proxy"]["budget_exhausted"], true);

    // No alias available -> fails closed without recording a new decision.
    proxy.set(json!({
        "status": "ok",
        "aliases": {
            "worker-fast": {"available": false},
            "worker-standard": {"available": false},
            "worker-deep": {"available": false},
            "budget": {"available": false}
        },
        "budget": {"limit_usd": 20.0, "spent_usd": 0.0, "exhausted": false, "alias": "budget"}
    }));
    let before = f
        .service
        .call_tool(&worker, "list_decisions", &json!({"project_id": "prox"}))
        .unwrap();
    let err = f
        .service
        .call_tool(
            &worker,
            "select_model",
            &json!({"project_id": "prox", "role": "worker", "ticket_id": ticket_id}),
        )
        .unwrap_err();
    assert_eq!(err.code, "model_unavailable");
    assert_eq!(err.status, 503);
    let after = f
        .service
        .call_tool(&worker, "list_decisions", &json!({"project_id": "prox"}))
        .unwrap();
    assert_eq!(
        before.as_array().unwrap().len(),
        after.as_array().unwrap().len()
    );

    // Proxy responds 401 (wrong token) -> engine continues with the base rule,
    // recording that the availability check failed.
    let _bad_env = EnvGuard::set(&[("MODEL_PROXY_ADMIN_TOKEN", "wrong-token")]);
    proxy.set(json!({
        "status": "ok",
        "aliases": {"worker-fast": {"available": false}},
        "budget": {"exhausted": false}
    }));
    let decision = f
        .service
        .call_tool(
            &worker,
            "select_model",
            &json!({"project_id": "prox", "role": "worker", "ticket_id": ticket_id}),
        )
        .unwrap();
    assert_eq!(decision["model_alias"], "worker-deep");
    assert_eq!(decision["details"]["proxy"]["checked"], false);
    assert_eq!(decision["details"]["proxy"]["error"], "HTTP 401");
}

#[test]
fn migrate_adds_model_policy_column_to_existing_projects_table() {
    let _lock = SERVICE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = std::env::temp_dir().join(format!(
        "orch-phase-c-mig-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    fs::create_dir_all(&tmp).unwrap();
    let db_path = tmp.join("old.db").to_string_lossy().to_string();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE projects (
               project_id TEXT NOT NULL PRIMARY KEY,
               repo_path TEXT NOT NULL,
               ci_config_json TEXT NOT NULL,
               smoke_test_cmd TEXT NOT NULL,
               required_approvals INTEGER NOT NULL DEFAULT 1,
               ticket_ready_mode TEXT NOT NULL DEFAULT 'manual',
               human_approval_required INTEGER NOT NULL DEFAULT 1,
               github_repo TEXT NOT NULL DEFAULT '',
               round INTEGER NOT NULL DEFAULT 0,
               status TEXT NOT NULL DEFAULT 'active',
               created_at TEXT NOT NULL,
               updated_at TEXT NOT NULL
             );
             INSERT INTO projects(project_id, repo_path, ci_config_json, smoke_test_cmd, required_approvals, ticket_ready_mode, human_approval_required, github_repo, round, status, created_at, updated_at)
             VALUES('old', '/tmp/old', '{}', 'true', 1, 'auto', 1, '', 0, 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
        )
        .unwrap();
    }
    let service = OrchestratorService::new(&db_path).unwrap();
    let admin_token = service.issue_admin_token().unwrap();
    let admin = service.authenticate(Some(&admin_token)).unwrap();
    let projects = service
        .call_tool(&admin, "list_projects", &json!({}))
        .unwrap();
    assert_eq!(projects[0]["project_id"], "old");
    assert_eq!(projects[0]["model_policy"], json!({}));
    service
        .call_tool(
            &admin,
            "update_project",
            &json!({
                "project_id": "old",
                "model_policy": {"overrides": {"worker": {"alias": "worker-fast"}}}
            }),
        )
        .unwrap();
    let projects = service
        .call_tool(&admin, "list_projects", &json!({}))
        .unwrap();
    assert_eq!(
        projects[0]["model_policy"]["overrides"]["worker"]["alias"],
        "worker-fast"
    );
    let _ = fs::remove_dir_all(&tmp);
}
