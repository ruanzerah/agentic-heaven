use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::util::random_hex;
use serde_json::json;
use std::{fs, path::PathBuf};

struct Queue {
    service: OrchestratorService,
    admin: AuthContext,
    dir: PathBuf,
}

impl Drop for Queue {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Queue {
    fn new() -> Self {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(".u4d-{}", random_hex(8)));
        fs::create_dir(&dir).unwrap();
        let service = OrchestratorService::new(dir.join("queue.db").to_str().unwrap()).unwrap();
        let admin = service
            .authenticate(Some(&service.issue_admin_token().unwrap()))
            .unwrap();
        let queue = Self {
            service,
            admin,
            dir,
        };
        let repo = queue.dir.join("repo");
        fs::create_dir(&repo).unwrap();
        queue
            .service
            .call_tool(
                &queue.admin,
                "register_project",
                &json!({
                    "project_id": "queue", "repo_path": repo, "ci_config": {"cmd": "true"},
                    "smoke_test_cmd": "true", "required_approvals": 1
                }),
            )
            .unwrap();
        queue
    }

    fn create(&self, priority: &str, deps: &[&str]) -> String {
        self.create_in(priority, deps, "backlog")
    }

    fn create_in(&self, priority: &str, deps: &[&str], status: &str) -> String {
        let ticket = self
            .service
            .call_tool(
                &self.admin,
                "create_ticket",
                &json!({
                    "project_id": "queue", "payload": {
                        "type": "feature", "title": "Queue test", "description": "Check ordering",
                        "acceptance_criteria": ["Claim in order"], "depends_on": deps,
                        "priority": priority, "status": status
                    }
                }),
            )
            .unwrap();
        ticket["ticket_id"].as_str().unwrap().to_owned()
    }

    fn ready(&self, id: &str) {
        self.transition(id, "ready");
    }

    fn transition(&self, id: &str, status: &str) {
        self.service
            .call_tool(
                &self.admin,
                "update_ticket_status",
                &json!({
                    "project_id": "queue", "ticket_id": id, "status": status
                }),
            )
            .unwrap();
    }

    fn claim(&self, worker: &str) -> String {
        self.claim_with(worker, json!({"project_id": "queue"}))
    }

    fn worker(&self, worker: &str) -> AuthContext {
        let token = self
            .service
            .issue_worker_token("queue", worker, worker, "worker", "")
            .unwrap();
        self.service.authenticate(Some(&token)).unwrap()
    }

    fn claim_with(&self, worker: &str, args: serde_json::Value) -> String {
        let ctx = self.worker(worker);
        let claim = self.service.call_tool(&ctx, "claim_ticket", &args).unwrap();
        claim["ticket"]["ticket_id"].as_str().unwrap().to_owned()
    }
}

#[test]
fn failed_expired_and_unblocked_tickets_rejoin_at_the_tail() {
    let q = Queue::new();
    let expired = q.create_in("medium", &[], "ready");
    let failed = q.create_in("medium", &[], "ready");
    let blocked = q.create_in("medium", &[], "ready");
    let waiting = q.create_in("medium", &[], "ready");
    assert_eq!(q.claim("worker-1"), expired);
    assert_eq!(q.claim("worker-2"), failed);
    q.transition(&blocked, "blocked");
    q.ready(&blocked);
    q.service
        .call_tool(
            &q.worker("worker-2"),
            "release_lease",
            &json!({
                "project_id":"queue", "ticket_id":failed, "final_status":"failed"
            }),
        )
        .unwrap();
    let db = rusqlite::Connection::open(q.dir.join("queue.db")).unwrap();
    let changed = db.execute(
        "UPDATE leases SET expires_at='2000-01-01T00:00:00Z' WHERE project_id='queue' AND ticket_id=?1",
        [&expired],
    ).unwrap();
    assert_eq!(changed, 1);
    assert_eq!(q.claim("worker-3"), waiting);
    assert_eq!(q.claim("worker-4"), blocked);
    assert_eq!(q.claim("worker-5"), failed);
    assert_eq!(q.claim("worker-6"), expired);
}

#[test]
fn failed_run_insert_rolls_back_queue_position_and_clock() {
    let q = Queue::new();
    let first = q.create_in("medium", &[], "ready");
    q.create_in("medium", &[], "ready");
    let db = rusqlite::Connection::open(q.dir.join("queue.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_run BEFORE INSERT ON agent_runs BEGIN
           SELECT RAISE(ABORT, 'synthetic run failure');
         END;",
    )
    .unwrap();
    let error = q
        .service
        .call_tool(
            &q.worker("worker-1"),
            "claim_ticket",
            &json!({"project_id":"queue"}),
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("synthetic run failure"),
        "{error}"
    );
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM queue_clock", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
    db.execute_batch("DROP TRIGGER fail_run").unwrap();
    assert_eq!(q.claim("worker-1"), first);
}

#[test]
fn missing_queue_history_uses_creation_then_numeric_ticket_order() {
    let mut q = Queue::new();
    for id in ["T-10000", "T-9999", "T-10001"] {
        let ticket = q.create_in("low", &[], "ready");
        let db = rusqlite::Connection::open(q.dir.join("queue.db")).unwrap();
        db.execute("DELETE FROM queue_entries WHERE ticket_id=?1", [&ticket])
            .unwrap();
        let created = if id == "T-10001" {
            "2025-01-01"
        } else {
            "2025-01-02"
        };
        db.execute(
            "UPDATE tickets SET ticket_id=?1, created_at=?2 WHERE ticket_id=?3",
            [id, created, &ticket],
        )
        .unwrap();
    }
    q.service = OrchestratorService::new(q.dir.join("queue.db").to_str().unwrap()).unwrap();
    assert_eq!(q.claim("worker-1"), "T-10001");
    assert_eq!(q.claim("worker-2"), "T-9999");
    assert_eq!(q.claim("worker-3"), "T-10000");
}

#[test]
fn fifo_uses_ready_entry_even_after_restart() {
    let mut q = Queue::new();
    let first_created = q.create("high", &[]);
    let first_ready = q.create("high", &[]);
    q.ready(&first_ready);
    q.ready(&first_created);
    q.service = OrchestratorService::new(q.dir.join("queue.db").to_str().unwrap()).unwrap();
    assert_eq!(q.claim("worker-1"), first_ready);
    assert_eq!(q.claim("worker-2"), first_created);
}

#[test]
fn eight_automatic_dispatches_promote_waiting_tickets_in_fifo_order() {
    let q = Queue::new();
    let low = q.create("low", &[]);
    let medium = q.create("medium", &[]);
    q.ready(&low);
    q.ready(&medium);
    let explicit = q.create("high", &[]);
    q.ready(&explicit);
    assert_eq!(
        q.claim_with(
            "manual",
            json!({"project_id":"queue", "ticket_id":explicit})
        ),
        explicit
    );
    for i in 0..8 {
        let urgent = q.create("urgent", &[]);
        q.ready(&urgent);
        let args = json!({"project_id":"queue", "claim_key":format!("dispatch-{i}")});
        let worker = format!("worker-{i}");
        assert_eq!(q.claim_with(&worker, args.clone()), urgent);
        assert_eq!(q.claim_with(&worker, args), urgent);
    }
    let next = q.create("urgent", &[]);
    q.ready(&next);
    assert_eq!(q.claim("worker-8"), low);
    assert_eq!(q.claim("worker-9"), medium);
    assert_eq!(q.claim("worker-10"), next);
}

#[test]
fn automatic_claim_prioritizes_eligible_tickets_and_skips_active_leases() {
    let q = Queue::new();
    let low = q.create("low", &[]);
    let blocked = q.create("urgent", &[&low]);
    let medium = q.create("medium", &[]);
    let high = q.create("high", &[]);
    let urgent = q.create("urgent", &[]);
    for id in [&low, &blocked, &medium, &high, &urgent] {
        q.ready(id);
    }
    assert_eq!(q.claim("worker-1"), urgent);
    assert_eq!(q.claim("worker-2"), high);
    assert_eq!(q.claim("worker-3"), medium);
    assert_eq!(q.claim("worker-4"), low);
}

#[test]
fn equal_priority_is_fifo_when_creation_and_ready_order_match() {
    let q = Queue::new();
    let first = q.create("high", &[]);
    q.ready(&first);
    let low = q.create("low", &[]);
    q.ready(&low);
    let second = q.create("high", &[]);
    q.ready(&second);
    assert_eq!(q.claim("worker-1"), first);
    assert_eq!(q.claim("worker-2"), second);
    assert_eq!(q.claim("worker-3"), low);
}
