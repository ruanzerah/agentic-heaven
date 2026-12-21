#[test]
fn rejects_incomplete_worker_config() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_worker"))
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid configuration"));
}
