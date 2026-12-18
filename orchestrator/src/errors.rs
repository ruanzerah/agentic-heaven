use serde_json::{json, Value};
use std::fmt;

#[derive(Debug, Clone)]
pub struct OrchestratorError {
    pub code: String,
    pub message: String,
    pub status: u16,
}

impl OrchestratorError {
    pub fn new(code: &str, message: impl Into<String>, status: u16) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            status,
        }
    }

    pub fn as_json(&self) -> Value {
        json!({"code": self.code, "message": self.message})
    }
}

impl fmt::Display for OrchestratorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for OrchestratorError {}
