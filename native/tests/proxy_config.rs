use serde_json::{json, Value};
use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn json_env(v: &Value) -> String {
    v.to_string()
}

// Run the rejection matrix against the binary. A regression that starts serving
// must fail promptly instead of hanging the suite.
fn reject_raw(tokens: &str, policies: &str, extra: &[(&str, &str)], expected_error: Option<&str>) {
    let dir = std::env::temp_dir().join(format!("proxy-config-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let seed = dir.join("seed.json");
    std::fs::write(&seed, r#"{"providers":[],"aliases":{}}"#).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_model-proxy"));
    command
        .env_clear()
        .env("MODEL_PROXY_CONFIG_FILE", &seed)
        .env("MODEL_PROXY_DATA_DIR", &dir)
        .env("MODEL_PROXY_BIND", "127.0.0.1")
        .env("MODEL_PROXY_ADMIN_TOKEN", "fixture-admin")
        .env("MODEL_PROXY_PROJECT_TOKENS", tokens)
        .env("MODEL_PROXY_PROJECTS", policies)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in extra {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            panic!(
                "proxy did not reject configuration within 5s (stdout={:?}, stderr={:?})",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8(out.stderr).unwrap();
    match expected_error {
        Some(expected) => assert_eq!(stderr, expected),
        None => {
            let message = stderr
                .strip_prefix("Error: ")
                .and_then(|s| s.strip_suffix('\n'))
                .unwrap_or("");
            assert!(
                matches!(
                    message,
                    "invalid project map"
                        | "invalid project policy"
                        | "invalid project token"
                        | "invalid project token source"
                        | "invalid project limit"
                        | "invalid project limits"
                ),
                "unexpected stderr: {stderr:?}"
            );
        }
    }
}

fn reject(tokens: Value, policies: Value) {
    reject_raw(&json_env(&tokens), &json_env(&policies), &[], None);
}

#[test]
fn invalid_ambiguous_5xx_modes_fail_startup_without_echoing_the_value() {
    for mode in ["", "true", "fixture-secret"] {
        reject_raw(
            "{}",
            "{}",
            &[("MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX", mode)],
            Some("Error: invalid MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX\n"),
        );
    }
}

#[test]
fn required_project_authentication_rejects_missing_projects_and_invalid_modes() {
    reject_raw(
        "{}",
        "{}",
        &[("MODEL_PROXY_REQUIRE_PROJECT_TOKEN", "1")],
        None,
    );
    for mode in ["", "true", "fixture-secret"] {
        reject_raw(
            &json!({"alpha": "fixture-project"}).to_string(),
            "{}",
            &[("MODEL_PROXY_REQUIRE_PROJECT_TOKEN", mode)],
            None,
        );
    }
}

#[test]
fn malformed_maps_fail_startup_without_disclosing_their_contents() {
    for raw in [
        r#"{"alpha":"fixture-secret""#,
        r#"["fixture-secret"]"#,
        r#""fixture-secret""#,
        "null",
    ] {
        reject_raw(raw, "{}", &[], None);
        reject_raw("{}", raw, &[], None);
    }
}

#[test]
fn project_ids_cannot_escape_their_usage_namespace() {
    let token = "fixture-project";
    for id in [
        "",
        "Alpha",
        "alpha-UP",
        "-a",
        "_a",
        ".a",
        "../a",
        "a b",
        "é",
        &"a".repeat(64),
    ] {
        reject(json!({id: token}), json!({}));
    }
}

#[test]
fn project_credentials_are_unique_explicit_and_distinct_from_reserved_values() {
    let token = "fixture-project";
    let admin = "fixture-admin";
    for value in [
        json!(123),
        json!(null),
        json!(""),
        json!("a b"),
        json!("a\nb"),
        json!("é"),
        json!("x".repeat(1025)),
        json!(admin),
        json!("local"),
    ] {
        reject(json!({"alpha": value}), json!({}));
    }
    reject(json!({"alpha": token, "beta": token}), json!({}));
    reject(
        json!({"alpha": token}),
        json!({"alpha": {"token": "fixture-inline"}}),
    );
    reject(json!({}), json!({"alpha": {"budget_usd": 1}}));
    for value in [
        json!(null),
        json!([]),
        json!(token),
        json!({"token": token, "extra": "fixture-secret"}),
    ] {
        reject(json!({}), json!({"alpha": value}));
    }
    for value in [json!(null), json!([])] {
        reject(json!({"alpha": token}), json!({"alpha": value}));
    }
}

#[test]
fn invalid_project_limits_fail_startup() {
    let token = "fixture-project";
    let fields = [
        (
            "rate_limit_rpm",
            vec![
                json!(-1),
                json!(0),
                json!(0.0009),
                json!(1_000_000_001),
                json!(null),
                json!(true),
                json!("fixture-secret"),
            ],
        ),
        (
            "max_concurrent",
            vec![
                json!(-1),
                json!(0),
                json!(1.5),
                json!(1_000_001),
                json!(null),
                json!(true),
                json!("fixture-secret"),
            ],
        ),
    ];
    for (field, bounds) in fields {
        for value in bounds {
            let mut policy = serde_json::Map::new();
            policy.insert("token".into(), json!(token));
            policy.insert(field.into(), value);
            reject(json!({}), json!({"alpha": Value::Object(policy)}));
        }
    }
    for value in [json!(-0.01), json!(0), json!("fixture-secret")] {
        reject_raw(
            "{}",
            &json!({"alpha": {"budget_usd": value}}).to_string(),
            &[],
            Some("Error: invalid project policy\n"),
        );
    }
}
