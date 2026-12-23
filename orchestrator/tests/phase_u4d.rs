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
        let ticket = self
            .service
            .call_tool(
                &self.admin,
                "create_ticket",
                &json!({
                    "project_id": "queue", "payload": {
                        "type": "feature", "title": "Queue test", "description": "Check ordering",
                        "acceptance_criteria": ["Claim in order"], "depends_on": deps,
                        "priority": priority, "status": "backlog"
                    }
                }),
            )
            .unwrap();
        ticket["ticket_id"].as_str().unwrap().to_owned()
    }

    fn ready(&self, id: &str) {
        self.service
            .call_tool(
                &self.admin,
                "update_ticket_status",
                &json!({
                    "project_id": "queue", "ticket_id": id, "status": "ready"
                }),
            )
            .unwrap();
    }

    fn claim(&self, worker: &str) -> String {
        let token = self
            .service
            .issue_worker_token("queue", worker, worker, "worker", "")
            .unwrap();
        let ctx = self.service.authenticate(Some(&token)).unwrap();
        let claim = self
            .service
            .call_tool(&ctx, "claim_ticket", &json!({"project_id": "queue"}))
            .unwrap();
        claim["ticket"]["ticket_id"].as_str().unwrap().to_owned()
    }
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
