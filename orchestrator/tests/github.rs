//! Phase B: GitHub App adapter tests (API mocked locally, no network).

use base64::Engine as _;
use orchestrator::github::{git_authorization_header, validate_repo, GitHubApp};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

fn test_key() -> &'static str {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        let output = std::process::Command::new("openssl")
            .args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
            ])
            .output()
            .expect("openssl required to generate the throwaway test key");
        assert!(output.status.success());
        String::from_utf8(output.stdout).expect("PEM")
    })
}

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

struct MockServer {
    expected: usize,
    addr: String,
    recorded: Arc<Mutex<Vec<Recorded>>>,
    handle: Option<thread::JoinHandle<()>>,
}

fn read_request(stream: &mut TcpStream) -> (String, String, HashMap<String, String>, String) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = stream.read(&mut tmp).expect("read request");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            let content_length = head
                .lines()
                .skip(1)
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        v.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            if buf.len() >= pos + 4 + content_length {
                let mut lines = head.lines();
                let first = lines.next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                let headers = lines
                    .filter_map(|line| {
                        line.split_once(':')
                            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                    })
                    .collect();
                let body =
                    String::from_utf8_lossy(&buf[pos + 4..pos + 4 + content_length]).to_string();
                return (method, path, headers, body);
            }
        }
    }
    panic!("incomplete HTTP request");
}

impl MockServer {
    fn start(
        expected: usize,
        responder: impl Fn(&str, &str, &str) -> (u16, Value) + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_thread = Arc::clone(&recorded);
        let handle = thread::spawn(move || {
            for _ in 0..expected {
                let (mut stream, _) = listener.accept().expect("accept mock");
                let (method, path, headers, body) = read_request(&mut stream);
                let (status, response) = responder(&method, &path, &body);
                recorded_thread.lock().unwrap().push(Recorded {
                    method,
                    path,
                    headers,
                    body,
                });
                let payload = serde_json::to_string(&response).unwrap();
                let reply = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        Self {
            expected,
            addr,
            recorded,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> Vec<Recorded> {
        // All requests are synchronous. Fail instead of waiting for a missing call.
        assert_eq!(self.recorded.lock().unwrap().len(), self.expected);
        self.handle.take().unwrap().join().unwrap();
        self.recorded.lock().unwrap().clone()
    }
}

fn test_app(server: &MockServer) -> GitHubApp {
    GitHubApp::from_config_for_tests(
        12345,
        test_key(),
        Some(42),
        &server.addr,
        "https://github.com",
    )
    .expect("test app")
}

#[test]
fn fixed_installation_requires_repository_proof_before_issuance() {
    let server = MockServer::start(6, |method, path, _| match (method, path) {
        ("GET", "/repos/allowed/lib/installation") => (200, json!({"id":42})),
        ("GET", "/repos/other/lib/installation") => (200, json!({"id":87})),
        ("GET", "/repos/denied/lib/installation") => (403, json!({})),
        ("GET", "/repos/missing/lib/installation") => (404, json!({})),
        ("GET", "/repos/invalid/lib/installation") => (200, json!({"id":0})),
        ("POST", "/app/installations/42/access_tokens") => (201, json!({"token":"allowed"})),
        _ => panic!("unexpected request: {method} {path}"),
    });
    let app = test_app(&server);
    for invalid in ["", "lib", "./lib", "../lib", "owner/"] {
        assert!(app.installation_token_for_repo(invalid).is_err());
    }
    assert_eq!(
        app.installation_token_for_repo("allowed/lib").unwrap(),
        "allowed"
    );
    for (repo, reason) in [
        ("other/lib", "mismatch"),
        ("denied/lib", "HTTP 403"),
        ("missing/lib", "HTTP 404"),
        ("invalid/lib", "id"),
    ] {
        let error = app.installation_token_for_repo(repo).unwrap_err();
        assert!(error.0.contains(reason), "{repo}: {error}");
    }
    assert_eq!(
        app.installation_token_for_repo("allowed/lib.git").unwrap(),
        "allowed"
    );
    let requests = server.finish();
    assert_eq!(requests.iter().filter(|r| r.method == "POST").count(), 1);
    assert_eq!(requests[0].path, "/repos/allowed/lib/installation");
    assert_eq!(requests[1].method, "POST");
}

#[test]
fn discovered_installations_cache_by_owner_and_repository() {
    let server = MockServer::start(4, |method, path, _| match (method, path) {
        ("GET", "/repos/one/lib/installation") => (200, json!({"id":42})),
        ("GET", "/repos/two/lib/installation") => (200, json!({"id":87})),
        ("POST", "/app/installations/42/access_tokens") => (201, json!({"token":"one"})),
        ("POST", "/app/installations/87/access_tokens") => (201, json!({"token":"two"})),
        _ => panic!("unexpected request: {method} {path}"),
    });
    let app = GitHubApp::from_config_for_tests(12345, test_key(), None, &server.addr, &server.addr)
        .unwrap();
    for owner in ["one", "two", "one", "two"] {
        assert_eq!(
            app.installation_token_for_repo(&format!("{owner}/lib"))
                .unwrap(),
            owner
        );
    }
    for request in server.finish().iter().filter(|r| r.method == "POST") {
        assert_eq!(
            serde_json::from_str::<Value>(&request.body).unwrap(),
            json!({"repositories":["lib"]})
        );
    }
}

#[test]
fn github_app_flow_uses_short_lived_tokens_and_scoped_requests() {
    let server = MockServer::start(14, |method, path, _body| {
        if method == "GET" && path == "/repos/o/r/installation" {
            return (200, json!({"id":42}));
        }
        if method == "POST" && path == "/app/installations/42/access_tokens" {
            return (201, json!({"token": "inst-token-1"}));
        }
        if method == "GET" && path.starts_with("/repos/o/r/pulls?") {
            return (200, json!([]));
        }
        if method == "POST" && path == "/repos/o/r/pulls" {
            return (
                201,
                json!({"number": 7, "html_url": "https://github.com/o/r/pull/7"}),
            );
        }
        if method == "POST" && path == "/repos/o/r/check-runs" {
            return (201, json!({"id": 123}));
        }
        if method == "PATCH" && path == "/repos/o/r/check-runs/123" {
            return (200, json!({"id": 123}));
        }
        if method == "POST" && path == "/repos/o/r/issues/7/comments" {
            return (201, json!({"id": 99}));
        }
        if method == "POST" && path == "/repos/o/r/pulls/7/reviews" {
            return (200, json!({"id": 55}));
        }
        if method == "POST" && path.starts_with("/repos/o/r/statuses/") {
            return (201, json!({"id": 66}));
        }
        if method == "PUT" && path == "/repos/o/r/pulls/7/merge" {
            return (200, json!({"merged": true, "sha": "merge-sha"}));
        }
        if method == "GET" && path == "/repos/o/r/pulls/7" {
            return (
                200,
                json!({"number": 7, "head": {"sha": "abc123"}, "html_url": "https://github.com/o/r/pull/7"}),
            );
        }
        if method == "GET" && path.starts_with("/repos/o/r/pulls/7/reviews") {
            return (200, json!([{"id": 55}]));
        }
        if method == "GET" && path.starts_with("/repos/o/r/commits/abc123/check-runs") {
            return (200, json!({"total_count": 1, "check_runs": [{"id": 123}]}));
        }
        if method == "PATCH" && path == "/repos/o/r/pulls/7" {
            return (200, json!({"number": 7, "state": "closed"}));
        }
        panic!("unexpected mock request: {method} {path}");
    });
    let app = test_app(&server);

    let token = app.installation_token_for_repo("o/r").expect("token");
    assert_eq!(token, "inst-token-1");

    let pr = app
        .create_or_update_pr("o/r", "feat/T-1/x", "main", "PR title", "PR body")
        .expect("create pr");
    assert_eq!(pr["number"], 7);
    assert_eq!(pr["html_url"], "https://github.com/o/r/pull/7");

    app.create_check_run(
        "o/r",
        "orchestrator/ci",
        "abc123",
        "in_progress",
        None,
        None,
        Some("CI running"),
        Some("running"),
    )
    .expect("create check");
    app.update_check_run(
        "o/r",
        123,
        "completed",
        Some("success"),
        Some("CI passed"),
        Some("ok"),
    )
    .expect("update check");
    app.post_comment("o/r", 7, "comment").expect("comment");
    app.create_review("o/r", 7, "REQUEST_CHANGES", "adjustment needed", None)
        .expect("review");
    app.create_commit_status("o/r", "abc123", "success", "orchestrator/ci", "ok", None)
        .expect("status");
    let merged = app
        .merge_pr("o/r", 7, "abc123", Some("Merge PR #7"))
        .expect("merge");
    assert_eq!(merged["merged"], true);
    let remote = app.get_pr("o/r", 7).expect("get pr");
    assert_eq!(remote["head"]["sha"], "abc123");
    let reviews = app.list_reviews("o/r", 7).expect("reviews");
    assert_eq!(reviews.as_array().unwrap().len(), 1);
    let checks = app.list_check_runs("o/r", "abc123").expect("checks");
    assert_eq!(checks["total_count"], 1);
    app.close_pr("o/r", 7).expect("close");

    let recorded = server.finish();
    assert_eq!(recorded.len(), 14);

    // The App JWT authenticates both installation lookup and token issuance.
    assert_eq!(recorded[0].path, "/repos/o/r/installation");
    assert!(recorded[0].headers["authorization"] == recorded[1].headers["authorization"]);
    let recorded = &recorded[1..];
    let first = &recorded[0];
    assert_eq!(first.method, "POST");
    assert_eq!(first.path, "/app/installations/42/access_tokens");
    let jwt = first
        .headers
        .get("authorization")
        .expect("jwt auth")
        .trim_start_matches("Bearer ");
    let payload = jwt.split('.').nth(1).expect("jwt payload");
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .expect("decode jwt payload");
    let claims: Value = serde_json::from_slice(&decoded).expect("jwt claims json");
    assert_eq!(claims["iss"], "12345");
    assert_eq!(
        serde_json::from_str::<Value>(&first.body).unwrap(),
        json!({"repositories":["r"]})
    );

    // Remaining calls use the short-lived installation token.
    for req in &recorded[1..] {
        assert_eq!(
            req.headers.get("authorization").map(String::as_str),
            Some("Bearer inst-token-1"),
            "{} {} without installation token",
            req.method,
            req.path
        );
    }

    // PR query is encoded (branch with / does not break the head/base filter).
    let find_req = &recorded[1];
    assert_eq!(find_req.method, "GET");
    assert!(find_req.path.contains("head=o:feat%2FT-1%2Fx&base=main"));
    let create_req = &recorded[2];
    assert_eq!(create_req.method, "POST");
    assert_eq!(create_req.path, "/repos/o/r/pulls");
    let create_body: Value = serde_json::from_str(&create_req.body).unwrap();
    assert_eq!(create_body["head"], "feat/T-1/x");
    assert_eq!(create_body["base"], "main");
    assert_eq!(create_body["title"], "PR title");

    let merge_req = recorded
        .iter()
        .find(|r| r.method == "PUT" && r.path == "/repos/o/r/pulls/7/merge")
        .expect("merge call");
    let merge_body: Value = serde_json::from_str(&merge_req.body).unwrap();
    assert_eq!(merge_body["sha"], "abc123");
    assert_eq!(merge_body["merge_method"], "merge");
    assert_eq!(merge_body["commit_title"], "Merge PR #7");

    let review_req = recorded
        .iter()
        .find(|r| r.method == "POST" && r.path == "/repos/o/r/pulls/7/reviews")
        .expect("review call");
    let review_body: Value = serde_json::from_str(&review_req.body).unwrap();
    assert_eq!(review_body["event"], "REQUEST_CHANGES");
    assert_eq!(review_body["body"], "adjustment needed");
}

#[test]
fn updates_existing_pr_and_rejects_unmerged_merge_response() {
    let server = MockServer::start(5, |method, path, _body| {
        if method == "GET" && path == "/repos/o/r/installation" {
            return (200, json!({"id":42}));
        }
        if method == "POST" && path == "/app/installations/42/access_tokens" {
            return (201, json!({"token": "inst-token-2"}));
        }
        if method == "GET" && path.starts_with("/repos/o/r/pulls?") {
            return (
                200,
                json!([{"number": 9, "head": {"ref": "feat/x"}, "base": {"ref": "main"}}]),
            );
        }
        if method == "PATCH" && path == "/repos/o/r/pulls/9" {
            return (
                200,
                json!({"number": 9, "html_url": "https://github.com/o/r/pull/9"}),
            );
        }
        if method == "PUT" && path == "/repos/o/r/pulls/9/merge" {
            return (
                405,
                json!({"merged": false, "message": "Base branch was modified"}),
            );
        }
        panic!("unexpected mock request: {method} {path}");
    });
    let app = test_app(&server);
    let updated = app
        .create_or_update_pr("o/r", "feat/x", "main", "New title", "New body")
        .expect("update existing");
    assert_eq!(updated["number"], 9);
    let err = app
        .merge_pr("o/r", 9, "abc123", None)
        .expect_err("merge should fail");
    assert!(
        err.0.contains("Base branch was modified") || err.0.contains("HTTP 405"),
        "unexpected error: {}",
        err.0
    );
    let recorded = server.finish();
    let patch_req = recorded
        .iter()
        .find(|r| r.method == "PATCH" && r.path == "/repos/o/r/pulls/9")
        .expect("patch existing");
    let body: Value = serde_json::from_str(&patch_req.body).unwrap();
    assert_eq!(body["title"], "New title");
    assert_eq!(body["body"], "New body");
}

#[test]
fn rejects_invalid_private_key_and_repo_names() {
    let err = GitHubApp::from_config_for_tests(
        1,
        "not-a-key",
        Some(2),
        "https://api.github.com",
        "https://github.com",
    )
    .err()
    .expect("invalid key");
    assert!(err.0.contains("private key"));
    assert!(validate_repo("owner/repo").is_ok());
    assert!(validate_repo("owner/../repo").is_err());
    assert!(git_authorization_header("tok").starts_with("Authorization: Basic "));
}
