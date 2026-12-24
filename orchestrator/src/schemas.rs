use serde_json::{json, Map, Value};

pub const PROJECT_PATTERN: &str = "^[a-z0-9][a-z0-9-]{0,62}$";
pub const BRANCH_PATTERN: &str = "^feat/[a-zA-Z0-9._/-]+$";
pub(crate) const LOCAL_HEAD_PATTERN: &str = "^[0-9a-f]{40}$";
pub const CLAIM_KEY_PATTERN: &str = "^[A-Za-z0-9._:-]{8,200}$";

fn model_override_schema() -> Value {
    json!({
        "type": "object",
        "required": ["alias"],
        "additionalProperties": false,
        "properties": {
            "alias": {"type": "string", "minLength": 1, "maxLength": 64},
            "effort": {"type": "string", "minLength": 1, "maxLength": 32}
        }
    })
}

/// Manual model override policy (per role); the deterministic engine
/// applies this override before availability rules.
pub fn model_policy_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "overrides": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "worker": model_override_schema(),
                    "reviewer": model_override_schema(),
                    "validator": model_override_schema(),
                    "pm": model_override_schema()
                }
            }
        }
    })
}

fn validation_phase_schema() -> Value {
    json!({
        "type": "object",
        "required": ["name", "kind", "cmd"],
        "additionalProperties": false,
        "properties": {
            "name": {"type": "string", "minLength": 1, "maxLength": 128},
            "kind": {"enum": ["build", "lua", "server", "visual", "smoke"]},
            "cmd": {
                "oneOf": [
                    {"type": "string", "minLength": 1, "maxLength": 8192},
                    {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 64,
                        "items": {"type": "string", "maxLength": 2048}
                    }
                ]
            },
            "cwd": {"type": "string", "minLength": 1, "maxLength": 512},
            "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 7200},
            "env": {
                "type": "object",
                "maxProperties": 32,
                "additionalProperties": {"type": "string", "maxLength": 4096}
            },
            "screenshots": {"type": "boolean"}
        }
    })
}

/// Deterministic validator configuration per project; phases are
/// executed in the declared order (build/lua/server/visual/smoke).
pub fn validation_config_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "required": {"type": "boolean"},
            "phases": {
                "type": "array",
                "maxItems": 20,
                "items": validation_phase_schema()
            }
        }
    })
}

fn profile_command_schema() -> Value {
    json!({
        "oneOf": [
            {"type": "string", "minLength": 1, "maxLength": 8192},
            {
                "type": "array",
                "minItems": 1,
                "maxItems": 64,
                "items": {"type": "string", "minLength": 1, "maxLength": 2048}
            }
        ]
    })
}

fn profile_tool_list_schema() -> Value {
    let known: Vec<&str> = crate::tools::TOOL_SPECS
        .iter()
        .map(|spec| spec.name)
        .collect();
    json!({
        "type": "array",
        "maxItems": 128,
        "items": {"enum": known}
    })
}

fn database_env_schema() -> Value {
    json!({
        "type": "array",
        "maxItems": 16,
        "items": {
            "enum": [
                "WORKER_DB_HOST",
                "WORKER_DB_PORT",
                "WORKER_DB_NAME",
                "WORKER_DB_USER",
                "WORKER_DB_PASSWORD"
            ]
        }
    })
}

/// Versioned project profile body. Commands, validation phases, database
/// requirements, prompts and permission surfaces are only effective after an
/// operator approves the version and selects it for a project.
pub fn profile_schema() -> Value {
    json!({
        "type": "object",
        "required": ["display_name"],
        "additionalProperties": false,
        "properties": {
            "display_name": {"type": "string", "minLength": 1, "maxLength": 200},
            "prompts": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "worker": {"type": "string", "minLength": 1, "maxLength": 12000},
                    "reviewer": {"type": "string", "minLength": 1, "maxLength": 12000},
                    "pm": {"type": "string", "minLength": 1, "maxLength": 12000}
                }
            },
            "commands": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "build": profile_command_schema(),
                    "test": profile_command_schema(),
                    "lint": profile_command_schema(),
                    "smoke": profile_command_schema(),
                    "ci": profile_command_schema()
                }
            },
            "database": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "required": {"type": "boolean"},
                    "engine": {"type": "string", "maxLength": 64},
                    "env": database_env_schema()
                }
            },
            "validation": validation_config_schema(),
            "permissions": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "worker": profile_tool_list_schema(),
                    "reviewer": profile_tool_list_schema(),
                    "pm": profile_tool_list_schema(),
                    "validator": profile_tool_list_schema(),
                    "owner": profile_tool_list_schema()
                }
            }
        }
    })
}

pub(crate) fn profile_ref_schema() -> Value {
    json!({
        "type": "string",
        "pattern": PROJECT_PATTERN
    })
}

#[derive(Debug, Clone)]
pub struct ValidationError(pub String);

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ValidationError {}

fn pattern_matches(pattern: &str, value: &str) -> bool {
    match pattern {
        PROJECT_PATTERN => {
            let chars: Vec<char> = value.chars().collect();
            if chars.is_empty() || chars.len() > 63 {
                return false;
            }
            let first = chars[0];
            if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
                return false;
            }
            chars[1..]
                .iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        }
        CLAIM_KEY_PATTERN => {
            let size = value.len();
            (8..=200).contains(&size)
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c))
        }
        LOCAL_HEAD_PATTERN => {
            value.len() == 40
                && value
                    .bytes()
                    .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        }
        BRANCH_PATTERN => {
            let Some(rest) = value.strip_prefix("feat/") else {
                return false;
            };
            !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
        }
        _ => false,
    }
}

fn type_ok(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        _ => true,
    }
}

fn check_string_lengths(
    schema: &Map<String, Value>,
    value: &str,
    path: &str,
) -> Result<(), ValidationError> {
    let len = value.chars().count() as i64;
    if let Some(min) = schema.get("minLength").and_then(Value::as_i64) {
        if len < min {
            return Err(ValidationError(format!("{path}: minimum {min} characters")));
        }
    }
    if let Some(max) = schema.get("maxLength").and_then(Value::as_i64) {
        if len > max {
            return Err(ValidationError(format!("{path}: maximum {max} characters")));
        }
    }
    if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
        if !pattern_matches(pattern, value) {
            return Err(ValidationError(format!("{path}: invalid format")));
        }
    }
    Ok(())
}

fn check_number_bounds(
    schema: &Map<String, Value>,
    value: &Value,
    path: &str,
) -> Result<(), ValidationError> {
    let Some(num) = value.as_f64() else {
        return Ok(());
    };
    if let Some(min) = schema.get("minimum").and_then(Value::as_f64) {
        if num < min {
            return Err(ValidationError(format!("{path}: minimum {min}")));
        }
    }
    if let Some(max) = schema.get("maximum").and_then(Value::as_f64) {
        if num > max {
            return Err(ValidationError(format!("{path}: maximum {max}")));
        }
    }
    Ok(())
}

pub fn validate(schema: &Value, value: &Value, path: &str) -> Result<(), ValidationError> {
    let Some(schema_obj) = schema.as_object() else {
        return Ok(());
    };
    if let Some(expected_const) = schema_obj.get("const") {
        if value != expected_const {
            return Err(ValidationError(format!("{path}: must be {expected_const}")));
        }
    }
    if let Some(Value::Array(options)) = schema_obj.get("oneOf") {
        let matches = options
            .iter()
            .filter(|option| validate(option, value, path).is_ok())
            .count();
        if matches != 1 {
            return Err(ValidationError(format!(
                "{path}: must match exactly one allowed shape"
            )));
        }
    }
    if let Some(Value::Array(options)) = schema_obj.get("anyOf") {
        if !options
            .iter()
            .any(|option| validate(option, value, path).is_ok())
        {
            return Err(ValidationError(format!(
                "{path}: must match at least one allowed shape"
            )));
        }
    }
    if let Some(Value::Array(options)) = schema_obj.get("enum") {
        if !options.iter().any(|opt| opt == value) {
            return Err(ValidationError(format!(
                "{path}: value must be one of {}",
                serde_json::to_string(options).unwrap_or_default()
            )));
        }
    }
    if let Some(expected) = schema_obj.get("type").and_then(Value::as_str) {
        if !type_ok(value, expected) {
            return Err(ValidationError(format!("{path}: expected {expected}")));
        }
    }
    if let Some(text) = value.as_str() {
        check_string_lengths(schema_obj, text, path)?;
    }
    if value.is_number() {
        check_number_bounds(schema_obj, value, path)?;
    }
    if let Some(items) = value.as_array() {
        let len = items.len() as i64;
        if let Some(min) = schema_obj.get("minItems").and_then(Value::as_i64) {
            if len < min {
                return Err(ValidationError(format!("{path}: minimum {min} items")));
            }
        }
        if let Some(max) = schema_obj.get("maxItems").and_then(Value::as_i64) {
            if len > max {
                return Err(ValidationError(format!("{path}: maximum {max} items")));
            }
        }
        if let Some(item_schema) = schema_obj.get("items") {
            for (idx, item) in items.iter().enumerate() {
                validate(item_schema, item, &format!("{path}[{idx}]"))?;
            }
        }
    }
    if let Some(map) = value.as_object() {
        if let Some(min) = schema_obj.get("minProperties").and_then(Value::as_i64) {
            if (map.len() as i64) < min {
                return Err(ValidationError(format!("{path}: minimum {min} properties")));
            }
        }
        if let Some(max) = schema_obj.get("maxProperties").and_then(Value::as_i64) {
            if (map.len() as i64) > max {
                return Err(ValidationError(format!("{path}: maximum {max} properties")));
            }
        }
        let props = schema_obj.get("properties").and_then(Value::as_object);
        let dependencies = schema_obj
            .get("dependentRequired")
            .and_then(Value::as_object);
        let active = dependencies
            .into_iter()
            .flatten()
            .filter(|(key, _)| map.contains_key(*key))
            .map(|(_, fields)| fields);
        for required in schema_obj
            .get("required")
            .into_iter()
            .chain(active)
            .filter_map(Value::as_array)
        {
            for req in required {
                if let Some(key) = req.as_str() {
                    if !map.contains_key(key) {
                        return Err(ValidationError(format!(
                            "{path}: missing required field: {key}"
                        )));
                    }
                }
            }
        }
        if schema_obj.get("additionalProperties") == Some(&Value::Bool(false)) {
            let allowed: Vec<&String> = props.map(|p| p.keys().collect()).unwrap_or_default();
            let mut extra: Vec<&String> = map
                .keys()
                .filter(|key| !allowed.iter().any(|a| *a == *key))
                .collect();
            extra.sort();
            if !extra.is_empty() {
                let names = extra
                    .iter()
                    .map(|k| k.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(ValidationError(format!(
                    "{path}: disallowed fields: {names}"
                )));
            }
        }
        if let Some(extra_schema) = schema_obj
            .get("additionalProperties")
            .filter(|value| value.is_object())
        {
            let allowed: Vec<&String> = props.map(|p| p.keys().collect()).unwrap_or_default();
            let mut keys: Vec<&String> = map
                .keys()
                .filter(|key| !allowed.iter().any(|a| *a == *key))
                .collect();
            keys.sort();
            for key in keys {
                validate(extra_schema, &map[key], &format!("{path}.{key}"))?;
            }
        }
        if let Some(props) = props {
            for (key, sub) in props {
                if let Some(sub_value) = map.get(key) {
                    validate(sub, sub_value, &format!("{path}.{key}"))?;
                }
            }
        }
    }
    Ok(())
}

/// Validates a tool's arguments against its registered input schema;
/// returns `Ok(false)` if the tool does not exist.
pub fn validate_tool(name: &str, arguments: &Value) -> Result<bool, ValidationError> {
    match crate::tools::tool_spec(name) {
        Some(spec) => {
            validate(&spec.input_schema(), arguments, "$")?;
            Ok(true)
        }
        None => Ok(false),
    }
}
