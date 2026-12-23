use orchestrator::service::{AuthContext, OrchestratorService};
use orchestrator::stack;
use orchestrator::util::random_hex;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

struct Fixture {
    service: OrchestratorService,
    tmp: PathBuf,
    admin: AuthContext,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

impl Fixture {
    fn new() -> Self {
        let tmp = std::env::temp_dir().join(format!(
            "orch-phase-u4f-{}-{}",
            std::process::id(),
            random_hex(6)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("orchestrator.db").to_string_lossy().to_string();
        let service = OrchestratorService::new(&db_path).unwrap();
        let admin_token = service.issue_admin_token().unwrap();
        let admin = service.authenticate(Some(&admin_token)).unwrap();
        Self {
            service,
            tmp,
            admin,
        }
    }

    fn repo(&self, project_id: &str) -> PathBuf {
        let repo = self.tmp.join(project_id);
        fs::create_dir_all(&repo).unwrap();
        repo
    }

    fn register_project(&self, project_id: &str, extra: Value) -> Value {
        let repo = self.repo(project_id);
        let mut args = json!({
            "project_id": project_id,
            "repo_path": repo.to_string_lossy(),
            "ci_config": {"cmd": "true"},
            "smoke_test_cmd": "true",
            "required_approvals": 1
        });
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        self.service
            .call_tool(&self.admin, "register_project", &args)
            .expect("register_project")
    }

    fn token(&self, project_id: &str, worker_id: &str, agent_id: &str, role: &str) -> AuthContext {
        let token = self
            .service
            .issue_worker_token(project_id, worker_id, agent_id, role, "")
            .expect("issue token");
        self.service.authenticate(Some(&token)).expect("auth")
    }

    fn ticket(&self, project_id: &str, title: &str) -> Value {
        self.service
            .call_tool(
                &self.admin,
                "create_ticket",
                &json!({
                    "project_id": project_id,
                    "payload": {
                        "type": "feature",
                        "title": title,
                        "description": "desc",
                        "acceptance_criteria": ["works"],
                        "depends_on": [],
                        "status": "ready"
                    }
                }),
            )
            .expect("create_ticket")
    }
}

fn fresh_dir(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "orch-stack-{name}-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    fs::create_dir_all(&root).unwrap();
    root
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn manifest(services: Value, endpoints: Value) -> String {
    serde_json::to_string(&json!({
        "version": 1,
        "services": services,
        "endpoints": endpoints
    }))
    .unwrap()
}

const SAFE_COMPOSE: &str = r#"
# Project-owned stack with block-style YAML only.
version: "3.9"
services:
  db:
    image: postgres:16
    environment:
      POSTGRES_DB: example
      POSTGRES_PASSWORD: local-example
    volumes:
      - db-data:/var/lib/postgresql/data
    healthcheck:
      test:
        - CMD-SHELL
        - pg_isready -U postgres
      interval: 5s
  web:
    build:
      context: .
      dockerfile: Dockerfile
    command:
      - sh
      - -c
      - sleep 3600
    depends_on:
      - db
    ports:
      - "127.0.0.1:8080:8080"
    networks:
      - backend
networks:
  backend:
volumes:
  db-data:
"#;

const COMPOSE_MANIFEST: &str = r#"{
  "version": 1,
  "services": [
    {"name": "db", "role": "database"},
    {"name": "web", "role": "server"}
  ],
  "endpoints": [
    {"service": "db", "host_env": "EXODUS_DB_HOST", "port_env": "EXODUS_DB_PORT", "port": 5432}
  ]
}"#;

#[test]
fn stack_discovery_handles_generic_dockerfile_and_compose() {
    let root = fresh_dir("safe");
    let missing = root.join("missing");
    assert_eq!(stack::discover(&missing).unwrap(), stack::generic_stack());
    assert_eq!(stack::discover(&root).unwrap(), stack::generic_stack());

    write_file(&root, "Dockerfile", "FROM scratch\n");
    let dockerfile = stack::discover(&root).unwrap();
    assert_eq!(dockerfile["mode"], "dockerfile");
    assert_eq!(dockerfile["dockerfile"], "Dockerfile");
    assert!(dockerfile["compose_file"].is_null());
    assert_eq!(dockerfile["manifest_present"], false);
    assert_eq!(
        dockerfile["services"],
        json!([{"name": "app", "role": "other"}])
    );
    assert_eq!(dockerfile["endpoints"], json!([]));

    write_file(
        &root,
        ".agentic-heaven/stack.json",
        &manifest(
            json!([{"name": "app", "role": "server"}]),
            json!([{
                "service": "app",
                "host_env": "PROJECT_APP_HOST",
                "port_env": "PROJECT_APP_PORT",
                "port": 3000
            }]),
        ),
    );
    let manifest_dockerfile = stack::discover(&root).unwrap();
    assert_eq!(manifest_dockerfile["manifest_present"], true);
    assert_eq!(
        manifest_dockerfile["services"],
        json!([{"name": "app", "role": "server"}])
    );
    assert_eq!(
        manifest_dockerfile["endpoints"],
        json!([{
            "service": "app",
            "host_env": "PROJECT_APP_HOST",
            "port_env": "PROJECT_APP_PORT",
            "port": 3000
        }])
    );

    write_file(&root, "docker-compose.yml", SAFE_COMPOSE);
    write_file(&root, ".agentic-heaven/stack.json", COMPOSE_MANIFEST);
    let compose = stack::discover(&root).unwrap();
    assert_eq!(compose["mode"], "compose");
    assert_eq!(compose["dockerfile"], "Dockerfile");
    assert_eq!(compose["compose_file"], "docker-compose.yml");
    assert_eq!(compose["manifest_present"], true);
    assert_eq!(
        compose["services"],
        json!([
            {"name": "db", "role": "database"},
            {"name": "web", "role": "server"}
        ])
    );
    assert_eq!(
        compose["endpoints"],
        json!([{
            "service": "db",
            "host_env": "EXODUS_DB_HOST",
            "port_env": "EXODUS_DB_PORT",
            "port": 5432
        }])
    );
    assert_eq!(stack::validate_stored(&compose).unwrap(), compose);

    // Without a manifest the compose services are discovered as generic roles.
    fs::remove_file(root.join(".agentic-heaven/stack.json")).unwrap();
    let compose_only = stack::discover(&root).unwrap();
    assert_eq!(compose_only["manifest_present"], false);
    assert_eq!(
        compose_only["services"],
        json!([
            {"name": "db", "role": "other"},
            {"name": "web", "role": "other"}
        ])
    );
    assert_eq!(compose_only["endpoints"], json!([]));
    assert_eq!(stack::validate_stored(&compose_only).unwrap(), compose_only);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn stack_discovery_rejects_unsafe_or_inconsistent_metadata() {
    let root = fresh_dir("reject-meta");
    let ok_manifest = manifest(
        json!([{"name": "app", "role": "server"}]),
        json!([]),
    );
    // Manifest without any stack file.
    write_file(&root, ".agentic-heaven/stack.json", &ok_manifest);
    assert_eq!(
        stack::discover(&root).unwrap_err().code,
        "validation_error"
    );
    write_file(&root, "Dockerfile", "FROM scratch\n");

    let bad_manifests = [
        ("invalid JSON", "{not json".to_string()),
        (
            "unsupported version",
            json!({
                "version": 2,
                "services": [{"name": "app", "role": "server"}],
                "endpoints": []
            })
            .to_string(),
        ),
        (
            "unknown top-level field",
            json!({
                "version": 1,
                "services": [{"name": "app", "role": "server"}],
                "endpoints": [],
                "secrets": ["x"]
            })
            .to_string(),
        ),
        (
            "empty services",
            manifest(json!([]), json!([])),
        ),
        (
            "two services on Dockerfile-only stack",
            manifest(
                json!([
                    {"name": "app", "role": "server"},
                    {"name": "worker", "role": "other"}
                ]),
                json!([]),
            ),
        ),
        (
            "duplicate service",
            manifest(
                json!([
                    {"name": "app", "role": "server"},
                    {"name": "app", "role": "other"}
                ]),
                json!([]),
            ),
        ),
        (
            "invalid role",
            manifest(json!([{"name": "app", "role": "game"}]), json!([])),
        ),
        (
            "extra service field",
            manifest(
                json!([{"name": "app", "role": "server", "image": "x"}]),
                json!([]),
            ),
        ),
        (
            "endpoint unknown service",
            manifest(
                json!([{"name": "app", "role": "server"}]),
                json!([{
                    "service": "db",
                    "host_env": "PROJECT_DB_HOST",
                    "port_env": "PROJECT_DB_PORT",
                    "port": 5432
                }]),
            ),
        ),
        (
            "endpoint lowercase env",
            manifest(
                json!([{"name": "app", "role": "server"}]),
                json!([{
                    "service": "app",
                    "host_env": "project_app_host",
                    "port_env": "PROJECT_APP_PORT",
                    "port": 3000
                }]),
            ),
        ),
        (
            "endpoint password env",
            manifest(
                json!([{"name": "app", "role": "server"}]),
                json!([{
                    "service": "app",
                    "host_env": "PROJECT_DB_PASSWORD",
                    "port_env": "PROJECT_APP_PORT",
                    "port": 3000
                }]),
            ),
        ),
        (
            "endpoint reserved prefix",
            manifest(
                json!([{"name": "app", "role": "server"}]),
                json!([{
                    "service": "app",
                    "host_env": "GITHUB_APP_HOST",
                    "port_env": "PROJECT_APP_PORT",
                    "port": 3000
                }]),
            ),
        ),
        (
            "endpoint reserved key",
            manifest(
                json!([{"name": "app", "role": "server"}]),
                json!([{
                    "service": "app",
                    "host_env": "PATH",
                    "port_env": "PROJECT_APP_PORT",
                    "port": 3000
                }]),
            ),
        ),
        (
            "endpoint invalid port",
            manifest(
                json!([{"name": "app", "role": "server"}]),
                json!([{
                    "service": "app",
                    "host_env": "PROJECT_APP_HOST",
                    "port_env": "PROJECT_APP_PORT",
                    "port": 70000
                }]),
            ),
        ),
        (
            "endpoint equal env names",
            manifest(
                json!([{"name": "app", "role": "server"}]),
                json!([{
                    "service": "app",
                    "host_env": "PROJECT_APP_HOST",
                    "port_env": "PROJECT_APP_HOST",
                    "port": 3000
                }]),
            ),
        ),
        (
            "endpoint duplicate env",
            manifest(
                json!([{"name": "app", "role": "server"}]),
                json!([
                    {
                        "service": "app",
                        "host_env": "PROJECT_APP_HOST",
                        "port_env": "PROJECT_APP_PORT",
                        "port": 3000
                    },
                    {
                        "service": "app",
                        "host_env": "PROJECT_APP_HOST",
                        "port_env": "PROJECT_OTHER_PORT",
                        "port": 3001
                    }
                ]),
            ),
        ),
    ];
    for (label, content) in bad_manifests {
        write_file(&root, ".agentic-heaven/stack.json", &content);
        let err = stack::discover(&root)
            .err()
            .unwrap_or_else(|| panic!("{label} should be rejected"));
        assert_eq!(err.code, "validation_error", "{label}");
    }

    // Compose and manifest services must match exactly.
    write_file(&root, "compose.yml", SAFE_COMPOSE);
    write_file(
        &root,
        ".agentic-heaven/stack.json",
        &manifest(json!([{"name": "db", "role": "database"}]), json!([])),
    );
    assert_eq!(
        stack::discover(&root).err().expect("mismatch").code,
        "validation_error"
    );
    // Multiple root compose files are ambiguous.
    write_file(
        &root,
        ".agentic-heaven/stack.json",
        COMPOSE_MANIFEST,
    );
    write_file(&root, "docker-compose.yml", SAFE_COMPOSE);
    assert_eq!(
        stack::discover(&root).err().expect("multiple").code,
        "validation_error"
    );
    fs::remove_file(root.join("docker-compose.yml")).unwrap();
    assert!(stack::discover(&root).is_ok());

    // Symlinked manifest paths are rejected.
    fs::remove_file(root.join(".agentic-heaven/stack.json")).unwrap();
    fs::remove_dir(root.join(".agentic-heaven")).unwrap();
    let outside = root.join("outside.json");
    write_file(&root, "outside.json", &ok_manifest);
    symlink(&outside, root.join(".agentic-heaven")).unwrap();
    assert_eq!(
        stack::discover(&root).err().expect("symlink").code,
        "validation_error"
    );
    fs::remove_file(root.join(".agentic-heaven")).unwrap();
    fs::remove_file(&outside).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn stack_compose_parser_rejects_unsafe_features() {
    let cases: [(&str, &str); 30] = [
        ("privileged true", "services:\n  app:\n    privileged: true\n"),
        ("privileged empty", "services:\n  app:\n    privileged:\n"),
        ("host network mode", "services:\n  app:\n    network_mode: host\n"),
        (
            "service network namespace",
            "services:\n  app:\n    network_mode: service:db\n",
        ),
        ("host pid", "services:\n  app:\n    pid: host\n"),
        ("container ipc", "services:\n  app:\n    ipc: container:db\n"),
        ("host uts", "services:\n  app:\n    uts: host\n"),
        ("host userns", "services:\n  app:\n    userns_mode: host\n"),
        (
            "cgroup parent",
            "services:\n  app:\n    cgroup_parent: parent\n",
        ),
        ("cap_add", "services:\n  app:\n    cap_add: SYS_ADMIN\n"),
        ("devices", "services:\n  app:\n    devices:\n      - /dev/null\n"),
        ("extends", "services:\n  app:\n    extends: other\n"),
        ("include", "services:\n  app:\n    include: other.yml\n"),
        ("container_name", "services:\n  app:\n    container_name: fixed\n"),
        ("volumes_from", "services:\n  app:\n    volumes_from:\n      - db\n"),
        ("driver_opts", "services:\n  app:\n    driver_opts:\n      x: y\n"),
        ("secrets service", "services:\n  app:\n    secrets:\n      - token\n"),
        ("configs service", "services:\n  app:\n    configs:\n      - cfg\n"),
        ("external links", "services:\n  app:\n    external_links:\n      - other\n"),
        (
            "unconfined security_opt block",
            "services:\n  app:\n    security_opt:\n      - seccomp:unconfined\n",
        ),
        (
            "unconfined security_opt scalar",
            "services:\n  app:\n    security_opt: apparmor:unconfined\n",
        ),
        ("docker socket", "services:\n  app:\n    volumes:\n      - /var/run/docker.sock:/sock\n"),
        ("absolute bind mount", "services:\n  app:\n    volumes:\n      - /etc:/host-etc\n"),
        ("parent bind mount", "services:\n  app:\n    volumes:\n      - ../outside:/data\n"),
        ("relative bind mount", "services:\n  app:\n    volumes:\n      - ./data:/data\n"),
        ("bind long syntax", "services:\n  app:\n    volumes:\n      - type: bind\n        source: ./data\n        target: /data\n"),
        ("flow volumes", "services:\n  app:\n    volumes:\n      - {type: bind, source: /etc, target: /etc}\n"),
        ("flow security_opt", "services:\n  app:\n    security_opt:\n      - [seccomp:unconfined]\n"),
        ("anchor", "services:\n  app: &anchor\n    image: x\n"),
        ("env_file outside", "services:\n  app:\n    env_file: /etc/passwd\n"),
    ];
    for (label, compose) in cases {
        let root = fresh_dir("unsafe");
        write_file(&root, "docker-compose.yml", compose);
        let err = stack::discover(&root)
            .err()
            .unwrap_or_else(|| panic!("{label} should be rejected"));
        assert_eq!(err.code, "validation_error", "{label}");
        fs::remove_dir_all(root).unwrap();
    }

    let more: [(&str, &str); 12] = [
        (
            "merge key",
            "services:\n  app:\n    <<: *defaults\n    image: x\n",
        ),
        ("alias value", "services:\n  app:\n    image: *image\n"),
        (
            "top-level anchor",
            "x-default: &default\n  image: x\nservices:\n  app:\n    image: y\n",
        ),
        ("flow services", "services: {app: {image: x}}\n"),
        (
            "flow service definition",
            "services:\n  app: {image: x}\n",
        ),
        ("flow command", "services:\n  app:\n    command: [\"sh\", \"-c\", \"true\"]\n"),
        (
            "bind context outside",
            "services:\n  app:\n    build:\n      context: ../outside\n",
        ),
        (
            "external volume",
            "services:\n  app:\n    volumes:\n      - data:/data\nvolumes:\n  data:\n    external: true\n",
        ),
        (
            "service external network",
            "services:\n  app:\n    networks:\n      default:\n        external: true\n",
        ),
        ("tab indentation", "services:\n\tapp:\n\t\timage: x\n"),
        ("top-level run", "services:\n  app:\n    image: x\nnetworks:\n  default:\n    external: true\n"),
        ("docker run socket", "services:\n  app:\n    volumes:\n      - /run/docker.sock:/sock\n"),
    ];
    for (label, compose) in more {
        let root = fresh_dir("unsafe2");
        write_file(&root, "docker-compose.yml", compose);
        let err = stack::discover(&root)
            .err()
            .unwrap_or_else(|| panic!("{label} should be rejected"));
        assert_eq!(err.code, "validation_error", "{label}");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn project_registration_persists_and_refreshes_stack() {
    let f = Fixture::new();
    let repo = f.repo("stackproj");
    write_file(&repo, "Dockerfile", "FROM scratch\n");
    write_file(
        &repo,
        ".agentic-heaven/stack.json",
        &manifest(
            json!([{"name": "app", "role": "server"}]),
            json!([{
                "service": "app",
                "host_env": "PROJECT_APP_HOST",
                "port_env": "PROJECT_APP_PORT",
                "port": 3000
            }]),
        ),
    );
    let project = f.register_project("stackproj", json!({}));
    assert_eq!(project["stack"]["mode"], "dockerfile");
    assert_eq!(
        project["stack"]["endpoints"][0]["host_env"],
        "PROJECT_APP_HOST"
    );

    let got = f
        .service
        .call_tool(&f.admin, "get_project", &json!({"project_id": "stackproj"}))
        .unwrap();
    assert_eq!(got["stack"], project["stack"]);
    let listed = f
        .service
        .call_tool(&f.admin, "list_projects", &json!({}))
        .unwrap();
    assert_eq!(listed[0]["stack"], project["stack"]);

    // Repository changes are only applied on an explicit refresh.
    write_file(&repo, "docker-compose.yml", SAFE_COMPOSE);
    write_file(&repo, ".agentic-heaven/stack.json", COMPOSE_MANIFEST);
    let before_refresh = f
        .service
        .call_tool(
            &f.admin,
            "update_project",
            &json!({"project_id": "stackproj", "smoke_test_cmd": "echo still-old"}),
        )
        .unwrap();
    assert_eq!(before_refresh["stack"]["mode"], "dockerfile");
    assert_eq!(before_refresh["smoke_test_cmd"], "echo still-old");

    let refreshed = f
        .service
        .call_tool(
            &f.admin,
            "update_project",
            &json!({"project_id": "stackproj", "refresh_stack": true}),
        )
        .unwrap();
    assert_eq!(refreshed["stack"]["mode"], "compose");
    assert_eq!(
        refreshed["stack"]["services"],
        json!([
            {"name": "db", "role": "database"},
            {"name": "web", "role": "server"}
        ])
    );
    assert_eq!(
        refreshed["stack"]["endpoints"][0]["host_env"],
        "EXODUS_DB_HOST"
    );

    // An invalid refresh fails closed and leaves the stored descriptor intact.
    write_file(
        &repo,
        "docker-compose.yml",
        "services:\n  db:\n    privileged: true\n",
    );
    let err = f
        .service
        .call_tool(
            &f.admin,
            "update_project",
            &json!({"project_id": "stackproj", "refresh_stack": true}),
        )
        .unwrap_err();
    assert_eq!(err.code, "validation_error");
    let unchanged = f
        .service
        .call_tool(&f.admin, "get_project", &json!({"project_id": "stackproj"}))
        .unwrap();
    assert_eq!(unchanged["stack"], refreshed["stack"]);

    // Legacy/empty stack rows fall back to the generic stack.
    f.service
        .db
        .with_tx(|conn| {
            conn.execute(
                "UPDATE projects SET stack_json = '' WHERE project_id = 'stackproj'",
                [],
            )
            .map_err(orchestrator::db::db_err)?;
            Ok(())
        })
        .unwrap();
    let legacy = f
        .service
        .call_tool(&f.admin, "get_project", &json!({"project_id": "stackproj"}))
        .unwrap();
    assert_eq!(legacy["stack"], stack::generic_stack());

    // Removing the stack refreshes back to generic.
    fs::remove_file(repo.join("docker-compose.yml")).unwrap();
    fs::remove_file(repo.join("Dockerfile")).unwrap();
    fs::remove_file(repo.join(".agentic-heaven/stack.json")).unwrap();
    let cleared = f
        .service
        .call_tool(
            &f.admin,
            "update_project",
            &json!({"project_id": "stackproj", "refresh_stack": true}),
        )
        .unwrap();
    assert_eq!(cleared["stack"], stack::generic_stack());

    // Stored descriptors are validated fail-closed on read.
    f.service
        .db
        .with_tx(|conn| {
            conn.execute(
                "UPDATE projects SET stack_json = '{\"mode\":\"compose\"}' WHERE project_id = 'stackproj'",
                [],
            )
            .map_err(orchestrator::db::db_err)?;
            Ok(())
        })
        .unwrap();
    let corrupted = f
        .service
        .call_tool(&f.admin, "get_project", &json!({"project_id": "stackproj"}))
        .unwrap_err();
    assert_eq!(corrupted.code, "internal_error");
    assert_eq!(corrupted.status, 500);
}

#[test]
fn ticket_and_validation_claims_deliver_project_stack() {
    let f = Fixture::new();
    let repo = f.repo("claims");
    write_file(&repo, "Dockerfile", "FROM scratch\n");
    write_file(
        &repo,
        ".agentic-heaven/stack.json",
        &manifest(
            json!([{"name": "app", "role": "server"}]),
            json!([{
                "service": "app",
                "host_env": "PROJECT_APP_HOST",
                "port_env": "PROJECT_APP_PORT",
                "port": 3000
            }]),
        ),
    );
    let project = f.register_project("claims", json!({}));
    let expected = project["stack"].clone();
    let worker = f.token("claims", "w-1", "agent-w", "worker");
    let validator = f.token("claims", "val-1", "agent-val", "validator");
    let validator2 = f.token("claims", "val-2", "agent-val-2", "validator");
    let t1 = f.ticket("claims", "one");

    let claimed = f
        .service
        .call_tool(
            &worker,
            "claim_ticket",
            &json!({"project_id": "claims", "ticket_id": t1["ticket_id"]}),
        )
        .unwrap();
    assert_eq!(claimed["stack"], expected);

    let pr = f
        .service
        .call_tool(
            &worker,
            "open_pr",
            &json!({
                "project_id": "claims",
                "ticket_id": t1["ticket_id"],
                "branch": "feat/t1",
                "title": "PR",
                "description": "d"
            }),
        )
        .unwrap();
    let pr_id = pr["pr_id"].as_str().unwrap();
    f.service
        .push_observed(&f.admin, "claims", pr_id, "sha1", "diff", false)
        .unwrap();
    f.service
        .call_tool(
            &f.admin,
            "request_validation",
            &json!({"project_id": "claims", "pr_id": pr_id}),
        )
        .unwrap();

    let validation_claim = f
        .service
        .call_tool(
            &validator,
            "claim_validation",
            &json!({"project_id": "claims"}),
        )
        .unwrap();
    assert_eq!(validation_claim["claimed"], true);
    assert_eq!(validation_claim["stack"], expected);

    let no_validation = f
        .service
        .call_tool(
            &validator2,
            "claim_validation",
            &json!({"project_id": "claims"}),
        )
        .unwrap();
    assert_eq!(no_validation["claimed"], false);
    assert_eq!(no_validation["stack"], expected);
}
