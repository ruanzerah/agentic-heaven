use orchestrator::ci::run_ci;
use orchestrator::cleanup::{run_cleanup, CleanupOptions};
use orchestrator::errors::OrchestratorError;
use orchestrator::github::{self, GitHubApp};
use orchestrator::mcp;
use orchestrator::service::OrchestratorService;
use orchestrator::workspace::{RemoteAuth, WorkspaceManager};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const USAGE: &str = "uso: orchestrator [--db PATH] <comando> [opcoes]\n\
Comandos: init | issue-admin-token | issue-worker-token | register-project | serve |\n\
          call-tool | read-private-notes | complete-ci | merge-pr | push-observed | run-smoke |\n\
          smoke-run | standup | next-ready | sync-repo | sync-worktrees |\n\
          github-sync-pr | github-pr-status |\n\
          prepare-checkout | remove-checkout | commit-all | diff | run-ci |\n\
          list-audit | list-reviews | cleanup [--apply] [--repo-root DIR] ...";

fn usage_err(message: impl Into<String>) -> OrchestratorError {
    OrchestratorError::new("usage_error", message, 400)
}

fn parse_opts(
    args: &[String],
    flags: &[&str],
) -> Result<(HashMap<String, String>, HashSet<String>), String> {
    let mut opts = HashMap::new();
    let mut present = HashSet::new();
    let mut idx = 0;
    while idx < args.len() {
        let arg = &args[idx];
        let Some(raw) = arg.strip_prefix("--") else {
            return Err(format!("argumento inesperado: {arg}"));
        };
        let (name, inline) = match raw.split_once('=') {
            Some((name, value)) => (name.to_string(), Some(value.to_string())),
            None => (raw.to_string(), None),
        };
        if flags.contains(&name.as_str()) {
            if inline.is_some() {
                return Err(format!("--{name} nao aceita valor"));
            }
            present.insert(name);
            idx += 1;
        } else {
            let value = if let Some(value) = inline {
                idx += 1;
                value
            } else {
                if idx + 1 >= args.len() {
                    return Err(format!("--{name} exige um valor"));
                }
                let value = args[idx + 1].clone();
                idx += 2;
                value
            };
            opts.insert(name, value);
        }
    }
    Ok((opts, present))
}

fn req(opts: &HashMap<String, String>, key: &str) -> Result<String, OrchestratorError> {
    opts.get(key)
        .cloned()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| usage_err(format!("--{key} e obrigatorio")))
}

fn token_opt(opts: &HashMap<String, String>) -> Result<String, OrchestratorError> {
    opts.get("token")
        .cloned()
        .or_else(|| std::env::var("ORCHESTRATOR_TOKEN").ok())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| usage_err("token obrigatorio (--token ou ORCHESTRATOR_TOKEN)"))
}

fn load_text(opts: &HashMap<String, String>, key: &str, file_key: &str) -> String {
    if let Some(value) = opts.get(key) {
        return value.clone();
    }
    if let Some(path) = opts.get(file_key) {
        return std::fs::read_to_string(path).unwrap_or_default();
    }
    String::new()
}

fn print_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".into())
    );
}

fn cleanup_value(
    args: &[String],
    idx: &mut usize,
    inline: Option<String>,
    name: &str,
) -> Result<String, OrchestratorError> {
    if let Some(value) = inline {
        *idx += 1;
        return Ok(value);
    }
    if *idx + 1 >= args.len() {
        return Err(usage_err(format!("--{name} exige um valor")));
    }
    let value = args[*idx + 1].clone();
    *idx += 2;
    Ok(value)
}

fn detect_infra_root() -> Option<PathBuf> {
    if let Ok(value) = std::env::var("INFRA_EXODUS_ROOT") {
        let path = PathBuf::from(value);
        if path.is_dir() {
            return Some(path);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("orchestrator").join("Cargo.toml").is_file() {
            return Some(cwd);
        }
        if cwd.join("Cargo.toml").is_file() && cwd.join("src").join("ci.rs").is_file() {
            return cwd.parent().map(Path::to_path_buf);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors() {
            if ancestor.join("orchestrator").join("Cargo.toml").is_file() {
                return Some(ancestor.to_path_buf());
            }
            if ancestor.join("Cargo.toml").is_file() && ancestor.join("src").join("ci.rs").is_file()
            {
                return ancestor.parent().map(Path::to_path_buf);
            }
        }
    }
    None
}

fn project_repo_roots(db_path: &str, workspace_root: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if !Path::new(db_path).is_file() {
        return roots;
    }
    let Ok(conn) = rusqlite::Connection::open(db_path) else {
        return roots;
    };
    let Ok(mut stmt) = conn.prepare("SELECT project_id, repo_path FROM projects") else {
        return roots;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) else {
        return roots;
    };
    for row in rows.flatten() {
        let (project_id, repo_path) = row;
        if !repo_path.trim().is_empty() {
            let path = PathBuf::from(repo_path);
            if path.is_dir() {
                roots.push(path);
            }
        }
        if let Some(workspace) = workspace_root {
            let cache = workspace.join("repos").join(&project_id);
            if cache.is_dir() {
                roots.push(cache);
            }
        }
    }
    roots
}

fn dispatch_cleanup(args: &[String], db_path: &str) -> Result<Value, OrchestratorError> {
    let mut apply = false;
    let mut dry_run = false;
    let mut include_infra_target = false;
    let mut temp_dir: Option<PathBuf> = None;
    let mut cgroup_root: Option<PathBuf> = None;
    let mut workspace_root: Option<PathBuf> = None;
    let mut infra_root: Option<PathBuf> = None;
    let mut repo_roots: Vec<PathBuf> = Vec::new();
    let mut min_age_secs: u64 = 3600;
    let mut log_max_age_secs: u64 = 7 * 24 * 3600;
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = &args[idx];
        let raw = arg
            .strip_prefix("--")
            .ok_or_else(|| usage_err(format!("argumento inesperado em cleanup: {arg}")))?;
        let (name, inline) = match raw.split_once('=') {
            Some((name, value)) => (name.to_string(), Some(value.to_string())),
            None => (raw.to_string(), None),
        };
        let no_value = |inline: &Option<String>| -> Result<(), OrchestratorError> {
            if inline.is_some() {
                Err(usage_err(format!("--{name} nao aceita valor")))
            } else {
                Ok(())
            }
        };
        match name.as_str() {
            "apply" => {
                no_value(&inline)?;
                apply = true;
                idx += 1;
            }
            "dry-run" => {
                no_value(&inline)?;
                dry_run = true;
                idx += 1;
            }
            "include-infra-target" => {
                no_value(&inline)?;
                include_infra_target = true;
                idx += 1;
            }
            "repo-root" | "exodus-root" => {
                let value = cleanup_value(args, &mut idx, inline, &name)?;
                repo_roots.push(PathBuf::from(value));
            }
            "temp-dir" => {
                let value = cleanup_value(args, &mut idx, inline, &name)?;
                temp_dir = Some(PathBuf::from(value));
            }
            "cgroup-root" => {
                let value = cleanup_value(args, &mut idx, inline, &name)?;
                cgroup_root = Some(PathBuf::from(value));
            }
            "workspace-root" => {
                let value = cleanup_value(args, &mut idx, inline, &name)?;
                workspace_root = Some(PathBuf::from(value));
            }
            "infra-root" => {
                let value = cleanup_value(args, &mut idx, inline, &name)?;
                infra_root = Some(PathBuf::from(value));
            }
            "min-age-secs" => {
                let value = cleanup_value(args, &mut idx, inline, &name)?;
                min_age_secs = value
                    .parse()
                    .map_err(|_| usage_err(format!("--min-age-secs invalido: {value}")))?;
            }
            "log-max-age-secs" => {
                let value = cleanup_value(args, &mut idx, inline, &name)?;
                log_max_age_secs = value
                    .parse()
                    .map_err(|_| usage_err(format!("--log-max-age-secs invalido: {value}")))?;
            }
            other => {
                return Err(usage_err(format!(
                    "opcao desconhecida em cleanup: --{other}"
                )))
            }
        }
    }
    if apply && dry_run {
        return Err(usage_err("--apply e --dry-run sao exclusivos"));
    }
    let temp_dir = temp_dir.unwrap_or_else(std::env::temp_dir);
    let cgroup_root = cgroup_root.or_else(|| {
        std::env::var("ORCHESTRATOR_CI_CGROUP_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    });
    let workspace_root = workspace_root
        .or_else(|| {
            std::env::var("ORCHESTRATOR_WORKSPACE_ROOT")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|cwd| cwd.join(".runtime"))
                .filter(|path| path.is_dir())
        });
    let infra_root = infra_root.or_else(detect_infra_root);
    let mut roots = project_repo_roots(db_path, workspace_root.as_deref());
    roots.extend(repo_roots);
    let options = CleanupOptions {
        apply,
        temp_dir,
        cgroup_root,
        workspace_root,
        repo_roots: roots,
        infra_root,
        min_age: Duration::from_secs(min_age_secs),
        log_max_age: Duration::from_secs(log_max_age_secs),
        include_infra_target,
    };
    Ok(run_cleanup(&options))
}

fn dispatch(cmd: &str, args: &[String], db_path: &str) -> Result<Value, OrchestratorError> {
    if cmd == "serve" {
        let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
        let host = opts
            .get("host")
            .cloned()
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let port: u16 = opts
            .get("port")
            .and_then(|p| p.parse().ok())
            .unwrap_or(8765);
        let service = OrchestratorService::new(db_path)?;
        mcp::serve_http(Arc::new(service), &host, port).map_err(|e| {
            OrchestratorError::new("internal_error", format!("servidor HTTP: {e}"), 500)
        })?;
        return Ok(Value::Null);
    }
    if cmd == "cleanup" {
        return dispatch_cleanup(args, db_path);
    }
    let service = OrchestratorService::new(db_path)?;
    match cmd {
        "init" => Ok(json!({"db": db_path, "status": "initialized"})),
        "issue-admin-token" => {
            let _ = parse_opts(args, &[]).map_err(usage_err)?;
            let token = service.issue_admin_token()?;
            Ok(json!({"token": token}))
        }
        "issue-worker-token" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let project_id = req(&opts, "project-id")?;
            let worker_id = req(&opts, "worker-id")?;
            let agent_id = req(&opts, "agent-id")?;
            let role = opts.get("role").cloned().unwrap_or_else(|| "worker".into());
            let worktree_path = opts.get("worktree-path").cloned().unwrap_or_default();
            let token = service.issue_worker_token(
                &project_id,
                &worker_id,
                &agent_id,
                &role,
                &worktree_path,
            )?;
            Ok(json!({
                "project_id": project_id,
                "worker_id": worker_id,
                "agent_id": agent_id,
                "token": token,
            }))
        }
        "register-project" => {
            let (opts, flags) = parse_opts(
                args,
                &["human-approval-required", "no-human-approval-required"],
            )
            .map_err(usage_err)?;
            if flags.contains("human-approval-required")
                && flags.contains("no-human-approval-required")
            {
                return Err(usage_err(
                    "--human-approval-required e --no-human-approval-required sao exclusivos",
                ));
            }
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let repo_path = req(&opts, "repo-path")?;
            let smoke_test_cmd = opts
                .get("smoke-test-cmd")
                .or_else(|| opts.get("smoke-cmd"))
                .cloned()
                .unwrap_or_default();
            let required_approvals: i64 = opts
                .get("required-approvals")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1);
            let ci_cmd = opts.get("ci-cmd").cloned().unwrap_or_default();
            let mut args_json = json!({
                "project_id": project_id,
                "repo_path": repo_path,
                "ci_config": {"cmd": ci_cmd},
                "smoke_test_cmd": smoke_test_cmd,
                "required_approvals": required_approvals,
            });
            if let Some(mode) = opts.get("ticket-ready-mode") {
                args_json["ticket_ready_mode"] = json!(mode);
            }
            // Aprovacao humana e o padrao; --no-human-approval-required desliga
            // explicitamente (util em testes locais e projetos de dev).
            args_json["human_approval_required"] =
                json!(!flags.contains("no-human-approval-required"));
            if let Some(repo) = opts.get("github-repo") {
                args_json["github_repo"] = json!(repo);
            }
            service.call_tool(&ctx, "register_project", &args_json)
        }
        "call-tool" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let name = req(&opts, "name")?;
            let raw = load_text(&opts, "args-json", "args-file");
            let payload: Value = if raw.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&raw).map_err(|e| {
                    usage_err(format!(
                        "args invalido (use --args-json ou --args-file): {e}"
                    ))
                })?
            };
            service.call_tool(&ctx, &name, &payload)
        }
        "read-private-notes" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = opts.get("project-id").map(|v| v.as_str());
            service.read_private_notes(&ctx, project_id)
        }
        "complete-ci" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let ci_id = req(&opts, "ci-id")?;
            let status = req(&opts, "status")?;
            let logs = load_text(&opts, "logs", "logs-file");
            service.complete_ci(&ctx, &project_id, &ci_id, &status, &logs)
        }
        "merge-pr" => {
            let (opts, flags) = parse_opts(args, &["no-git"]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let pr_id = req(&opts, "pr-id")?;
            if flags.contains("no-git") {
                service.merge_pr(&ctx, &project_id, &pr_id)
            } else {
                service.merge_pr_git(&ctx, &project_id, &pr_id)
            }
        }
        "list-projects" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            service.call_tool(&ctx, "list_projects", &json!({}))
        }
        "list-prs" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let mut payload = json!({"project_id": project_id});
            if let Some(status) = opts.get("status") {
                payload["status"] = json!(status);
            }
            service.call_tool(&ctx, "list_prs", &payload)
        }
        "get-tickets" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let mut payload = json!({"project_id": project_id});
            let mut filter = serde_json::Map::new();
            for key in ["status", "assignee", "id"] {
                if let Some(value) = opts.get(key) {
                    filter.insert(key.to_string(), json!(value));
                }
            }
            if !filter.is_empty() {
                payload["filter"] = json!(filter);
            }
            service.call_tool(&ctx, "get_tickets", &payload)
        }
        "create-ticket" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let raw = load_text(&opts, "payload-json", "payload-file");
            let payload: Value = serde_json::from_str(&raw).map_err(|e| {
                usage_err(format!(
                    "payload invalido (use --payload-json ou --payload-file): {e}"
                ))
            })?;
            service.call_tool(
                &ctx,
                "create_ticket",
                &json!({"project_id": project_id, "payload": payload}),
            )
        }
        "update-ticket-status" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let ticket_id = req(&opts, "ticket-id")?;
            let status = req(&opts, "status")?;
            let mut payload = json!({
                "project_id": project_id,
                "ticket_id": ticket_id,
                "status": status,
            });
            if let Some(reason) = opts.get("reason") {
                payload["reason"] = json!(reason);
            }
            service.call_tool(&ctx, "update_ticket_status", &payload)
        }
        "read-chat" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let mut payload = json!({"project_id": project_id});
            if let Some(since) = opts.get("since-id").and_then(|v| v.parse::<i64>().ok()) {
                payload["since_id"] = json!(since);
            }
            service.call_tool(&ctx, "read_chat", &payload)
        }
        "post-chat" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let sender = opts
                .get("sender")
                .cloned()
                .unwrap_or_else(|| "operator".into());
            let message = opts
                .get("message")
                .cloned()
                .unwrap_or_else(|| load_text(&opts, "message", "message-file"));
            if message.is_empty() {
                return Err(usage_err("--message ou --message-file e obrigatorio"));
            }
            service.call_tool(
                &ctx,
                "post_chat",
                &json!({"project_id": project_id, "sender": sender, "message": message}),
            )
        }
        "get-pr-diff" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let pr_id = req(&opts, "pr-id")?;
            service.call_tool(
                &ctx,
                "get_pr_diff",
                &json!({"project_id": project_id, "pr_id": pr_id}),
            )
        }
        "review-pr" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let pr_id = req(&opts, "pr-id")?;
            let reviewer_id = opts
                .get("reviewer-id")
                .cloned()
                .unwrap_or_else(|| "operator".into());
            let decision = req(&opts, "decision")?;
            let comments_raw = opts
                .get("comments-json")
                .cloned()
                .or_else(|| {
                    opts.get("comments-file")
                        .and_then(|path| std::fs::read_to_string(path).ok())
                })
                .unwrap_or_else(|| "[]".into());
            let comments: Value = serde_json::from_str(&comments_raw)
                .map_err(|e| usage_err(format!("comments invalido: {e}")))?;
            service.call_tool(
                &ctx,
                "review_pr",
                &json!({
                    "project_id": project_id,
                    "pr_id": pr_id,
                    "reviewer_id": reviewer_id,
                    "decision": decision,
                    "comments": comments,
                }),
            )
        }
        "tick" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let timeout = opts.get("timeout").and_then(|v| v.parse::<u64>().ok());
            service.tick(&ctx, &project_id, timeout)
        }
        "push-observed" => {
            let (opts, flags) = parse_opts(args, &["conflict"]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let pr_id = req(&opts, "pr-id")?;
            let head_sha = req(&opts, "head-sha")?;
            let diff = load_text(&opts, "diff", "diff-file");
            service.push_observed(
                &ctx,
                &project_id,
                &pr_id,
                &head_sha,
                &diff,
                flags.contains("conflict"),
            )
        }
        "run-smoke" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let status = req(&opts, "status")?;
            let logs = load_text(&opts, "logs", "logs-file");
            service.run_smoke_test(&ctx, &project_id, &status, &logs)
        }
        "list-audit" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = opts.get("project-id").map(|v| v.as_str());
            service.list_audit(&ctx, project_id)
        }
        "list-reviews" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let pr_id = req(&opts, "pr-id")?;
            service.list_reviews(&ctx, &project_id, &pr_id)
        }
        "standup" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            service.standup(&ctx, &project_id)
        }
        "next-ready" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            service.next_ready(&ctx, &project_id)
        }
        "sync-repo" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let root = req(&opts, "workspace-root")?;
            let project_id = req(&opts, "project-id")?;
            let base_branch = opts
                .get("base-branch")
                .cloned()
                .unwrap_or_else(|| "main".into());
            let direction = opts
                .get("direction")
                .cloned()
                .unwrap_or_else(|| "pull".into());
            let wm = WorkspaceManager::new(&root).map_err(|e| {
                OrchestratorError::new("internal_error", format!("workspace: {e}"), 500)
            })?;
            if let Some(raw_repo) = opts.get("github-repo") {
                let app = GitHubApp::from_env()
                    .map_err(|e| OrchestratorError::new("github_config", e.to_string(), 500))?;
                let repo = github::validate_repo(raw_repo)
                    .map_err(|e| OrchestratorError::new("validation_error", e.to_string(), 400))?;
                let url = app
                    .clone_url(&repo)
                    .map_err(|e| OrchestratorError::new("github_error", e.to_string(), 502))?;
                let token = app
                    .installation_token_for_repo(&repo)
                    .map_err(|e| OrchestratorError::new("github_error", e.to_string(), 502))?;
                let header = github::git_authorization_header(&token);
                let auth = RemoteAuth::for_url(&url, header).ok_or_else(|| {
                    OrchestratorError::new("github_error", "url de clone do GitHub invalida", 500)
                })?;
                return match direction.as_str() {
                    "pull" => wm
                        .sync_remote_pull(&project_id, &url, &base_branch, Some(&auth))
                        .map_err(|e| {
                            OrchestratorError::new("sync_error", format!("repo pull: {e}"), 500)
                        }),
                    "push" => wm
                        .push_base_branch_to_remote(&project_id, &base_branch, &url, Some(&auth))
                        .map_err(|e| {
                            OrchestratorError::new("sync_error", format!("repo push: {e}"), 500)
                        }),
                    other => Err(usage_err(format!(
                        "--direction invalido: {other} (use pull|push)"
                    ))),
                };
            }
            let source = req(&opts, "source")?;
            match direction.as_str() {
                "pull" => wm
                    .sync_repo_pull(&project_id, &source, &base_branch)
                    .map_err(|e| {
                        OrchestratorError::new("sync_error", format!("repo pull: {e}"), 500)
                    }),
                "push" => wm
                    .sync_repo_push(&project_id, &source, &base_branch)
                    .map_err(|e| {
                        OrchestratorError::new("sync_error", format!("repo push: {e}"), 500)
                    }),
                other => Err(usage_err(format!(
                    "--direction invalido: {other} (use pull|push)"
                ))),
            }
        }
        "github-sync-pr" => {
            let (opts, flags) = parse_opts(args, &["from-remote"]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let pr_id = req(&opts, "pr-id")?;
            if flags.contains("from-remote") {
                service.github_pull_pr_state(&ctx, &project_id, &pr_id)
            } else {
                service.github_sync_pr(&ctx, &project_id, &pr_id)
            }
        }
        "github-pr-status" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let pr_id = req(&opts, "pr-id")?;
            service.github_pr_status(&ctx, &project_id, &pr_id)
        }
        "sync-worktrees" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let root = req(&opts, "workspace-root")?;
            let base_branch = opts
                .get("base-branch")
                .cloned()
                .unwrap_or_else(|| "main".into());
            let projects = service.list_projects(&json!({}), &ctx)?;
            let project = projects
                .as_array()
                .and_then(|items| items.iter().find(|p| p["project_id"] == json!(project_id)))
                .cloned()
                .ok_or_else(|| usage_err(format!("projeto nao encontrado: {project_id}")))?;
            let raw_repo_path = project["repo_path"].as_str().unwrap_or("").to_string();
            let repo_path = service.effective_repo_path(&project_id, &raw_repo_path);
            let workers = service.list_workers(&ctx, &project_id)?;
            let wm = WorkspaceManager::new(&root).map_err(|e| {
                OrchestratorError::new("internal_error", format!("workspace: {e}"), 500)
            })?;
            let mut synced = Vec::new();
            for worker in workers.as_array().cloned().unwrap_or_default() {
                let agent_id = worker["agent_id"].as_str().unwrap_or("").to_string();
                let branch = worker["branch"]
                    .as_str()
                    .filter(|b| !b.is_empty())
                    .map(|b| b.to_string())
                    .unwrap_or_else(|| format!("feat/{project_id}-{agent_id}"));
                let info = wm
                    .prepare_checkout(&project_id, &repo_path, &agent_id, &branch, &base_branch)
                    .map_err(|e| {
                        OrchestratorError::new("internal_error", format!("checkout: {e}"), 500)
                    })?;
                synced.push(info);
            }
            Ok(Value::Array(synced))
        }
        "prepare-checkout" => {
            let (opts, flags) = parse_opts(args, &["reuse"]).map_err(usage_err)?;
            let root = req(&opts, "workspace-root")?;
            let project_id = req(&opts, "project-id")?;
            let repo_path = req(&opts, "repo-path")?;
            let agent_id = req(&opts, "agent-id")?;
            let branch = req(&opts, "branch")?;
            let base_branch = opts
                .get("base-branch")
                .cloned()
                .unwrap_or_else(|| "main".into());
            let wm = WorkspaceManager::new(&root).map_err(|e| {
                OrchestratorError::new("internal_error", format!("workspace: {e}"), 500)
            })?;
            let dest = wm.worktree_path(&project_id, &agent_id).map_err(|e| {
                OrchestratorError::new("internal_error", format!("checkout: {e}"), 500)
            })?;
            if flags.contains("reuse") && dest.join(".git").is_dir() {
                let base_sha = wm
                    .sync_base_branch(&project_id, &agent_id, &repo_path, &base_branch)
                    .unwrap_or_else(|_| "".to_string());
                return Ok(json!({
                    "project_id": project_id,
                    "agent_id": agent_id,
                    "path": dest.to_string_lossy(),
                    "branch": branch,
                    "base_branch": base_branch,
                    "base_sha": base_sha,
                    "self_contained": true,
                    "reused": true,
                }));
            }
            wm.prepare_checkout(&project_id, &repo_path, &agent_id, &branch, &base_branch)
                .map_err(|e| {
                    OrchestratorError::new("internal_error", format!("checkout: {e}"), 500)
                })
        }
        "remove-checkout" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let root = req(&opts, "workspace-root")?;
            let project_id = req(&opts, "project-id")?;
            let agent_id = req(&opts, "agent-id")?;
            let wm = WorkspaceManager::new(&root).map_err(|e| {
                OrchestratorError::new("internal_error", format!("workspace: {e}"), 500)
            })?;
            wm.remove_checkout(&project_id, &agent_id).map_err(|e| {
                OrchestratorError::new("internal_error", format!("checkout: {e}"), 500)
            })?;
            Ok(json!({"removed": true}))
        }
        "commit-all" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let root = req(&opts, "workspace-root")?;
            let path = req(&opts, "path")?;
            let message = req(&opts, "message")?;
            let wm = WorkspaceManager::new(&root).map_err(|e| {
                OrchestratorError::new("internal_error", format!("workspace: {e}"), 500)
            })?;
            let sha = wm.commit_all(&path, &message).map_err(|e| {
                OrchestratorError::new("internal_error", format!("commit: {e}"), 500)
            })?;
            Ok(json!({"head_sha": sha}))
        }
        "diff" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let root = req(&opts, "workspace-root")?;
            let path = req(&opts, "path")?;
            let base = opts.get("base").cloned().unwrap_or_else(|| "main".into());
            let head = opts.get("head").cloned().unwrap_or_else(|| "HEAD".into());
            let wm = WorkspaceManager::new(&root).map_err(|e| {
                OrchestratorError::new("internal_error", format!("workspace: {e}"), 500)
            })?;
            let diff = wm
                .diff(&path, &base, &head)
                .map_err(|e| OrchestratorError::new("internal_error", format!("diff: {e}"), 500))?;
            Ok(json!({"diff": diff}))
        }
        "run-ci" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let path = req(&opts, "path")?;
            let ci_cmd = opts.get("ci-cmd").cloned().unwrap_or_default();
            let timeout = opts.get("timeout").and_then(|v| v.parse::<u64>().ok());
            run_ci(&path, &json!({"cmd": ci_cmd}), timeout, None)
                .map_err(|e| OrchestratorError::new("internal_error", format!("ci: {e}"), 500))
        }
        "smoke-run" => {
            let (opts, _) = parse_opts(args, &[]).map_err(usage_err)?;
            let token = token_opt(&opts)?;
            let ctx = service.authenticate(Some(&token))?;
            let project_id = req(&opts, "project-id")?;
            let projects = service.list_projects(&json!({}), &ctx)?;
            let project = projects
                .as_array()
                .and_then(|items| items.iter().find(|p| p["project_id"] == json!(project_id)))
                .cloned()
                .ok_or_else(|| usage_err(format!("projeto nao encontrado: {project_id}")))?;
            let raw_repo_path = project["repo_path"].as_str().unwrap_or("").to_string();
            let repo_path = service.effective_repo_path(&project_id, &raw_repo_path);
            let smoke_cmd = project["smoke_test_cmd"].as_str().unwrap_or("").to_string();
            let result =
                run_ci(&repo_path, &json!({"cmd": smoke_cmd}), None, None).map_err(|e| {
                    OrchestratorError::new("internal_error", format!("smoke: {e}"), 500)
                })?;
            let status = result["status"].as_str().unwrap_or("fail").to_string();
            let logs = result["logs"].as_str().unwrap_or("").to_string();
            let recorded = service.run_smoke_test(&ctx, &project_id, &status, &logs)?;
            Ok(json!({"execution": result, "recorded": recorded}))
        }
        other => Err(usage_err(format!("comando desconhecido: {other}\n{USAGE}"))),
    }
}

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.is_empty() || raw[0] == "--help" || raw[0] == "-h" {
        eprintln!("{USAGE}");
        std::process::exit(if raw.is_empty() { 2 } else { 0 });
    }
    let mut db_path = std::env::var("ORCHESTRATOR_DB").unwrap_or_else(|_| "orchestrator.db".into());
    let mut idx = 0;
    let mut cmd: Option<String> = None;
    while idx < raw.len() {
        if raw[idx] == "--db" {
            idx += 1;
            if idx >= raw.len() {
                eprintln!("--db exige um caminho");
                std::process::exit(2);
            }
            db_path = raw[idx].clone();
            idx += 1;
        } else {
            cmd = Some(raw[idx].clone());
            idx += 1;
            break;
        }
    }
    let Some(cmd) = cmd else {
        eprintln!("comando ausente\n{USAGE}");
        std::process::exit(2);
    };
    let rest = &raw[idx..];
    match dispatch(&cmd, rest, &db_path) {
        Ok(value) => {
            if !value.is_null() {
                print_json(&value);
            }
        }
        Err(err) => {
            eprintln!(
                "{}",
                serde_json::to_string(&err.as_json()).unwrap_or_else(|_| "{}".into())
            );
            std::process::exit(1);
        }
    }
}
