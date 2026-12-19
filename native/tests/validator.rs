#[test]
fn phase_process_requires_json_and_dropped_credentials() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_validator"))
        .arg("phase")
        .env_clear()
        .env("ORCHESTRATOR_TOKEN", "sentinel")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("sentinel"));
}
