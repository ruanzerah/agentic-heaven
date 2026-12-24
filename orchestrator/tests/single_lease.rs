use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::{fs, path::PathBuf, sync::Barrier, thread};

struct Queue {
    dir: PathBuf,
    service: OrchestratorService,
    tickets: [Value; 2],
}

impl Drop for Queue {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Queue {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("single-lease-{}", random_hex(8)));
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let service = OrchestratorService::new(dir.join("db").to_str().unwrap()).unwrap();
        let admin = service
            .authenticate(Some(&service.issue_admin_token().unwrap()))
            .unwrap();
        service
            .call_tool(
                &admin,
                "register_project",
                &json!({
                    "project_id":"proj", "repo_path":repo, "ticket_ready_mode":"auto",
                    "ci_config":{"cmd":"true"}, "smoke_test_cmd":"true", "required_approvals":1
                }),
            )
            .unwrap();
        let tickets = ["first", "second"].map(|title| {
            service
                .call_tool(
                    &admin,
                    "create_ticket",
                    &json!({
                        "project_id":"proj", "payload":{"type":"feature", "title":title,
                        "description":"test", "acceptance_criteria":["works"], "depends_on":[], "status":"ready"}
                    }),
                )
                .unwrap()["ticket_id"]
                .clone()
        });
        Self {
            dir,
            service,
            tickets,
        }
    }

    fn worker(&self, agent: &str) -> AuthContext {
        let token = self
            .service
            .issue_worker_token("proj", "worker-1", agent, "worker", "")
            .unwrap();
        self.service.authenticate(Some(&token)).unwrap()
    }
}

#[test]
fn concurrent_claims_on_separate_connections_grant_one_ticket() {
    let q = Queue::new();
    let worker = q.worker("agent");
    let other = OrchestratorService::new(q.dir.join("db").to_str().unwrap()).unwrap();
    let barrier = Barrier::new(2);
    let claim = |service: &OrchestratorService, id: &Value| {
        let args = json!({"project_id":"proj", "ticket_id":id});
        barrier.wait();
        service.call_tool(&worker, "claim_ticket", &args)
    };
    let results = thread::scope(|scope| {
        let first = scope.spawn(|| claim(&q.service, &q.tickets[0]));
        let second = claim(&other, &q.tickets[1]);
        [first.join().unwrap(), second]
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    let err = results.into_iter().find_map(Result::err).unwrap();
    assert_eq!((err.code.as_str(), err.status), ("lease_active", 409));
    let db = rusqlite::Connection::open(q.dir.join("db")).unwrap();
    let counts: (i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM leases), (SELECT count(*) FROM agent_runs),
         (SELECT count(*) FROM tickets WHERE status='ready' AND attempts=0)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(counts, (1, 1, 1));
}

#[test]
fn replay_precedes_worker_limit_for_explicit_and_automatic_claims() {
    for explicit in [false, true] {
        let q = Queue::new();
        let worker = q.worker("agent");
        let mut args = json!({"project_id":"proj", "claim_key":"original-claim"});
        if explicit {
            args["ticket_id"] = q.tickets[0].clone();
        }
        let claim = |args: &Value| q.service.call_tool(&worker, "claim_ticket", args);
        let first = claim(&args).unwrap();
        assert_eq!(first["ticket"]["ticket_id"], q.tickets[0]);
        assert_eq!(claim(&args).unwrap(), first);
        let next =
            json!({"project_id":"proj", "ticket_id":q.tickets[1], "claim_key":"second-claim"});
        for request in [&next, &json!({"project_id":"proj"})] {
            let err = claim(request).unwrap_err();
            assert_eq!((err.code.as_str(), err.status), ("lease_active", 409));
        }
        assert_eq!(claim(&args).unwrap(), first);
        q.service
            .call_tool(
                &worker,
                "release_lease",
                &json!({
                    "project_id":"proj",
                    "ticket_id":q.tickets[0],
                    "final_status":"completed",
                    "expected_attempt":first["lease"]["attempt"],
                    "expected_run_id":first["run"]["run_id"]
                }),
            )
            .unwrap();
        assert_eq!(claim(&next).unwrap()["lease"]["attempt"], 1);
    }
}

#[test]
fn changing_agent_does_not_free_the_worker_but_expiry_does() {
    let q = Queue::new();
    let first = json!({"project_id":"proj", "ticket_id":q.tickets[0]});
    q.service
        .call_tool(&q.worker("old-agent"), "claim_ticket", &first)
        .unwrap();
    let worker = q.worker("new-agent");
    let next = json!({"project_id":"proj", "ticket_id":q.tickets[1]});
    let claim = || q.service.call_tool(&worker, "claim_ticket", &next);
    assert_eq!(claim().unwrap_err().code, "lease_active");
    let db = rusqlite::Connection::open(q.dir.join("db")).unwrap();
    assert_eq!(
        db.execute("UPDATE leases SET expires_at='2000-01-01T00:00:00Z'", [])
            .unwrap(),
        1
    );
    assert_eq!(claim().unwrap()["lease"]["agent_id"], "new-agent");
}
