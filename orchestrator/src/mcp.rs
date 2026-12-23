use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::schemas::{schema_for, tool_description, PM_TOOL_NAMES, TOOL_NAMES};
use crate::service::OrchestratorService;
use crate::util::dumps;

pub const SERVER_NAME: &str = "agentic-heaven-orchestrator";
pub const SERVER_VERSION: &str = "0.1.0";
pub const PROTOCOL_VERSION: &str = "2025-03-26";

pub struct McpServer {
    service: Arc<OrchestratorService>,
}

impl McpServer {
    pub fn new(service: Arc<OrchestratorService>) -> Self {
        Self { service }
    }

    fn result(id: Value, result: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "result": result})
    }

    fn error(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
        let mut err = serde_json::Map::new();
        err.insert("code".into(), json!(code));
        err.insert("message".into(), json!(message));
        if let Some(data) = data {
            err.insert("data".into(), data);
        }
        json!({"jsonrpc": "2.0", "id": id, "error": Value::Object(err)})
    }

    pub fn handle(&self, payload: &Value, token: Option<&str>) -> Option<Value> {
        if let Value::Array(items) = payload {
            let responses: Vec<Value> = items
                .iter()
                .filter_map(|item| self.handle_one(item, token))
                .collect();
            if responses.is_empty() {
                return None;
            }
            return Some(Value::Array(responses));
        }
        self.handle_one(payload, token)
    }

    fn handle_one(&self, payload: &Value, token: Option<&str>) -> Option<Value> {
        let Some(obj) = payload.as_object() else {
            return Some(Self::error(Value::Null, -32600, "Invalid Request", None));
        };
        let id_value = obj.get("id").cloned();
        let has_id = matches!(id_value, Some(ref v) if !v.is_null());
        let id = id_value.unwrap_or(Value::Null);
        let envelope_ok = obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
            && obj.get("method").and_then(Value::as_str).is_some();
        if !envelope_ok {
            return Some(Self::error(
                if has_id { id } else { Value::Null },
                -32600,
                "Invalid Request",
                None,
            ));
        }
        let method = obj.get("method").and_then(Value::as_str).unwrap_or("");
        let params = match obj.get("params") {
            None | Some(Value::Null) => Value::Object(Default::default()),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => return Some(Self::error(id, -32602, "Invalid params", None)),
        };
        let ctx = match self.service.authenticate(token) {
            Ok(ctx) => ctx,
            Err(exc) => {
                if !has_id {
                    return None;
                }
                return Some(Self::error(id, -32001, &exc.message, Some(exc.as_json())));
            }
        };
        match method {
            "notifications/initialized" | "notifications/cancelled" => None,
            "initialize" => {
                let version = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(PROTOCOL_VERSION);
                Some(Self::result(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {"listChanged": false}},
                        "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
                    }),
                ))
            }
            "ping" => Some(Self::result(id, json!({}))),
            "tools/list" => {
                let mut names: Vec<&str> = TOOL_NAMES.to_vec();
                if ctx.role == "pm" {
                    names.extend(PM_TOOL_NAMES);
                }
                let tools: Vec<Value> = names
                    .iter()
                    .map(|name| {
                        json!({
                            "name": name,
                            "description": tool_description(name),
                            "inputSchema": schema_for(name).unwrap_or_else(|| json!({"type": "object"})),
                        })
                    })
                    .collect();
                Some(Self::result(id, json!({"tools": tools})))
            }
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return Some(Self::error(id, -32602, "Invalid params", None));
                };
                let arguments = match params.get("arguments") {
                    None | Some(Value::Null) => json!({}),
                    Some(v @ Value::Object(_)) => v.clone(),
                    Some(_) => return Some(Self::error(id, -32602, "Invalid params", None)),
                };
                match self.service.call_tool(&ctx, name, &arguments) {
                    Ok(output) => {
                        let structured = if output.is_object() {
                            output.clone()
                        } else {
                            json!({"result": output})
                        };
                        Some(Self::result(
                            id,
                            json!({
                                "content": [{"type": "text", "text": dumps(&output)}],
                                "structuredContent": structured,
                                "isError": false,
                            }),
                        ))
                    }
                    Err(exc) => Some(Self::result(
                        id,
                        json!({
                            "content": [{"type": "text", "text": dumps(&exc.as_json())}],
                            "isError": true,
                        }),
                    )),
                }
            }
            other => Some(Self::error(
                id,
                -32601,
                &format!("Method not found: {other}"),
                None,
            )),
        }
    }
}

fn token_from_headers(headers: &HashMap<String, String>) -> Option<String> {
    if let Some(auth) = headers.get("authorization") {
        let t = auth.trim();
        if t.get(..7)
            .map(|prefix| prefix.eq_ignore_ascii_case("bearer "))
            .unwrap_or(false)
        {
            return Some(t[7..].trim().to_string());
        }
    }
    headers.get("x-orchestrator-token").cloned()
}

fn write_response(stream: &mut TcpStream, status: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

fn handle_connection(mut stream: TcpStream, server: &McpServer) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let raw_path = parts.next().unwrap_or("/").to_string();
    let path = raw_path.split('?').next().unwrap_or("/").to_string();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if length > 16 * 1024 * 1024 {
        write_response(
            &mut stream,
            "413 Payload Too Large",
            b"{\"error\": \"too_large\"}",
        );
        return;
    }
    let mut body = vec![0u8; length];
    if length > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }
    match method.as_str() {
        "GET" => {
            if path == "/health" || path == "/healthz" {
                write_response(&mut stream, "200 OK", b"{\"status\": \"ok\"}");
            } else {
                write_response(&mut stream, "404 Not Found", b"{\"error\": \"not_found\"}");
            }
        }
        "POST" => {
            if path != "/mcp" && path != "/rpc" && path != "/" {
                write_response(&mut stream, "404 Not Found", b"{\"error\": \"not_found\"}");
                return;
            }
            let payload: Value = match serde_json::from_slice(&body) {
                Ok(value) => value,
                Err(_) => {
                    let resp = McpServer::error(Value::Null, -32700, "Parse error", None);
                    write_response(&mut stream, "400 Bad Request", dumps(&resp).as_bytes());
                    return;
                }
            };
            let token = token_from_headers(&headers);
            match server.handle(&payload, token.as_deref()) {
                None => write_response(&mut stream, "202 Accepted", b""),
                Some(resp) => write_response(&mut stream, "200 OK", dumps(&resp).as_bytes()),
            }
        }
        _ => write_response(&mut stream, "404 Not Found", b"{\"error\": \"not_found\"}"),
    }
}

pub fn serve_listener(
    listener: TcpListener,
    service: Arc<OrchestratorService>,
) -> std::io::Result<()> {
    let server = Arc::new(McpServer::new(service));
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            continue;
        };
        let server = Arc::clone(&server);
        thread::spawn(move || handle_connection(stream, &server));
    }
    Ok(())
}

pub fn serve_http(service: Arc<OrchestratorService>, host: &str, port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind((host, port))?;
    println!("orchestrator MCP at http://{host}:{port}/mcp");
    serve_listener(listener, service)
}
