//! Fase B: testes do adaptador GitHub App (API mockada localmente, sem rede).
//!
//! A chave RSA abaixo e sintetica, gerada exclusivamente para estes testes;
//! nao e uma credencial real e o teste apenas assina JWTs contra um servidor
//! HTTP local descartavel.

use base64::Engine as _;
use orchestrator::github::{git_authorization_header, validate_repo, GitHubApp};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

const TEST_ONLY_RSA_KEY: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQC5XODX9pESvLYL
/sDQd705/2LZ81N0znzldYBfnTY2oXyPXlOqDV7V/4b1tIOxz7eQnrfF7fVRTBlH
ObRvJYzZu4d6BakMMvKxL2efZdNj2y47Plqa+NVKOViKMruLlNJ5pGXrnyZBurjT
jJElAcgSllSayVWaQ8J8vsumS0GZeVeVndvHt0irmbTYpCDhaA+W2KHEhGebm//l
Me+0CRTZEpxYBaglA9WMJQche6DpEP64UpvsDohcKA2rsapHqRN80Q9AOdpvhNnY
1W6m/ibkaBHIgrZ/Hjk1sFU+gtZrnMR1+hwkBJBzhptqmbOYexzEgMDSvwCH0Vi9
XMw27ldNAgMBAAECggEAHowOGMEPRNt5E856l5BYDJYIBBt7sijyP71Gt9sYa1Xf
CWB14LUd3x3ib5z9RAETgv+JERMHRcvI8aoykEuLo/kp2SPUKUi/IpCJnuTgupjN
DGHY/CeMPNRpATNdoWHX8shzLGqYmyXqniBQ7hyWTGveSvjphMfsZfLqbEAEMkaa
79lEcNA8ZNQsaupDjNxnBxRjUV9wj7OtJVaX0qxqzdIUNRF+gp3uEvv97HWzS9EI
RTjpa9M47cq1bNjpdQVFWUUk7rKv/VLWt72paWbCAOlu1ohyc6BwIUK4m0q95q11
KLt/FtcGLvkCSoTMCi3M9TIHHkKAlbkNdi4p5137qQKBgQD0eVLGsSTOpBnCW3HZ
vA6MRbRYC/ODDzoWKT98dru++lx409y/QuG5XMUIVFk2vTVcEwN1qToLYKjb3/Qy
DvMfp4QvGvbD5UBG3iqZ5XsfxQt0g/0sWCpgtAiBVInQN4e2LBWsLnm/RPPvbZ8K
gzRsKV9b27UECin67NfCVpkVBQKBgQDCGh0abmr1ZxZL4iZWmO7sKZC+gxdr7PMN
Eb2r15qbtiuFo00MmfJbBi7qCFYHONt2IAu0ZDNfMXElLzhegtlMBpdXFHKgTvp+
r/g8bRPBb+gW8VQjAA1lx0sFb3p6+Rgoq/LXWy9DXC9iiZKDa1ug3Hr6nS1wI500
jb0u9YtLqQKBgQCYZvWSRaYTZ7tjLQx5VsGe8mktpi2k2x4z6HzaQ05hDMQO0sw/
MxtyKYHu4l5HQIZ+IqA6fkdgBl7dyuv5NNadOhmuH9oLXuPGCgN2stchg/3TIeD2
/vNUG4dd0GylL6jbiPntv39IHF0ROj42GHranqQCqKFcplVrRrBuRvvhXQKBgA8B
CcLjSi1SHK0c/C2xgLaMt/2iEIttM5SNDIZeEjt7J34bE3en5s4WekXpAw1n3b8R
1xXIsRfosIBZWBgmMTnpQIWgtQOjV0W3wI6bN+26AszTNtfFx0NY1nnDFkqvOqja
Mdln2Q1x8M/DJqo2AE08/dyljb+fYSWQ11Dr9iqRAoGBAKPEvIiwHa8B9Ps3sHNA
XkIqH0LD4vXMskmsKr9s4mdtOi/AQRrLZd/dW1GxF8t02Gn7jCO09SbIeE0j4QP6
v4SPf5VCy4X3ek4WUNjha06Cgj+uAMgxwEAl3cTWM/VRB575ItjwRWLbmEidB72j
Y+E38IPAUpChcqMgqjtmSzrc
-----END PRIVATE KEY-----"#;

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

struct MockServer {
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
    panic!("requisicao HTTP incompleta");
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
            addr,
            recorded,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> Vec<Recorded> {
        self.handle.take().unwrap().join().unwrap();
        self.recorded.lock().unwrap().clone()
    }
}

fn test_app(server: &MockServer) -> GitHubApp {
    GitHubApp::from_config_for_tests(
        12345,
        TEST_ONLY_RSA_KEY,
        Some(42),
        &server.addr,
        "https://github.com",
    )
    .expect("test app")
}

#[test]
fn github_app_flow_uses_short_lived_tokens_and_scoped_requests() {
    let server = MockServer::start(13, |method, path, _body| {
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
        .create_or_update_pr("o/r", "feat/T-1/x", "main", "Titulo da PR", "Corpo da PR")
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
        Some("CI em execucao"),
        Some("rodando"),
    )
    .expect("create check");
    app.update_check_run(
        "o/r",
        123,
        "completed",
        Some("success"),
        Some("CI passou"),
        Some("ok"),
    )
    .expect("update check");
    app.post_comment("o/r", 7, "comentario").expect("comment");
    app.create_review("o/r", 7, "REQUEST_CHANGES", "ajuste necessario", None)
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
    assert_eq!(recorded.len(), 13);

    // 1a chamada: JWT RS256 do App para trocar por installation token.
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
    assert!(first.body.contains("\"repositories\":[\"r\"]"));
    assert!(!first.body.contains("inst-token-1"));

    // Demais chamadas usam o installation token de curta duracao.
    for req in &recorded[1..] {
        assert_eq!(
            req.headers.get("authorization").map(String::as_str),
            Some("Bearer inst-token-1"),
            "{} {} sem installation token",
            req.method,
            req.path
        );
    }

    // Query da PR e codificada (branch com / nao quebra o filtro head/base).
    let find_req = &recorded[1];
    assert_eq!(find_req.method, "GET");
    assert!(find_req.path.contains("head=o:feat%2FT-1%2Fx&base=main"));
    let create_req = &recorded[2];
    assert_eq!(create_req.method, "POST");
    assert_eq!(create_req.path, "/repos/o/r/pulls");
    let create_body: Value = serde_json::from_str(&create_req.body).unwrap();
    assert_eq!(create_body["head"], "feat/T-1/x");
    assert_eq!(create_body["base"], "main");
    assert_eq!(create_body["title"], "Titulo da PR");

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
    assert_eq!(review_body["body"], "ajuste necessario");
}

#[test]
fn updates_existing_pr_and_rejects_unmerged_merge_response() {
    let server = MockServer::start(4, |method, path, _body| {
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
        .create_or_update_pr("o/r", "feat/x", "main", "Novo titulo", "Novo corpo")
        .expect("update existing");
    assert_eq!(updated["number"], 9);
    let err = app
        .merge_pr("o/r", 9, "abc123", None)
        .expect_err("merge should fail");
    assert!(
        err.0.contains("Base branch was modified") || err.0.contains("HTTP 405"),
        "erro inesperado: {}",
        err.0
    );
    let recorded = server.finish();
    let patch_req = recorded
        .iter()
        .find(|r| r.method == "PATCH" && r.path == "/repos/o/r/pulls/9")
        .expect("patch existing");
    let body: Value = serde_json::from_str(&patch_req.body).unwrap();
    assert_eq!(body["title"], "Novo titulo");
    assert_eq!(body["body"], "Novo corpo");
}

#[test]
fn rejects_invalid_private_key_and_repo_names() {
    let err = GitHubApp::from_config_for_tests(
        1,
        "nao-e-uma-chave",
        Some(2),
        "https://api.github.com",
        "https://github.com",
    )
    .err()
    .expect("invalid key");
    assert!(err.0.contains("chave privada"));
    assert!(validate_repo("owner/repo").is_ok());
    assert!(validate_repo("owner/../repo").is_err());
    assert!(git_authorization_header("tok").starts_with("Authorization: Basic "));
}
