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
