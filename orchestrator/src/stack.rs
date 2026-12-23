//! Project-owned worker stack discovery and validation (Phase U.4f).
//!
//! A project repository may provide its own container stack at the repository
//! root (`Dockerfile` and/or one compose file) and an optional declarative
//! manifest at `.agentic-heaven/stack.json`. Discovery is read-only, never
//! executes repository code, rejects symlinks, and fails closed on unsupported
//! or unsafe stack declarations.
//!
//! The manifest lists the stack services/containers and endpoint host/port
//! environment variable names. It cannot embed credentials or values: the host
//! value is always the service name and the port value is the declared port.
//! The platform still owns the validator (Xvfb/XFCE/scrot, deterministic
//! phases) and the agents/control plane.

use serde_json::{json, Value};
use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::errors::OrchestratorError;

const MANIFEST_REL: &str = ".agentic-heaven/stack.json";
const COMPOSE_CANDIDATES: [&str; 4] = [
    "docker-compose.yml",
    "docker-compose.yaml",
    "compose.yml",
    "compose.yaml",
];
const DOCKERFILE: &str = "Dockerfile";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_COMPOSE_BYTES: u64 = 1024 * 1024;
const MAX_DOCKERFILE_BYTES: u64 = 256 * 1024;
const MAX_SERVICES: usize = 64;
const MAX_ENDPOINTS: usize = 128;
const ROLES: [&str; 4] = ["server", "client", "database", "other"];
const SENSITIVE_ENV_MARKERS: [&str; 7] = [
    "PASSWORD",
    "PASSWD",
    "SECRET",
    "TOKEN",
    "CREDENTIAL",
    "API_KEY",
    "PRIVATE_KEY",
];
const RESERVED_ENV_PREFIXES: [&str; 6] = [
    "ORCHESTRATOR_",
    "MODEL_PROXY_",
    "GITHUB_",
    "VALIDATOR_",
    "OPENBOT_",
    "REVIEWER_",
];
const RESERVED_ENV_KEYS: &[&str] = &[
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

fn invalid(message: impl Into<String>) -> OrchestratorError {
    OrchestratorError::new("validation_error", message, 400)
}

/// The neutral stack descriptor used by projects without a repository stack
/// (and by legacy rows created before Phase U.4f).
pub fn generic_stack() -> Value {
    json!({
        "mode": "generic",
        "dockerfile": Value::Null,
        "compose_file": Value::Null,
        "manifest_present": false,
        "services": [],
        "endpoints": [],
    })
}

/// Opens the repository root as a directory without following a symlink.
/// Missing roots return `Ok(None)` for the generic fallback.
fn open_repo_root(root: &Path) -> Result<Option<File>, OrchestratorError> {
    let cpath = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| invalid("project repo_path contains a NUL byte"))?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        )
    };
    if fd >= 0 {
        return Ok(Some(unsafe { File::from_raw_fd(fd) }));
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ENOENT) => Ok(None),
        Some(libc::ELOOP) => Err(invalid(format!(
            "project repo_path must not be a symbolic link: {}",
            root.display()
        ))),
        Some(libc::ENOTDIR) => Err(invalid(format!(
            "project repo_path is not a directory: {}",
            root.display()
        ))),
        _ => Err(invalid(format!(
            "cannot inspect project repo_path {}: {err}",
            root.display()
        ))),
    }
}

/// Reads an optional regular file below an already-opened repository root,
/// walking each component with `openat` + `O_NOFOLLOW` so symlink components
/// cannot be raced or followed. Directories, special files and oversized files
/// are rejected. Missing files return `Ok(None)`.
fn read_repo_file(
    root: &File,
    rel: &str,
    max_bytes: u64,
) -> Result<Option<(String, Vec<u8>)>, OrchestratorError> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|part| part.is_empty() || *part == "." || *part == "..")
    {
        return Err(invalid(format!("stack file path is invalid: {rel}")));
    }
    let mut dir = root
        .try_clone()
        .map_err(|err| invalid(format!("cannot inspect stack file {rel}: {err}")))?;
    let (last, parents) = parts.split_last().expect("non-empty parts");
    for part in parents {
        let cpart = CString::new(*part)
            .map_err(|_| invalid(format!("stack file path is invalid: {rel}")))?;
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                cpart.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP) => Err(invalid(format!(
                    "stack file path must not contain symlinks: {rel}"
                ))),
                Some(libc::ENOTDIR) => Err(invalid(format!(
                    "stack path component is not a directory: {rel}"
                ))),
                _ => Err(invalid(format!("cannot inspect stack file {rel}: {err}"))),
            };
        }
        dir = unsafe { File::from_raw_fd(fd) };
    }
    let clast =
        CString::new(*last).map_err(|_| invalid(format!("stack file path is invalid: {rel}")))?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            clast.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ENOENT) => Ok(None),
            Some(libc::ELOOP) => Err(invalid(format!(
                "stack file path must not contain symlinks: {rel}"
            ))),
            _ => Err(invalid(format!("cannot inspect stack file {rel}: {err}"))),
        };
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file
        .metadata()
        .map_err(|err| invalid(format!("cannot inspect stack file {rel}: {err}")))?;
    if !meta.file_type().is_file() {
        return Err(invalid(format!("stack file must be a regular file: {rel}")));
    }
    if meta.len() > max_bytes {
        return Err(invalid(format!(
            "stack file exceeds {max_bytes} bytes: {rel}"
        )));
    }
    let mut bytes = Vec::new();
    let mut limited = (&file).take(max_bytes + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|err| invalid(format!("cannot read {rel}: {err}")))?;
    if bytes.len() as u64 > max_bytes {
        return Err(invalid(format!(
            "stack file exceeds {max_bytes} bytes: {rel}"
        )));
    }
    Ok(Some((rel.to_string(), bytes)))
}

fn valid_service_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn valid_env_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_uppercase() {
        return false;
    }
    chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn validate_endpoint_env(name: &str, field: &str) -> Result<(), String> {
    if !valid_env_name(name) {
        return Err(format!(
            "{field} must be an uppercase environment variable name"
        ));
    }
    if SENSITIVE_ENV_MARKERS
        .iter()
        .any(|marker| name.contains(marker))
    {
        return Err(format!(
            "{field} must not name credential/secret storage: {name}"
        ));
    }
    if RESERVED_ENV_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || RESERVED_ENV_KEYS.contains(&name)
    {
        return Err(format!(
            "{field} uses a platform-reserved environment variable: {name}"
        ));
    }
    Ok(())
}

fn parse_services(value: &Value) -> Result<Vec<Value>, String> {
    let Some(items) = value.as_array() else {
        return Err("manifest services must be an array".into());
    };
    if items.is_empty() || items.len() > MAX_SERVICES {
        return Err(format!(
            "manifest services must contain 1..{MAX_SERVICES} entries"
        ));
    }
    let mut services = Vec::with_capacity(items.len());
    let mut names = std::collections::BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!("manifest services[{index}] must be an object"));
        };
        for key in obj.keys() {
            if key != "name" && key != "role" {
                return Err(format!(
                    "manifest services[{index}] has unsupported field: {key}"
                ));
            }
        }
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("manifest services[{index}].name is required"))?;
        if !valid_service_name(name) {
            return Err(format!(
                "manifest services[{index}].name is invalid: {name}"
            ));
        }
        if !names.insert(name.to_string()) {
            return Err(format!(
                "manifest services contains duplicate service: {name}"
            ));
        }
        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("manifest services[{index}].role is required"))?;
        if !ROLES.contains(&role) {
            return Err(format!(
                "manifest services[{index}].role must be server, client, database or other"
            ));
        }
        services.push(json!({"name": name, "role": role}));
    }
    Ok(services)
}

fn parse_endpoints(value: &Value, services: &[Value]) -> Result<Vec<Value>, String> {
    let Some(items) = value.as_array() else {
        return Err("manifest endpoints must be an array".into());
    };
    if items.len() > MAX_ENDPOINTS {
        return Err(format!(
            "manifest endpoints exceeds {MAX_ENDPOINTS} entries"
        ));
    }
    let service_names: std::collections::BTreeSet<&str> = services
        .iter()
        .filter_map(|item| item.get("name").and_then(Value::as_str))
        .collect();
    let mut endpoints = Vec::with_capacity(items.len());
    let mut env_names = std::collections::BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!("manifest endpoints[{index}] must be an object"));
        };
        for key in obj.keys() {
            if !matches!(key.as_str(), "service" | "host_env" | "port_env" | "port") {
                return Err(format!(
                    "manifest endpoints[{index}] has unsupported field: {key}"
                ));
            }
        }
        let service = obj
            .get("service")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("manifest endpoints[{index}].service is required"))?;
        if !service_names.contains(service) {
            return Err(format!(
                "manifest endpoints[{index}].service refers to unknown service: {service}"
            ));
        }
        let host_env = obj
            .get("host_env")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("manifest endpoints[{index}].host_env is required"))?;
        validate_endpoint_env(host_env, &format!("manifest endpoints[{index}].host_env"))?;
        let port_env = obj
            .get("port_env")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("manifest endpoints[{index}].port_env is required"))?;
        validate_endpoint_env(port_env, &format!("manifest endpoints[{index}].port_env"))?;
        if host_env == port_env {
            return Err(format!(
                "manifest endpoints[{index}] host_env and port_env must differ"
            ));
        }
        let port = obj
            .get("port")
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("manifest endpoints[{index}].port must be an integer"))?;
        if !(1..=65535).contains(&port) {
            return Err(format!(
                "manifest endpoints[{index}].port must be between 1 and 65535"
            ));
        }
        if !env_names.insert(host_env) {
            return Err(format!(
                "manifest endpoint environment variable is duplicated: {host_env}"
            ));
        }
        if !env_names.insert(port_env) {
            return Err(format!(
                "manifest endpoint environment variable is duplicated: {port_env}"
            ));
        }
        endpoints.push(json!({
            "service": service,
            "host_env": host_env,
            "port_env": port_env,
            "port": port,
        }));
    }
    Ok(endpoints)
}

fn validate_manifest(value: &Value) -> Result<(Vec<Value>, Vec<Value>, bool), String> {
    let Some(obj) = value.as_object() else {
        return Err("stack manifest must be a JSON object".into());
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "version" | "services" | "endpoints") {
            return Err(format!("stack manifest has unsupported field: {key}"));
        }
    }
    if obj.get("version").and_then(Value::as_i64) != Some(1) {
        return Err("stack manifest version must be 1".into());
    }
    let services_value = obj
        .get("services")
        .ok_or_else(|| "stack manifest services is required".to_string())?;
    let endpoints_value = obj
        .get("endpoints")
        .ok_or_else(|| "stack manifest endpoints is required".to_string())?;
    let services = parse_services(services_value)?;
    let endpoints = parse_endpoints(endpoints_value, &services)?;
    Ok((services, endpoints, true))
}

fn validate_stored_services(services: &[Value]) -> Result<(), String> {
    let mut names = std::collections::BTreeSet::new();
    for (index, item) in services.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!("stored stack services[{index}] must be an object"));
        };
        if obj.len() != 2 || !obj.contains_key("name") || !obj.contains_key("role") {
            return Err(format!(
                "stored stack services[{index}] must contain only name and role"
            ));
        }
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("stored stack services[{index}].name invalid"))?;
        if !valid_service_name(name) || !names.insert(name.to_string()) {
            return Err(format!(
                "stored stack services[{index}].name invalid or duplicated"
            ));
        }
        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("stored stack services[{index}].role invalid"))?;
        if !ROLES.contains(&role) {
            return Err(format!("stored stack services[{index}].role invalid"));
        }
    }
    Ok(())
}

fn validate_stored_endpoints(endpoints: &[Value], services: &[Value]) -> Result<(), String> {
    let service_names: std::collections::BTreeSet<&str> = services
        .iter()
        .filter_map(|item| item.get("name").and_then(Value::as_str))
        .collect();
    let mut env_names = std::collections::BTreeSet::new();
    for (index, item) in endpoints.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!("stored stack endpoints[{index}] must be an object"));
        };
        let keys_ok = obj.len() == 4
            && ["service", "host_env", "port_env", "port"]
                .iter()
                .all(|key| obj.contains_key(*key));
        if !keys_ok {
            return Err(format!(
                "stored stack endpoints[{index}] must contain only service, host_env, port_env and port"
            ));
        }
        let service = obj
            .get("service")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("stored stack endpoints[{index}].service invalid"))?;
        if !service_names.contains(service) {
            return Err(format!(
                "stored stack endpoints[{index}].service is unknown: {service}"
            ));
        }
        let host_env = obj
            .get("host_env")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("stored stack endpoints[{index}].host_env invalid"))?;
        let port_env = obj
            .get("port_env")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("stored stack endpoints[{index}].port_env invalid"))?;
        validate_endpoint_env(
            host_env,
            &format!("stored stack endpoints[{index}].host_env"),
        )?;
        validate_endpoint_env(
            port_env,
            &format!("stored stack endpoints[{index}].port_env"),
        )?;
        if host_env == port_env {
            return Err(format!(
                "stored stack endpoints[{index}] environment variables must differ"
            ));
        }
        if !env_names.insert(host_env) || !env_names.insert(port_env) {
            return Err("stored stack endpoint environment variable is duplicated".into());
        }
        let port = obj
            .get("port")
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("stored stack endpoints[{index}].port invalid"))?;
        if !(1..=65535).contains(&port) {
            return Err(format!("stored stack endpoints[{index}].port invalid"));
        }
    }
    Ok(())
}

/// Validates a normalized stack descriptor loaded from the database. Returns
/// the descriptor unchanged when valid and a reason string otherwise (fail
/// closed in `row_to_project`).
pub fn validate_stored(value: &Value) -> Result<Value, String> {
    let Some(obj) = value.as_object() else {
        return Err("stored stack descriptor must be an object".into());
    };
    let allowed = [
        "mode",
        "dockerfile",
        "compose_file",
        "manifest_present",
        "services",
        "endpoints",
    ];
    if obj.len() != allowed.len() || !allowed.iter().all(|key| obj.contains_key(*key)) {
        return Err("stored stack descriptor fields are invalid".into());
    }
    let mode = obj
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| "stored stack mode invalid".to_string())?;
    if !matches!(mode, "generic" | "dockerfile" | "compose") {
        return Err("stored stack mode invalid".into());
    }
    let dockerfile = obj.get("dockerfile").unwrap();
    if !(dockerfile.is_null() || dockerfile.as_str() == Some(DOCKERFILE)) {
        return Err("stored stack dockerfile invalid".into());
    }
    let compose_file = obj.get("compose_file").unwrap();
    let compose_name = match compose_file.as_str() {
        Some(name) if COMPOSE_CANDIDATES.contains(&name) => Some(name),
        _ if compose_file.is_null() => None,
        _ => return Err("stored stack compose_file invalid".into()),
    };
    let manifest_present = obj
        .get("manifest_present")
        .and_then(Value::as_bool)
        .ok_or_else(|| "stored stack manifest_present invalid".to_string())?;
    let services = obj
        .get("services")
        .and_then(Value::as_array)
        .ok_or_else(|| "stored stack services invalid".to_string())?;
    let endpoints = obj
        .get("endpoints")
        .and_then(Value::as_array)
        .ok_or_else(|| "stored stack endpoints invalid".to_string())?;
    if services.len() > MAX_SERVICES || endpoints.len() > MAX_ENDPOINTS {
        return Err("stored stack exceeds limits".into());
    }
    validate_stored_services(services)?;
    validate_stored_endpoints(endpoints, services)?;
    match mode {
        "generic" => {
            if !dockerfile.is_null()
                || compose_name.is_some()
                || manifest_present
                || !services.is_empty()
                || !endpoints.is_empty()
            {
                return Err("stored generic stack must be empty".into());
            }
        }
        "dockerfile" => {
            if dockerfile.is_null() || compose_name.is_some() || services.len() != 1 {
                return Err("stored dockerfile stack is inconsistent".into());
            }
        }
        "compose" => {
            if compose_name.is_none() || services.is_empty() {
                return Err("stored compose stack is inconsistent".into());
            }
        }
        _ => unreachable!(),
    }
    if !manifest_present {
        if !endpoints.is_empty() {
            return Err("stored stack without manifest must not declare endpoints".into());
        }
        if services
            .iter()
            .any(|service| service.get("role").and_then(Value::as_str) != Some("other"))
        {
            return Err("stored stack without manifest must use role other".into());
        }
        if mode == "dockerfile" && services[0].get("name").and_then(Value::as_str) != Some("app") {
            return Err("stored dockerfile stack without manifest must declare app".into());
        }
    }
    Ok(value.clone())
}

fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut single = false;
    let mut double = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if single {
            if c == '\'' {
                single = false;
            }
        } else if double {
            if c == '\\' {
                i += 1;
            } else if c == '"' {
                double = false;
            }
        } else {
            match c {
                '\'' => single = true,
                '"' => double = true,
                '#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                    return &line[..i];
                }
                _ => {}
            }
        }
        i += 1;
    }
    line
}

fn unquote(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.len() >= 2 {
        let bytes = trimmed.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return &trimmed[1..trimmed.len() - 1];
        }
    }
    trimmed
}

fn split_mapping(content: &str) -> Option<(&str, &str)> {
    let bytes = content.as_bytes();
    let mut single = false;
    let mut double = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if single {
            if c == '\'' {
                single = false;
            }
        } else if double {
            if c == '\\' {
                i += 1;
            } else if c == '"' {
                double = false;
            }
        } else {
            match c {
                '\'' => single = true,
                '"' => double = true,
                ':' => {
                    let key = content[..i].trim();
                    if key.is_empty() {
                        return None;
                    }
                    return Some((key, content[i + 1..].trim()));
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn truthy(value: &str) -> bool {
    let normalized = unquote(value).trim().to_ascii_lowercase();
    !matches!(normalized.as_str(), "false" | "no" | "off" | "0")
}

fn valid_relative_path(value: &str) -> bool {
    let v = unquote(value).trim();
    if v.is_empty() || v.len() > 512 {
        return false;
    }
    if v.starts_with('/') || v.starts_with('~') || v.starts_with('$') || v.contains('\\') {
        return false;
    }
    if v.contains(':') || v.contains('$') {
        return false;
    }
    !v.split('/').any(|part| part == "..")
}

fn check_volume_mount_scalar(raw: &str, line_no: usize) -> Result<(), OrchestratorError> {
    let scalar = unquote(raw).trim();
    let (source, has_target) = match scalar.split_once(':') {
        Some((source, _)) => (source.trim(), true),
        None => (scalar, false),
    };
    if !has_target {
        // A single path is an anonymous volume inside the container; it never
        // binds a host path.
        if source.starts_with('/')
            && !source.contains("..")
            && !source.contains('$')
            && !source.contains('\\')
        {
            return Ok(());
        }
        return Err(invalid(format!(
            "compose line {line_no}: volume mount must use a named volume or container path: {scalar}"
        )));
    }
    if !valid_service_name(source) {
        return Err(invalid(format!(
            "compose line {line_no}: host bind mounts or external volume sources are not allowed: {scalar}"
        )));
    }
    Ok(())
}

fn reject_unsupported_syntax(
    raw: &str,
    line_no: usize,
    what: &str,
) -> Result<(), OrchestratorError> {
    let trimmed = raw.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') || trimmed.starts_with('!') {
        return Err(invalid(format!(
            "compose line {line_no}: YAML flow collections and tags are not supported in {what}"
        )));
    }
    if trimmed.starts_with('|') || trimmed.starts_with('>') {
        return Err(invalid(format!(
            "compose line {line_no}: YAML block scalar values are not supported in {what}"
        )));
    }
    if trimmed.starts_with('&') || trimmed.starts_with('*') {
        return Err(invalid(format!(
            "compose line {line_no}: YAML anchors/aliases are not supported in {what}"
        )));
    }
    if trimmed.starts_with('?') {
        return Err(invalid(format!(
            "compose line {line_no}: YAML complex keys are not supported in {what}"
        )));
    }
    Ok(())
}

fn reject_double_quoted_escapes(content: &str, line_no: usize) -> Result<(), OrchestratorError> {
    let mut single = false;
    let mut double = false;
    for byte in content.bytes() {
        let c = byte as char;
        if single {
            if c == '\'' {
                single = false;
            }
        } else if double {
            if c == '\\' {
                return Err(invalid(format!(
                    "compose line {line_no}: YAML escape sequences in double-quoted strings are not supported"
                )));
            }
            if c == '"' {
                double = false;
            }
        } else {
            match c {
                '\'' => single = true,
                '"' => double = true,
                _ => {}
            }
        }
    }
    Ok(())
}

fn security_opt_allowed(value: &str) -> bool {
    let normalized = unquote(value).trim().to_ascii_lowercase().replace(' ', "");
    normalized == "no-new-privileges:true"
}

fn check_mapping_security(key: &str, value: &str, line_no: usize) -> Result<(), OrchestratorError> {
    reject_unsupported_syntax(key, line_no, "mapping keys")?;
    reject_unsupported_syntax(value, line_no, "mapping values")?;
    let key = unquote(key).trim().to_ascii_lowercase();
    let val = unquote(value).trim();
    let lower = val.to_ascii_lowercase();
    if key == "<<" {
        return Err(invalid(format!(
            "compose line {line_no}: YAML merge keys are not supported"
        )));
    }
    match key.as_str() {
        "privileged" => {
            if truthy(val) || val.is_empty() {
                return Err(invalid(format!(
                    "compose line {line_no}: privileged containers are not allowed"
                )));
            }
        }
        "network_mode" => {
            if lower != "none" {
                return Err(invalid(format!(
                    "compose line {line_no}: network_mode must be omitted or none (host/container/service networks are rejected)"
                )));
            }
        }
        "pid" | "ipc" | "uts" | "userns" | "userns_mode" | "cgroup" | "utsns" => {
            if !matches!(lower.as_str(), "private" | "none") {
                return Err(invalid(format!(
                    "compose line {line_no}: host, cross-container or unsupported {key} is not allowed"
                )));
            }
        }
        "external" => {
            if truthy(val) || val.is_empty() {
                return Err(invalid(format!(
                    "compose line {line_no}: external networks/volumes are not allowed"
                )));
            }
        }
        "ports" => {
            return Err(invalid(format!(
                "compose line {line_no}: publishing container ports on the host is not allowed"
            )));
        }
        "extends"
        | "include"
        | "container_name"
        | "volumes_from"
        | "devices"
        | "driver_opts"
        | "cap_add"
        | "cgroup_parent"
        | "external_links"
        | "secrets"
        | "configs"
        | "name"
        | "extra_hosts"
        | "runtime"
        | "gpus"
        | "storage_opt"
        | "device_cgroup_rules"
        | "sysctls"
        | "additional_contexts"
        | "dockerfile_inline"
        | "entitlements"
        | "ssh"
        | "credential_spec"
        | "seccomp"
        | "apparmor" => {
            return Err(invalid(format!(
                "compose line {line_no}: {key} is not allowed in a project stack"
            )));
        }
        "security_opt" => {
            if !val.is_empty() && !security_opt_allowed(val) {
                return Err(invalid(format!(
                    "compose line {line_no}: security_opt must be omitted or no-new-privileges:true"
                )));
            }
        }
        "network" => {
            if lower == "host" || lower == "container" || lower.starts_with("service:") {
                return Err(invalid(format!(
                    "compose line {line_no}: host or cross-container network is not allowed"
                )));
            }
        }
        "build" => {
            if !val.is_empty() && !valid_relative_path(val) {
                return Err(invalid(format!(
                    "compose line {line_no}: build path must stay inside the repository: {val}"
                )));
            }
        }
        "env_file" => {
            if !val.is_empty() && !valid_relative_path(val) {
                return Err(invalid(format!(
                    "compose line {line_no}: {key} must stay inside the repository: {val}"
                )));
            }
        }
        "context" | "dockerfile" | "file" | "path" => {
            if !valid_relative_path(val) {
                return Err(invalid(format!(
                    "compose line {line_no}: {key} must stay inside the repository: {val}"
                )));
            }
        }
        "source" | "src" => {
            let source = lower.as_str();
            if source.starts_with('/')
                || source.starts_with('~')
                || source.starts_with('$')
                || source.starts_with("./")
                || source.starts_with("../")
                || source == "."
                || source == ".."
                || source.contains("..")
                || source.contains(':')
                || source.contains('\\')
            {
                return Err(invalid(format!(
                    "compose line {line_no}: host bind mounts or external sources are not allowed"
                )));
            }
        }
        "type" => {
            if !matches!(lower.as_str(), "volume" | "tmpfs") {
                return Err(invalid(format!(
                    "compose line {line_no}: volume type must be volume or tmpfs"
                )));
            }
        }
        _ => {}
    }
    Ok(())
}

struct ComposeContext {
    indent: usize,
    key: String,
    data: bool,
    service: bool,
}

fn data_mapping_key(section: &str, parent: Option<&ComposeContext>, key: &str) -> bool {
    let Some(parent) = parent else {
        return key.starts_with("x-");
    };
    if parent.data {
        return true;
    }
    if section == "services" {
        if parent.service {
            return matches!(
                key,
                "environment"
                    | "labels"
                    | "args"
                    | "command"
                    | "entrypoint"
                    | "depends_on"
                    | "links"
            );
        }
        if parent.key == "build" && key == "args" {
            return true;
        }
        if parent.key == "healthcheck" && key == "test" {
            return true;
        }
    } else if matches!(section, "volumes" | "networks") && parent.key != section && key == "labels"
    {
        return true;
    }
    false
}

fn parse_compose_services(file_name: &str, text: &str) -> Result<Vec<String>, OrchestratorError> {
    let mut services = Vec::new();
    let mut section = String::new();
    let mut service_indent: Option<usize> = None;
    let mut saw_services = false;
    let mut contexts: Vec<ComposeContext> = Vec::new();

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim_end_matches('\r');
        let without_comment = strip_comment(line);
        let trimmed = without_comment.trim();
        if trimmed.is_empty() || trimmed == "---" {
            continue;
        }
        let mut indent = 0usize;
        for ch in without_comment.chars() {
            match ch {
                ' ' => indent += 1,
                '\t' => {
                    return Err(invalid(format!(
                        "compose line {line_no}: tab indentation is not allowed"
                    )));
                }
                _ => break,
            }
        }
        let content = &without_comment[indent..];
        let lower_line = content.to_ascii_lowercase();
        if lower_line.contains("docker.sock")
            || lower_line.contains("/var/run/docker")
            || lower_line.contains("/run/docker")
        {
            return Err(invalid(format!(
                "compose line {line_no}: Docker socket access is not allowed"
            )));
        }
        reject_double_quoted_escapes(content, line_no)?;
        reject_unsupported_syntax(content, line_no, "compose lines")?;

        let is_list_item = content.starts_with("- ") || content.trim_end() == "-";
        let mapping = if is_list_item {
            None
        } else {
            split_mapping(content)
        };

        if indent == 0 {
            let Some((key_raw, value)) = mapping else {
                return Err(invalid(format!(
                    "compose line {line_no}: unsupported top-level syntax"
                )));
            };
            reject_unsupported_syntax(value, line_no, "top-level values")?;
            let key = unquote(key_raw).trim();
            let lower_key = key.to_ascii_lowercase();
            if !matches!(
                lower_key.as_str(),
                "services" | "networks" | "volumes" | "version"
            ) && !lower_key.starts_with("x-")
            {
                return Err(invalid(format!(
                    "compose line {line_no}: unsupported top-level key: {key}"
                )));
            }
            if matches!(lower_key.as_str(), "services" | "networks" | "volumes")
                && !value.trim().is_empty()
            {
                return Err(invalid(format!(
                    "compose line {line_no}: inline {key} mapping is not supported"
                )));
            }
            if lower_key == "services" {
                saw_services = true;
            }
            check_mapping_security(key_raw, value, line_no)?;
            section = lower_key.clone();
            service_indent = None;
            contexts.clear();
            contexts.push(ComposeContext {
                indent: 0,
                key: lower_key.clone(),
                data: lower_key.starts_with("x-"),
                service: false,
            });
            continue;
        }

        if section == "services" {
            match service_indent {
                None => {
                    if is_list_item {
                        return Err(invalid(format!(
                            "compose line {line_no}: services must be a mapping"
                        )));
                    }
                    let Some((key_raw, value)) = mapping else {
                        return Err(invalid(format!(
                            "compose line {line_no}: unsupported service syntax"
                        )));
                    };
                    reject_unsupported_syntax(value, line_no, "service definitions")?;
                    if !value.trim().is_empty() {
                        return Err(invalid(format!(
                            "compose line {line_no}: inline service definitions are not supported"
                        )));
                    }
                    let name = unquote(key_raw);
                    if !valid_service_name(name) {
                        return Err(invalid(format!(
                            "compose line {line_no}: invalid service name: {name}"
                        )));
                    }
                    if services.iter().any(|existing| existing == name) {
                        return Err(invalid(format!(
                            "compose line {line_no}: duplicate service: {name}"
                        )));
                    }
                    services.push(name.to_string());
                    service_indent = Some(indent);
                    contexts.retain(|ctx| ctx.indent < indent);
                    contexts.push(ComposeContext {
                        indent,
                        key: name.to_string(),
                        data: false,
                        service: true,
                    });
                    continue;
                }
                Some(expected) if indent == expected => {
                    if is_list_item {
                        return Err(invalid(format!(
                            "compose line {line_no}: services must be a mapping"
                        )));
                    }
                    let Some((key_raw, value)) = mapping else {
                        return Err(invalid(format!(
                            "compose line {line_no}: unsupported service syntax"
                        )));
                    };
                    reject_unsupported_syntax(value, line_no, "service definitions")?;
                    if !value.trim().is_empty() {
                        return Err(invalid(format!(
                            "compose line {line_no}: inline service definitions are not supported"
                        )));
                    }
                    let name = unquote(key_raw);
                    if !valid_service_name(name) {
                        return Err(invalid(format!(
                            "compose line {line_no}: invalid service name: {name}"
                        )));
                    }
                    if services.iter().any(|existing| existing == name) {
                        return Err(invalid(format!(
                            "compose line {line_no}: duplicate service: {name}"
                        )));
                    }
                    services.push(name.to_string());
                    contexts.retain(|ctx| ctx.indent < indent);
                    contexts.push(ComposeContext {
                        indent,
                        key: name.to_string(),
                        data: false,
                        service: true,
                    });
                    continue;
                }
                Some(expected) if indent > expected => {}
                Some(_) => {
                    return Err(invalid(format!(
                        "compose line {line_no}: inconsistent service indentation"
                    )));
                }
            }
        }

        if is_list_item {
            let rest = content[1..].trim();
            reject_unsupported_syntax(rest, line_no, "list items")?;
            if rest.is_empty() {
                return Err(invalid(format!(
                    "compose line {line_no}: empty list items are not supported"
                )));
            }
            let parent = contexts.iter().rev().find(|ctx| ctx.indent < indent);
            let parent_key = parent.map(|ctx| ctx.key.as_str());
            let parent_data = parent.map(|ctx| ctx.data).unwrap_or(false);

            if parent_key == Some("security_opt") {
                if !security_opt_allowed(rest) {
                    return Err(invalid(format!(
                        "compose line {line_no}: security_opt must be omitted or no-new-privileges:true"
                    )));
                }
                continue;
            }

            if parent_key == Some("volumes") {
                let long_syntax = split_mapping(rest).and_then(|(key_raw, value)| {
                    let key = unquote(key_raw).trim().to_ascii_lowercase();
                    matches!(
                        key.as_str(),
                        "type"
                            | "source"
                            | "target"
                            | "read_only"
                            | "consistency"
                            | "volume"
                            | "bind"
                            | "tmpfs"
                            | "nocopy"
                    )
                    .then_some((key_raw, value))
                });
                if let Some((key_raw, value)) = long_syntax {
                    check_mapping_security(key_raw, value, line_no)?;
                } else {
                    check_volume_mount_scalar(rest, line_no)?;
                }
                continue;
            }

            if matches!(parent_key, Some("env_file" | "context" | "file" | "path")) {
                if let Some((key_raw, value)) = split_mapping(rest) {
                    let key = unquote(key_raw).trim().to_ascii_lowercase();
                    if matches!(key.as_str(), "path" | "file") {
                        if !valid_relative_path(value) {
                            return Err(invalid(format!(
                                "compose line {line_no}: path must stay inside the repository: {value}"
                            )));
                        }
                        continue;
                    }
                }
                if !valid_relative_path(rest) {
                    return Err(invalid(format!(
                        "compose line {line_no}: path must stay inside the repository: {rest}"
                    )));
                }
                continue;
            }

            if parent_data {
                continue;
            }

            if let Some((key_raw, value)) = split_mapping(rest) {
                check_mapping_security(key_raw, value, line_no)?;
            }
            continue;
        }

        let Some((key_raw, value)) = mapping else {
            return Err(invalid(format!(
                "compose line {line_no}: unsupported compose syntax"
            )));
        };
        reject_unsupported_syntax(value, line_no, "mapping values")?;
        contexts.retain(|ctx| ctx.indent < indent);
        let parent = contexts.last();
        let key_lower = unquote(key_raw).trim().to_ascii_lowercase();
        let is_data = data_mapping_key(&section, parent, &key_lower);
        let parent_data = parent.map(|ctx| ctx.data).unwrap_or(false);
        if !parent_data && !is_data {
            check_mapping_security(key_raw, value, line_no)?;
        } else if parent_data || is_data {
            // Values inside data mappings (environment, labels, build args,
            // extension fields, ...) are literal data, but still reject merge
            // keys and unsupported syntax above.
            if unquote(key_raw).trim() == "<<" {
                return Err(invalid(format!(
                    "compose line {line_no}: YAML merge keys are not supported"
                )));
            }
        }
        contexts.push(ComposeContext {
            indent,
            key: key_lower,
            data: is_data,
            service: false,
        });
    }

    if !saw_services {
        return Err(invalid(format!(
            "{file_name}: compose stack must declare services"
        )));
    }
    if services.is_empty() {
        return Err(invalid(format!(
            "{file_name}: compose stack has no services"
        )));
    }
    Ok(services)
}

/// Discovers and validates the stack declared by a project repository.
///
/// - missing repository directory -> generic stack (tests/fixtures)
/// - no `Dockerfile`, compose file or manifest -> generic stack
/// - Dockerfile and/or compose plus optional manifest -> normalized descriptor
/// - invalid/unsafe manifest or compose -> `validation_error` (fail closed)
pub fn discover(repo_path: &Path) -> Result<Value, OrchestratorError> {
    let Some(root) = open_repo_root(repo_path)? else {
        return Ok(generic_stack());
    };

    let dockerfile = read_repo_file(&root, DOCKERFILE, MAX_DOCKERFILE_BYTES)?;
    let mut compose: Option<(String, String)> = None;
    for candidate in COMPOSE_CANDIDATES {
        if let Some((_, bytes)) = read_repo_file(&root, candidate, MAX_COMPOSE_BYTES)? {
            if compose.is_some() {
                return Err(invalid(
                    "project stack must provide at most one root compose file",
                ));
            }
            let text = String::from_utf8(bytes)
                .map_err(|_| invalid(format!("{candidate}: compose file must be valid UTF-8")))?;
            compose = Some((candidate.to_string(), text));
        }
    }
    let manifest = read_repo_file(&root, MANIFEST_REL, MAX_MANIFEST_BYTES)?;

    if dockerfile.is_none() && compose.is_none() && manifest.is_none() {
        return Ok(generic_stack());
    }
    if dockerfile.is_none() && compose.is_none() {
        return Err(invalid(format!(
            "{MANIFEST_REL} requires a root Dockerfile or compose file"
        )));
    }

    let compose_services = if let Some((name, text)) = &compose {
        Some(parse_compose_services(name, text)?)
    } else {
        None
    };

    let (services, endpoints, manifest_present) = if let Some((_, bytes)) = &manifest {
        let manifest_text = std::str::from_utf8(bytes)
            .map_err(|_| invalid(format!("{MANIFEST_REL} must be valid UTF-8")))?;
        let parsed: Value = serde_json::from_str(manifest_text)
            .map_err(|err| invalid(format!("{MANIFEST_REL} is not valid JSON: {err}")))?;
        let (services, endpoints, present) = validate_manifest(&parsed)
            .map_err(|reason| invalid(format!("{MANIFEST_REL}: {reason}")))?;
        if let Some(compose_names) = &compose_services {
            let manifest_names: std::collections::BTreeSet<String> = services
                .iter()
                .filter_map(|item| item.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect();
            let compose_set: std::collections::BTreeSet<String> =
                compose_names.iter().cloned().collect();
            if manifest_names != compose_set {
                let mut manifest_list: Vec<String> = manifest_names.into_iter().collect();
                let mut compose_list: Vec<String> = compose_set.into_iter().collect();
                manifest_list.sort();
                compose_list.sort();
                return Err(invalid(format!(
                    "{MANIFEST_REL}: manifest services [{}] must match compose services [{}]",
                    manifest_list.join(", "),
                    compose_list.join(", ")
                )));
            }
        } else if services.len() != 1 {
            return Err(invalid(format!(
                "{MANIFEST_REL}: Dockerfile-only stack must declare exactly one service"
            )));
        }
        (services, endpoints, present)
    } else if let Some(compose_names) = &compose_services {
        (
            compose_names
                .iter()
                .map(|name| json!({"name": name, "role": "other"}))
                .collect(),
            Vec::new(),
            false,
        )
    } else {
        (
            vec![json!({"name": "app", "role": "other"})],
            Vec::new(),
            false,
        )
    };

    Ok(json!({
        "mode": if compose.is_some() { "compose" } else { "dockerfile" },
        "dockerfile": if dockerfile.is_some() { json!(DOCKERFILE) } else { Value::Null },
        "compose_file": compose
            .as_ref()
            .map(|(name, _)| json!(name))
            .unwrap_or(Value::Null),
        "manifest_present": manifest_present,
        "services": services,
        "endpoints": endpoints,
    }))
}
