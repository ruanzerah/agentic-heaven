#[test]
fn invalid_proxy_seed_fails_closed() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_model-proxy"))
        .env_clear()
        .env("MODEL_PROXY_CONFIG_FILE", "/dev/null")
        .env("MODEL_PROXY_DATA_DIR", "/dev/null")
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn malformed_project_map_fails_before_listening_without_echoing_input() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&dir).unwrap();
    let seed = dir.join("seed.json");
    std::fs::write(&seed, br#"{"providers":[],"aliases":{}}"#).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_model-proxy"))
        .env_clear()
        .env("MODEL_PROXY_CONFIG_FILE", seed)
        .env("MODEL_PROXY_DATA_DIR", &dir)
        .env("MODEL_PROXY_BIND", "invalid address")
        .env("MODEL_PROXY_PROJECTS", r#"{"alpha":"fixture-secret""#)
        .output()
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(out.stderr, b"Error: invalid project map\n");
}
