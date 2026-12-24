//! Byte-equivalence of the tool surface with the pre-registry baseline.
//!
//! `fixtures/tool_surface_baseline.jsonl` holds the dump built by this file,
//! produced by the same code at commit `49e5ad1`, before the `ToolSpec`
//! registry existed. Its SHA-256 is pinned below. One record per line:
//!
//! - `tools/list` for `admin` and for `pm`, the only two distinct listings;
//! - the profile schema;
//! - `validate_tool` for every listed tool with empty arguments and with a
//!   project id, which names the fields each schema requires, then for two
//!   unknown names.
//!
//! A deliberate change to a tool's name, description, listing or input
//! schema, to the profile schema or to the schema a tool validates against
//! must update the baseline and the hash in the same commit.

use orchestrator::mcp::McpServer;
use orchestrator::schemas::{profile_schema, validate_tool};
use orchestrator::service::OrchestratorService;
use orchestrator::util::{dumps, random_hex, sha256_hex};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

const BASELINE_SHA256: &str = "46cf3ce0430996615830c625b2f309a7efd710efea432cb7fc82eaae2a5a0790";

const BASELINE: &str = include_str!("fixtures/tool_surface_baseline.jsonl");

/// Temporary project of one dump; removed when dropped.
struct Fixture {
    dir: PathBuf,
    service: Arc<OrchestratorService>,
    admin: String,
    pm: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "orch-tool-schema-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        let db_path = dir.join("orchestrator.db").to_string_lossy().to_string();
        let service = Arc::new(OrchestratorService::new(&db_path).expect("service"));
        let admin = service.issue_admin_token().expect("admin token");
        let admin_ctx = service.authenticate(Some(&admin)).expect("admin context");
        let repo = dir.join("alpha");
        fs::create_dir_all(&repo).expect("repo");
        service
            .call_tool(
                &admin_ctx,
                "register_project",
                &json!({
                    "project_id": "alpha",
                    "repo_path": repo.to_string_lossy(),
                    "ci_config": {"cmd": "true"},
                    "smoke_test_cmd": "true",
                    "required_approvals": 1,
                    "human_approval_required": false
                }),
            )
            .expect("register_project");
        let pm = service
            .issue_worker_token("alpha", "pm", "agent-pm", "pm", "")
            .expect("pm token");
        Self {
            dir,
            service,
            admin,
            pm,
        }
    }

    /// The `tools/list` entry of every tool the token's role lists.
    fn tools_list(&self, token: &str) -> Value {
        McpServer::new(Arc::clone(&self.service))
            .handle(
                &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
                Some(token),
            )
            .expect("tools/list response")["result"]["tools"]
            .clone()
    }
}

/// The tool surface as fixed, compact records.
fn dump() -> String {
    let f = Fixture::new();
    let admin = f.tools_list(&f.admin);
    let pm = f.tools_list(&f.pm);
    let mut records = vec![dumps(&admin), dumps(&pm), dumps(&profile_schema())];
    for name in listed_names(&pm)
        .into_iter()
        .chain(["read_private_notes", "nope"].map(String::from))
    {
        for arguments in [json!({}), json!({"project_id": "alpha"})] {
            records.push(format!(
                "{name} {arguments}: {}",
                validation(&name, &arguments)
            ));
        }
    }
    records.push(String::new());
    records.join("\n")
}

/// The result of validating `arguments` against the tool's schema.
fn validation(name: &str, arguments: &Value) -> String {
    match validate_tool(name, arguments) {
        Ok(true) => "valid".to_string(),
        Ok(false) => "unknown tool".to_string(),
        Err(err) => err.0,
    }
}

fn listed_names(tools: &Value) -> Vec<String> {
    tools
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name").to_string())
        .collect()
}

#[test]
fn tool_surface_is_byte_identical_to_the_baseline() {
    let actual = dump();
    if let Some(index) = actual
        .lines()
        .zip(BASELINE.lines())
        .position(|(actual, baseline)| actual != baseline)
    {
        // The whole dump lets the failure be saved and compared offline.
        println!("--- current tool surface dump ---\n{actual}--- end ---");
        let current = actual.lines().nth(index).expect("current record");
        let baseline = BASELINE.lines().nth(index).expect("baseline record");
        panic!(
            "record {} differs from the baseline (the current dump follows on stdout): {}",
            index + 1,
            difference(current, baseline)
        );
    }
    assert_eq!(actual, BASELINE);
    assert_eq!(sha256_hex(BASELINE), BASELINE_SHA256);
}

/// Where two records differ: the first tool of a tool list, or both records.
fn difference(current: &str, baseline: &str) -> String {
    let lists = (
        serde_json::from_str::<Vec<Value>>(current).ok(),
        serde_json::from_str::<Vec<Value>>(baseline).ok(),
    );
    if let (Some(current), Some(baseline)) = lists {
        for index in 0..current.len().max(baseline.len()) {
            let entry = |tools: &[Value]| tools.get(index).map(dumps);
            if entry(&current) != entry(&baseline) {
                let name = current
                    .get(index)
                    .or_else(|| baseline.get(index))
                    .and_then(|tool| tool["name"].as_str())
                    .unwrap_or("<none>");
                return format!("tool {name}, entry {index}");
            }
        }
    }
    let excerpt = |text: &str| text.chars().take(160).collect::<String>();
    format!(
        "\n  current:  {}\n  baseline: {}",
        excerpt(current),
        excerpt(baseline)
    )
}
