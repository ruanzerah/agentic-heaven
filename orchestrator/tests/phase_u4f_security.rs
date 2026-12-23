use orchestrator::stack;
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

struct TempRepo {
    path: PathBuf,
}

impl TempRepo {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "orch-stack-sec-{label}-{}-{}",
            std::process::id(),
            random_hex(8)
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.path.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn check_compose_cases(label: &str, cases: &[(&str, &str)], expect_reject: bool) {
    let repo = TempRepo::new(label);
    let mut failures = Vec::new();
    for (case_label, compose) in cases {
        repo.write("docker-compose.yml", compose);
        match stack::discover(&repo.path) {
            Ok(descriptor) if expect_reject => {
                failures.push(format!(
                    "{case_label}: expected validation_error, got {descriptor}"
                ));
            }
            Ok(_) => {}
            Err(err) if expect_reject && err.code != "validation_error" => {
                failures.push(format!(
                    "{case_label}: expected validation_error, got {} ({})",
                    err.code, err.message
                ));
            }
            Err(err) if !expect_reject => {
                failures.push(format!(
                    "{case_label}: expected success, got {} ({})",
                    err.code, err.message
                ));
            }
            Err(_) => {}
        }
        let _ = fs::remove_file(repo.path.join("docker-compose.yml"));
    }
    assert!(
        failures.is_empty(),
        "{label} cases failed:\n{}",
        failures.join("\n")
    );
}

fn reject_compose(label: &str, cases: &[(&str, &str)]) {
    check_compose_cases(label, cases, true);
}

fn accept_compose(label: &str, cases: &[(&str, &str)]) {
    check_compose_cases(label, cases, false);
}

fn manifest(services: Value, endpoints: Value) -> Value {
    json!({
        "version": 1,
        "services": services,
        "endpoints": endpoints
    })
}

fn endpoint(host_env: &str, port_env: &str) -> Value {
    json!({
        "service": "app",
        "host_env": host_env,
        "port_env": port_env,
        "port": 3000
    })
}

fn reject_manifest_cases(label: &str, cases: &[(String, Value)]) {
    let repo = TempRepo::new(label);
    repo.write("Dockerfile", "FROM scratch\n");
    let mut failures = Vec::new();
    for (case_label, content) in cases {
        repo.write(".agentic-heaven/stack.json", &content.to_string());
        match stack::discover(&repo.path) {
            Ok(descriptor) => {
                failures.push(format!(
                    "{case_label}: expected validation_error, got {descriptor}"
                ));
            }
            Err(err) if err.code != "validation_error" => {
                failures.push(format!(
                    "{case_label}: expected validation_error, got {} ({})",
                    err.code, err.message
                ));
            }
            Err(_) => {}
        }
    }
    assert!(
        failures.is_empty(),
        "{label} cases failed:\n{}",
        failures.join("\n")
    );
}

#[test]
fn flow_collections_in_nested_values_are_rejected() {
    reject_compose(
        "flow-nested",
        &[
            (
                "flow volumes value",
                r#"services:
  app:
    volumes: [{type: bind, source: /etc, target: /etc}]
"#,
            ),
            (
                "service flow mapping",
                r#"services:
  app: {image: example, security_opt: [seccomp:unconfined]}
"#,
            ),
            (
                "service flow mapping nested env",
                r#"services:
  app: {image: example, environment: {APP_ENV: local}}
"#,
            ),
            (
                "flow security_opt value",
                r#"services:
  app:
    security_opt: [seccomp=unconfined]
"#,
            ),
            (
                "flow security_opt mapping",
                r#"services:
  app:
    security_opt: {seccomp: unconfined}
"#,
            ),
            (
                "flow build mapping",
                r#"services:
  app:
    build: {context: ., dockerfile: Dockerfile}
"#,
            ),
            (
                "flow healthcheck mapping",
                r#"services:
  app:
    healthcheck: {test: ["CMD", "true"]}
"#,
            ),
        ],
    );
}

#[test]
fn double_quoted_yaml_escapes_are_rejected() {
    reject_compose(
        "yaml-escapes",
        &[
            (
                "escaped volume source colon",
                r#"services:
  app:
    image: example
    volumes:
      - "/etc\x3a/data"
"#,
            ),
            (
                "escaped privileged key",
                r#"services:
  app:
    image: example
    "\x70rivileged": true
"#,
            ),
            (
                "escaped network_mode key",
                r#"services:
  app:
    image: example
    "network_\x6dode": host
"#,
            ),
            (
                "escaped cap_add key",
                r#"services:
  app:
    image: example
    "\x63ap_add":
      - SYS_ADMIN
"#,
            ),
            (
                "escaped service key",
                r#"services:
  "a\x70p":
    image: example
"#,
            ),
        ],
    );
}

#[test]
fn block_scalars_and_complex_keys_are_rejected() {
    reject_compose(
        "block-scalars",
        &[
            (
                "literal block command",
                r#"services:
  app:
    image: example
    command: |
      echo hello
      echo world
"#,
            ),
            (
                "folded block command",
                r#"services:
  app:
    image: example
    command: >
      sleep 3600
"#,
            ),
            (
                "complex key syntax",
                r#"services:
  app:
    image: example
    ? complex
    : true
"#,
            ),
            (
                "explicit complex key mapping",
                r#"services:
  app:
    image: example
    ? privileged
    : true
"#,
            ),
        ],
    );
}

#[test]
fn cross_project_and_host_features_are_rejected() {
    reject_compose(
        "cross-project",
        &[
            (
                "top-level name",
                r#"name: shared-project
services:
  app:
    image: example
"#,
            ),
            (
                "volume explicit name",
                r#"services:
  app:
    image: example
    volumes:
      - data:/data
volumes:
  data:
    name: host-shared-data
"#,
            ),
            (
                "network explicit name",
                r#"services:
  app:
    image: example
    networks:
      - internal
networks:
  internal:
    name: host-shared-network
"#,
            ),
            (
                "extra_hosts",
                r#"services:
  app:
    image: example
    extra_hosts:
      - "host.internal:host-gateway"
"#,
            ),
            (
                "runtime",
                r#"services:
  app:
    image: example
    runtime: nvidia
"#,
            ),
            (
                "gpus",
                r#"services:
  app:
    image: example
    gpus: all
"#,
            ),
            (
                "storage_opt",
                r#"services:
  app:
    image: example
    storage_opt:
      size: 10G
"#,
            ),
            (
                "device_cgroup_rules",
                r#"services:
  app:
    image: example
    device_cgroup_rules:
      - "c 1:3 rwm"
"#,
            ),
            (
                "build ssh",
                r#"services:
  app:
    build:
      context: .
      ssh:
        - default
"#,
            ),
            (
                "build additional_contexts",
                r#"services:
  app:
    build:
      context: .
      additional_contexts:
        - other=../outside
"#,
            ),
            (
                "build entitlements",
                r#"services:
  app:
    build:
      context: .
      entitlements:
        - network.host
"#,
            ),
            (
                "build dockerfile_inline",
                r#"services:
  app:
    build:
      context: .
      dockerfile_inline: FROM scratch
"#,
            ),
            (
                "volume driver_opts",
                r#"services:
  app:
    image: example
    volumes:
      - data:/data
volumes:
  data:
    driver_opts:
      type: nfs
      o: addr=10.0.0.1
"#,
            ),
            (
                "devices list",
                r#"services:
  app:
    image: example
    devices:
      - /dev/kvm:/dev/kvm
"#,
            ),
            (
                "cap_add list",
                r#"services:
  app:
    image: example
    cap_add:
      - NET_ADMIN
"#,
            ),
        ],
    );
}

#[test]
fn security_opt_variants_are_restricted() {
    reject_compose(
        "security-opt-reject",
        &[
            (
                "list apparmor unconfined",
                r#"services:
  app:
    image: example
    security_opt:
      - apparmor:unconfined
"#,
            ),
            (
                "list seccomp equals unconfined",
                r#"services:
  app:
    image: example
    security_opt:
      - seccomp=unconfined
"#,
            ),
            (
                "scalar seccomp equals unconfined",
                r#"services:
  app:
    image: example
    security_opt: seccomp=unconfined
"#,
            ),
            (
                "no-new-privileges false list",
                r#"services:
  app:
    image: example
    security_opt:
      - no-new-privileges:false
"#,
            ),
            (
                "no-new-privileges false mapping",
                r#"services:
  app:
    image: example
    security_opt: no-new-privileges:false
"#,
            ),
            (
                "custom seccomp profile",
                r#"services:
  app:
    image: example
    security_opt:
      - seccomp:custom-profile
"#,
            ),
            (
                "custom apparmor profile",
                r#"services:
  app:
    image: example
    security_opt:
      - apparmor:custom-profile
"#,
            ),
            (
                "quoted unconfined profile",
                r#"services:
  app:
    image: example
    security_opt:
      - "seccomp:unconfined"
"#,
            ),
        ],
    );

    accept_compose(
        "security-opt-safe",
        &[
            (
                "no-new-privileges true list",
                r#"services:
  app:
    image: example
    security_opt:
      - no-new-privileges:true
"#,
            ),
            (
                "no-new-privileges true mapping",
                r#"services:
  app:
    image: example
    security_opt: no-new-privileges:true
"#,
            ),
        ],
    );
}

#[test]
fn env_file_paths_are_confined_to_repository() {
    reject_compose(
        "env-file-reject",
        &[
            (
                "absolute env_file",
                r#"services:
  app:
    image: example
    env_file:
      - /etc/passwd
"#,
            ),
            (
                "escaping env_file",
                r#"services:
  app:
    image: example
    env_file:
      - ../outside.env
"#,
            ),
            (
                "nested escaping env_file",
                r#"services:
  app:
    image: example
    env_file:
      - nested/../../escape.env
"#,
            ),
            (
                "home env_file",
                r#"services:
  app:
    image: example
    env_file:
      - ~/.env
"#,
            ),
            (
                "variable env_file",
                r#"services:
  app:
    image: example
    env_file:
      - $HOME/.env
"#,
            ),
        ],
    );

    accept_compose(
        "env-file-safe",
        &[
            (
                "relative env_file list",
                r#"services:
  app:
    image: example
    env_file:
      - config/app.env
"#,
            ),
            (
                "relative env_file scalar",
                r#"services:
  app:
    image: example
    env_file: config/app.env
"#,
            ),
        ],
    );
}

#[test]
fn namespace_sharing_variants_are_rejected_but_none_is_allowed() {
    reject_compose(
        "namespace-reject",
        &[
            (
                "network_mode host",
                r#"services:
  worker:
    image: example
    network_mode: host
"#,
            ),
            (
                "network_mode container",
                r#"services:
  worker:
    image: example
    network_mode: container:db
"#,
            ),
            (
                "network_mode service",
                r#"services:
  worker:
    image: example
    network_mode: service:db
"#,
            ),
            (
                "pid host",
                r#"services:
  worker:
    image: example
    pid: host
"#,
            ),
            (
                "pid container",
                r#"services:
  worker:
    image: example
    pid: container:db
"#,
            ),
            (
                "pid service",
                r#"services:
  worker:
    image: example
    pid: service:db
"#,
            ),
            (
                "ipc host",
                r#"services:
  worker:
    image: example
    ipc: host
"#,
            ),
            (
                "ipc container",
                r#"services:
  worker:
    image: example
    ipc: container:db
"#,
            ),
            (
                "ipc service",
                r#"services:
  worker:
    image: example
    ipc: service:db
"#,
            ),
            (
                "uts host",
                r#"services:
  worker:
    image: example
    uts: host
"#,
            ),
            (
                "uts container",
                r#"services:
  worker:
    image: example
    uts: container:db
"#,
            ),
            (
                "uts service",
                r#"services:
  worker:
    image: example
    uts: service:db
"#,
            ),
            (
                "userns_mode host",
                r#"services:
  worker:
    image: example
    userns_mode: host
"#,
            ),
            (
                "userns_mode container",
                r#"services:
  worker:
    image: example
    userns_mode: container:db
"#,
            ),
            (
                "userns_mode service",
                r#"services:
  worker:
    image: example
    userns_mode: service:db
"#,
            ),
            (
                "cgroup host",
                r#"services:
  worker:
    image: example
    cgroup: host
"#,
            ),
            (
                "cgroup container",
                r#"services:
  worker:
    image: example
    cgroup: container:db
"#,
            ),
            (
                "cgroup service",
                r#"services:
  worker:
    image: example
    cgroup: service:db
"#,
            ),
        ],
    );

    accept_compose(
        "namespace-none",
        &[(
            "network_mode none",
            r#"services:
  worker:
    image: example
    network_mode: none
"#,
        )],
    );
}

#[test]
fn manifest_endpoint_environment_security_is_enforced() {
    let services = json!([{"name": "app", "role": "server"}]);
    let mut cases: Vec<(String, Value)> = Vec::new();
    let markers = [
        "PASSWORD",
        "PASSWD",
        "SECRET",
        "TOKEN",
        "CREDENTIAL",
        "API_KEY",
        "PRIVATE_KEY",
    ];
    for marker in markers {
        cases.push((
            format!("host_env secret marker {marker}"),
            manifest(
                services.clone(),
                json!([endpoint(
                    &format!("PROJECT_{marker}_HOST"),
                    "PROJECT_APP_PORT"
                )]),
            ),
        ));
        cases.push((
            format!("port_env secret marker {marker}"),
            manifest(
                services.clone(),
                json!([endpoint(
                    "PROJECT_APP_HOST",
                    &format!("PROJECT_{marker}_PORT")
                )]),
            ),
        ));
    }
    let prefixes = [
        "ORCHESTRATOR_",
        "MODEL_PROXY_",
        "GITHUB_",
        "VALIDATOR_",
        "OPENBOT_",
        "REVIEWER_",
    ];
    for prefix in prefixes {
        cases.push((
            format!("host_env reserved prefix {prefix}"),
            manifest(
                services.clone(),
                json!([endpoint(
                    &format!("{prefix}DB_HOST"),
                    "PROJECT_APP_PORT"
                )]),
            ),
        ));
        cases.push((
            format!("port_env reserved prefix {prefix}"),
            manifest(
                services.clone(),
                json!([endpoint(
                    "PROJECT_APP_HOST",
                    &format!("{prefix}DB_PORT")
                )]),
            ),
        ));
    }
    let reserved_keys = [
        "NODE_PATH",
        "NPM_CONFIG_CACHE",
        "NPM_CONFIG_PREFIX",
        "NPM_CONFIG_USERCONFIG",
        "NPM_CONFIG_GLOBALCONFIG",
        "PI_CODING_AGENT_DIR",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "PATH",
        "HOME",
        "DISPLAY",
        "PROJECT_ID",
        "WORKER_ID",
        "AGENT_ID",
        "NODE_ENV",
        "NODE_OPTIONS",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
    ];
    for key in reserved_keys {
        cases.push((
            format!("host_env reserved key {key}"),
            manifest(
                services.clone(),
                json!([endpoint(key, "PROJECT_APP_PORT")]),
            ),
        ));
        cases.push((
            format!("port_env reserved key {key}"),
            manifest(
                services.clone(),
                json!([endpoint("PROJECT_APP_HOST", key)]),
            ),
        ));
    }
    cases.push((
        "endpoint unknown value field".into(),
        manifest(
            services.clone(),
            json!([{
                "service": "app",
                "host_env": "PROJECT_APP_HOST",
                "port_env": "PROJECT_APP_PORT",
                "port": 3000,
                "value": "not-allowed"
            }]),
        ),
    ));
    cases.push((
        "endpoint malformed port".into(),
        manifest(
            services.clone(),
            json!([{
                "service": "app",
                "host_env": "PROJECT_APP_HOST",
                "port_env": "PROJECT_APP_PORT",
                "port": "3000"
            }]),
        ),
    ));

    reject_manifest_cases("manifest-endpoint-security", &cases);
}

#[test]
fn stored_stack_descriptor_validation_rejects_corruption() {
    let generic = stack::generic_stack();
    assert_eq!(stack::validate_stored(&generic).unwrap(), generic);

    let valid_dockerfile = json!({
        "mode": "dockerfile",
        "dockerfile": "Dockerfile",
        "compose_file": Value::Null,
        "manifest_present": false,
        "services": [{"name": "app", "role": "other"}],
        "endpoints": []
    });
    assert_eq!(
        stack::validate_stored(&valid_dockerfile).unwrap(),
        valid_dockerfile
    );

    let valid_compose_without_manifest = json!({
        "mode": "compose",
        "dockerfile": Value::Null,
        "compose_file": "compose.yaml",
        "manifest_present": false,
        "services": [
            {"name": "db", "role": "other"},
            {"name": "web", "role": "other"}
        ],
        "endpoints": []
    });
    assert_eq!(
        stack::validate_stored(&valid_compose_without_manifest).unwrap(),
        valid_compose_without_manifest
    );

    let valid_compose = json!({
        "mode": "compose",
        "dockerfile": "Dockerfile",
        "compose_file": "docker-compose.yml",
        "manifest_present": true,
        "services": [
            {"name": "db", "role": "database"},
            {"name": "web", "role": "server"}
        ],
        "endpoints": [{
            "service": "db",
            "host_env": "PROJECT_DB_HOST",
            "port_env": "PROJECT_DB_PORT",
            "port": 5432
        }]
    });
    assert_eq!(
        stack::validate_stored(&valid_compose).unwrap(),
        valid_compose
    );

    let mut bad: Vec<(String, Value)> = Vec::new();
    bad.push(("non-object".into(), json!("generic")));
    bad.push(("missing fields".into(), json!({"mode": "generic"})));

    let mut extra_field = generic.clone();
    extra_field["extra"] = json!(true);
    bad.push(("generic extra field".into(), extra_field));

    let mut wrong_mode = generic.clone();
    wrong_mode["mode"] = json!("kubernetes");
    bad.push(("invalid mode".into(), wrong_mode));

    let mut generic_services = generic.clone();
    generic_services["services"] = json!([{"name": "app", "role": "other"}]);
    bad.push(("generic with services".into(), generic_services));

    let mut generic_dockerfile = generic.clone();
    generic_dockerfile["dockerfile"] = json!("Dockerfile");
    bad.push(("generic with dockerfile".into(), generic_dockerfile));

    let mut generic_compose = generic.clone();
    generic_compose["compose_file"] = json!("docker-compose.yml");
    bad.push(("generic with compose_file".into(), generic_compose));

    let mut generic_manifest = generic.clone();
    generic_manifest["manifest_present"] = json!(true);
    bad.push(("generic with manifest".into(), generic_manifest));

    let mut bad_dockerfile_path = valid_dockerfile.clone();
    bad_dockerfile_path["dockerfile"] = json!("nested/Dockerfile");
    bad.push(("invalid dockerfile path".into(), bad_dockerfile_path));

    let mut dockerfile_with_compose = valid_dockerfile.clone();
    dockerfile_with_compose["compose_file"] = json!("compose.yml");
    bad.push(("dockerfile with compose_file".into(), dockerfile_with_compose));

    let mut dockerfile_no_name = valid_dockerfile.clone();
    dockerfile_no_name["dockerfile"] = Value::Null;
    bad.push(("dockerfile null name".into(), dockerfile_no_name));

    let mut dockerfile_no_services = valid_dockerfile.clone();
    dockerfile_no_services["services"] = json!([]);
    bad.push(("dockerfile zero services".into(), dockerfile_no_services));

    let mut dockerfile_two_services = valid_dockerfile.clone();
    dockerfile_two_services["services"] = json!([
        {"name": "app", "role": "server"},
        {"name": "worker", "role": "other"}
    ]);
    bad.push(("dockerfile two services".into(), dockerfile_two_services));

    let mut dockerfile_no_manifest_role = valid_dockerfile.clone();
    dockerfile_no_manifest_role["services"] = json!([{"name": "app", "role": "server"}]);
    bad.push((
        "dockerfile without manifest must use other role".into(),
        dockerfile_no_manifest_role,
    ));

    let mut dockerfile_no_manifest_name = valid_dockerfile.clone();
    dockerfile_no_manifest_name["services"] = json!([{"name": "web", "role": "other"}]);
    bad.push((
        "dockerfile without manifest must name service app".into(),
        dockerfile_no_manifest_name,
    ));

    let mut dockerfile_no_manifest_endpoint = valid_dockerfile.clone();
    dockerfile_no_manifest_endpoint["endpoints"] = json!([{
        "service": "app",
        "host_env": "PROJECT_APP_HOST",
        "port_env": "PROJECT_APP_PORT",
        "port": 3000
    }]);
    bad.push((
        "dockerfile without manifest must have no endpoints".into(),
        dockerfile_no_manifest_endpoint,
    ));

    let mut compose_no_manifest_endpoint = valid_compose.clone();
    compose_no_manifest_endpoint["manifest_present"] = json!(false);
    compose_no_manifest_endpoint["services"] = json!([
        {"name": "db", "role": "other"},
        {"name": "web", "role": "other"}
    ]);
    bad.push((
        "compose without manifest must have no endpoints".into(),
        compose_no_manifest_endpoint,
    ));

    let mut compose_no_manifest_role = valid_compose.clone();
    compose_no_manifest_role["manifest_present"] = json!(false);
    compose_no_manifest_role["endpoints"] = json!([]);
    bad.push((
        "compose without manifest must use other roles".into(),
        compose_no_manifest_role,
    ));

    let mut manifest_wrong_type = valid_dockerfile.clone();
    manifest_wrong_type["manifest_present"] = json!("yes");
    bad.push(("manifest_present wrong type".into(), manifest_wrong_type));

    let mut services_wrong_type = valid_compose.clone();
    services_wrong_type["services"] = json!({});
    bad.push(("services wrong type".into(), services_wrong_type));

    let mut endpoints_wrong_type = valid_compose.clone();
    endpoints_wrong_type["endpoints"] = json!({});
    bad.push(("endpoints wrong type".into(), endpoints_wrong_type));

    let mut compose_no_file = valid_compose.clone();
    compose_no_file["compose_file"] = Value::Null;
    bad.push(("compose null file".into(), compose_no_file));

    let mut compose_bad_file = valid_compose.clone();
    compose_bad_file["compose_file"] = json!("../docker-compose.yml");
    bad.push(("compose escaping file".into(), compose_bad_file));

    let mut compose_no_services = valid_compose.clone();
    compose_no_services["services"] = json!([]);
    compose_no_services["endpoints"] = json!([]);
    bad.push(("compose zero services".into(), compose_no_services));

    let mut service_extra_field = valid_compose.clone();
    service_extra_field["services"] = json!([
        {"name": "db", "role": "database", "image": "postgres:16"}
    ]);
    service_extra_field["endpoints"] = json!([]);
    bad.push(("service extra field".into(), service_extra_field));

    let mut service_bad_role = valid_compose.clone();
    service_bad_role["services"] = json!([{"name": "db", "role": "engine"}]);
    service_bad_role["endpoints"] = json!([]);
    bad.push(("service invalid role".into(), service_bad_role));

    let mut service_bad_name = valid_compose.clone();
    service_bad_name["services"] = json!([{"name": "../db", "role": "database"}]);
    service_bad_name["endpoints"] = json!([]);
    bad.push(("service invalid name".into(), service_bad_name));

    let mut service_duplicate = valid_compose.clone();
    service_duplicate["services"] = json!([
        {"name": "db", "role": "database"},
        {"name": "db", "role": "other"}
    ]);
    service_duplicate["endpoints"] = json!([]);
    bad.push(("service duplicate name".into(), service_duplicate));

    let mut endpoint_unknown_service = valid_compose.clone();
    endpoint_unknown_service["endpoints"] = json!([{
        "service": "cache",
        "host_env": "PROJECT_CACHE_HOST",
        "port_env": "PROJECT_CACHE_PORT",
        "port": 6379
    }]);
    bad.push((
        "endpoint unknown service".into(),
        endpoint_unknown_service,
    ));

    let mut endpoint_secret = valid_compose.clone();
    endpoint_secret["endpoints"] = json!([{
        "service": "db",
        "host_env": "PROJECT_DB_PASSWORD",
        "port_env": "PROJECT_DB_PORT",
        "port": 5432
    }]);
    bad.push(("endpoint secret marker".into(), endpoint_secret));

    let mut endpoint_reserved_prefix = valid_compose.clone();
    endpoint_reserved_prefix["endpoints"] = json!([{
        "service": "db",
        "host_env": "GITHUB_DB_HOST",
        "port_env": "PROJECT_DB_PORT",
        "port": 5432
    }]);
    bad.push((
        "endpoint reserved prefix".into(),
        endpoint_reserved_prefix,
    ));

    let mut endpoint_reserved_key = valid_compose.clone();
    endpoint_reserved_key["endpoints"] = json!([{
        "service": "db",
        "host_env": "PROJECT_DB_HOST",
        "port_env": "NODE_OPTIONS",
        "port": 5432
    }]);
    bad.push(("endpoint reserved key".into(), endpoint_reserved_key));

    let mut endpoint_extra_field = valid_compose.clone();
    endpoint_extra_field["endpoints"] = json!([{
        "service": "db",
        "host_env": "PROJECT_DB_HOST",
        "port_env": "PROJECT_DB_PORT",
        "port": 5432,
        "value": "host.docker.internal"
    }]);
    bad.push(("endpoint extra field".into(), endpoint_extra_field));

    let mut endpoint_equal_env = valid_compose.clone();
    endpoint_equal_env["endpoints"] = json!([{
        "service": "db",
        "host_env": "PROJECT_DB_HOST",
        "port_env": "PROJECT_DB_HOST",
        "port": 5432
    }]);
    bad.push(("endpoint equal env".into(), endpoint_equal_env));

    let mut endpoint_duplicate_env = valid_compose.clone();
    endpoint_duplicate_env["endpoints"] = json!([
        {
            "service": "db",
            "host_env": "PROJECT_DB_HOST",
            "port_env": "PROJECT_DB_PORT",
            "port": 5432
        },
        {
            "service": "web",
            "host_env": "PROJECT_DB_HOST",
            "port_env": "PROJECT_WEB_PORT",
            "port": 8080
        }
    ]);
    bad.push(("endpoint duplicate env".into(), endpoint_duplicate_env));

    for (label, port) in [
        ("endpoint port zero", json!(0)),
        ("endpoint port too high", json!(65536)),
        ("endpoint port string", json!("5432")),
    ] {
        let mut descriptor = valid_compose.clone();
        descriptor["endpoints"] = json!([{
            "service": "db",
            "host_env": "PROJECT_DB_HOST",
            "port_env": "PROJECT_DB_PORT",
            "port": port
        }]);
        bad.push((label.into(), descriptor));
    }

    let mut failures = Vec::new();
    for (label, descriptor) in bad {
        match stack::validate_stored(&descriptor) {
            Ok(accepted) => failures.push(format!(
                "{label}: expected rejection, got {accepted}"
            )),
            Err(reason) if reason.trim().is_empty() => {
                failures.push(format!("{label}: rejected without a reason"));
            }
            Err(_) => {}
        }
    }
    assert!(
        failures.is_empty(),
        "stored descriptor cases failed:\n{}",
        failures.join("\n")
    );
}

#[test]
fn data_contexts_do_not_hide_compose_validation() {
    accept_compose(
        "data-context-accept",
        &[(
            "environment labels command depends_on and definitions",
            r#"services:
  app:
    image: example
    environment:
      NAME: example
      PATH: /usr/local/bin:/usr/bin
      APP_ENV: local
    labels:
      name: example
      path: /app
    command:
      - sh
      - -c
      - echo example
    depends_on:
      name:
        condition: service_healthy
    networks:
      backend:
        aliases:
          - app
  name:
    image: example
networks:
  backend:
volumes:
  labels:
    driver: local
"#,
        )],
    );

    reject_compose(
        "data-context-reject",
        &[
            (
                "volume definition named labels cannot hide driver_opts",
                r#"services:
  app:
    image: example
volumes:
  labels:
    driver_opts:
      type: none
"#,
            ),
            (
                "merge key inside environment data",
                r#"services:
  app:
    image: example
    environment:
      <<: common
"#,
            ),
            (
                "flow mapping inside environment data",
                r#"services:
  app:
    image: example
    environment:
      APP_CONFIG: {a: b}
"#,
            ),
            (
                "block scalar inside command list",
                r#"services:
  app:
    image: example
    command:
      - |
        echo hidden
"#,
            ),
        ],
    );
}

#[test]
fn compose_ports_publishing_is_rejected() {
    reject_compose(
        "ports-publishing",
        &[
            (
                "loopback short port",
                r#"services:
  app:
    image: example
    ports:
      - "127.0.0.1:8080:80"
"#,
            ),
            (
                "wildcard-free short port",
                r#"services:
  app:
    image: example
    ports:
      - "8080:80"
"#,
            ),
            (
                "wildcard ipv4 short port",
                r#"services:
  app:
    image: example
    ports:
      - "0.0.0.0:5432:5432"
"#,
            ),
            (
                "wildcard ipv6 short port",
                r#"services:
  app:
    image: example
    ports:
      - "[::]:8080:80"
"#,
            ),
            (
                "port range",
                r#"services:
  app:
    image: example
    ports:
      - "8000-8005:8000-8005"
"#,
            ),
            (
                "single port",
                r#"services:
  app:
    image: example
    ports:
      - "8080"
"#,
            ),
            (
                "long syntax",
                r#"services:
  app:
    image: example
    ports:
      - target: 80
        published: 8080
        protocol: tcp
"#,
            ),
        ],
    );
}

#[test]
fn symlinked_repository_root_is_rejected() {
    let real = TempRepo::new("symlink-root-target");
    real.write("docker-compose.yml", "services:\n  app:\n    image: example\n");
    let links = TempRepo::new("symlink-root-link");
    let linked_root = links.path.join("repo");
    symlink(&real.path, &linked_root).unwrap();
    let err = stack::discover(&linked_root)
        .err()
        .expect("symlinked repo root must be rejected");
    assert_eq!(err.code, "validation_error");
}

#[test]
fn safe_minimal_compose_still_discovers() {
    let repo = TempRepo::new("safe-minimal");
    repo.write(
        "docker-compose.yml",
        r#"version: "3.9"
services:
  web:
    image: nginx:1.27
    command:
      - nginx
      - -g
      - daemon off;
    environment:
      APP_ENV: local
    volumes:
      - web-data:/usr/share/nginx/html
    healthcheck:
      test:
        - CMD-SHELL
        - test -f /usr/share/nginx/html/index.html
      interval: 10s
      timeout: 3s
      retries: 2
volumes:
  web-data:
"#,
    );
    let descriptor = stack::discover(&repo.path).expect("safe compose should discover");
    assert_eq!(descriptor["mode"], "compose");
    assert_eq!(descriptor["compose_file"], "docker-compose.yml");
    assert_eq!(descriptor["manifest_present"], false);
    assert_eq!(
        descriptor["services"],
        json!([{"name": "web", "role": "other"}])
    );
    assert_eq!(descriptor["endpoints"], json!([]));
    assert_eq!(stack::validate_stored(&descriptor).unwrap(), descriptor);
}
