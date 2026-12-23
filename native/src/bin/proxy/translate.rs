use super::*;

#[test]
fn terminal_failure_completes_sse_once() {
    let mut chat = Chat::new("test");
    let event =
        json!({"type":"response.failed","response":{"error":{"message":"private details"}}});
    let chunk = chat.event(&event).unwrap();
    assert!(chunk.contains("\"finish_reason\":\"stop\""));
    assert!(chunk.contains("\"error\":"));
    assert!(!chunk.contains("private details"));
    assert!(chunk.ends_with("data: [DONE]\n\n"));
    assert!(chat.event(&event).unwrap().is_empty());
    assert!(chat.failed);
}

#[test]
fn missing_usage_is_not_reported() {
    let mut chat = Chat::new("test");
    let chunk = chat
        .event(&json!({"type":"response.completed","response":{}}))
        .unwrap();
    assert!(!chunk.contains("\"usage\""));
    let completion = chat.finish();
    assert!(completion.get("usage").is_none());
    assert!(response_object(&completion, "test").get("usage").is_none());
}

fn plain(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_owned();
    }
    v.as_array()
        .into_iter()
        .flatten()
        .map(|part| text(part, "text"))
        .collect()
}
fn tool_output(v: &Value, chat: bool) -> String {
    if let Some(s) = v.as_str() {
        return s.to_owned();
    }
    if chat && v.is_array() {
        let content = plain(v);
        if !content.is_empty() {
            return content;
        }
    }
    v.to_string()
}
fn messages(body: &Value) -> Value {
    let mut result = vec![];
    if let Some(sys) = body["instructions"].as_str() {
        result.push(json!({"role":"system","content":sys}))
    }
    if let Some(s) = body["input"].as_str() {
        result.push(json!({"role":"user","content":s}))
    }
    for item in body["input"].as_array().into_iter().flatten() {
        result.push(match text(item,"type"){
            "function_call_output"=>json!({"role":"tool","tool_call_id":item["call_id"],"content":tool_output(&item["output"],false)}),
            "function_call"=>json!({"role":"assistant","content":null,"tool_calls":[{"id":item["call_id"],"type":"function","function":{"name":item["name"],"arguments":item["arguments"]}}]}),
            "reasoning"=>continue,
            _=>json!({"role":item["role"].as_str().unwrap_or("user"),"content":plain(&item["content"])})
        })
    }
    json!(result)
}
fn input(body: &Value, out: &mut Value) {
    let mut items = vec![];
    let mut instructions = vec![];
    for m in body["messages"].as_array().into_iter().flatten() {
        match text(m,"role"){
            "system"|"developer"=>instructions.push(plain(&m["content"])),
            "tool"=>items.push(json!({"type":"function_call_output","call_id":m["tool_call_id"],"output":tool_output(&m["content"],true)})),
            role=>{
                if !m["content"].is_null(){
                    let mut parts=vec![];
                    let ty=if role=="assistant"{"output_text"}else{"input_text"};
                    if let Some(s)=m["content"].as_str(){parts.push(json!({"type":ty,"text":s}))}
                    for part in m["content"].as_array().into_iter().flatten(){
                        if part["type"]=="image_url"{parts.push(json!({"type":"input_image","image_url":part["image_url"]["url"]}))}
                        else if part["text"].is_string(){parts.push(json!({"type":ty,"text":part["text"]}))}
                    }
                    items.push(json!({"role":role,"type":"message","content":parts}))
                }
                for call in m["tool_calls"].as_array().into_iter().flatten(){
                    items.push(json!({"type":"function_call","call_id":call["id"],"name":call["function"]["name"],"arguments":call["function"]["arguments"]}))
                }
            }
        }
    }
    out["input"] = json!(items);
    out["instructions"] = json!(instructions.join("\n\n"));
}
fn tool(t: &Value, to_responses: bool) -> Value {
    if t["type"] != "function" {
        return t.clone();
    }
    if to_responses {
        let mut f = t["function"].clone();
        if f.is_object() {
            f["type"] = json!("function")
        }
        f
    } else {
        let mut f = t.clone();
        f.as_object_mut().unwrap().remove("type");
        json!({"type":"function","function":f})
    }
}
pub fn prepare(body: &Value, t: &Value, responses: bool, wire: bool, budget: bool) -> Value {
    let mut out = if responses == wire {
        body.clone()
    } else {
        json!({})
    };
    out["model"] = t["model"].clone();
    let effort = if responses {
        body["reasoning"]["effort"].as_str()
    } else {
        body["reasoning_effort"].as_str()
    }
    .or(t["effort"].as_str());
    if let Some(e) = effort {
        if wire {
            if !out["reasoning"].is_object() {
                out["reasoning"] = json!({})
            }
            out["reasoning"]["effort"] = json!(e)
        } else {
            out["reasoning_effort"] = json!(e)
        }
    }
    if responses != wire {
        for k in [
            "temperature",
            "top_p",
            "parallel_tool_calls",
            "metadata",
            "user",
        ] {
            if let Some(v) = body.get(k) {
                out[k] = v.clone()
            }
        }
        if let Some(list) = body["tools"].as_array() {
            out["tools"] = Value::Array(list.iter().map(|t| tool(t, wire)).collect())
        }
        if let Some(choice) = body.get("tool_choice") {
            out["tool_choice"] = tool(choice, wire)
        }
        if wire {
            input(body, &mut out);
            out["stream"] = json!(true);
            out["store"] = json!(false);
            if let Some(n) = body.get("max_completion_tokens").or(body.get("max_tokens")) {
                out["max_output_tokens"] = n.clone()
            }
        } else {
            out["messages"] = messages(body);
            out["stream"] = json!(false);
            if let Some(n) = body.get("max_output_tokens") {
                out["max_tokens"] = n.clone()
            }
        }
    }
    if !wire && budget && out["stream"] == true {
        if !out["stream_options"].is_object() {
            out["stream_options"] = json!({})
        }
        out["stream_options"]["include_usage"] = json!(true);
    }
    out
}
pub struct Chat {
    created: i64,
    id: String,
    model: String,
    content: String,
    tools: Vec<Value>,
    ids: Vec<String>,
    usage: Value,
    incomplete: Option<&'static str>,
    pub done: bool,
    pub failed: bool,
}
impl Chat {
    pub fn new(model: &str) -> Self {
        Self {
            id: format!("chatcmpl-{}", uuid::Uuid::new_v4()),
            created: chrono::Utc::now().timestamp(),
            model: model.into(),
            content: String::new(),
            tools: vec![],
            ids: vec![],
            usage: Value::Null,
            incomplete: None,
            done: false,
            failed: false,
        }
    }
    fn reason(&self) -> &str {
        if let Some(reason) = self.incomplete {
            reason
        } else if self.tools.is_empty() {
            "stop"
        } else {
            "tool_calls"
        }
    }
    pub fn event(&mut self, v: &Value) -> Result<String> {
        if self.done {
            return Ok(String::new());
        }
        let item = &v["item"];
        let mut delta = json!({});
        match text(v, "type") {
            "response.created" => delta["role"] = json!("assistant"),
            "response.output_text.delta" => {
                ensure!(
                    self.content.len() + text(v, "delta").len() <= 32 << 20,
                    "text too large"
                );
                self.content.push_str(text(v, "delta"));
                delta["content"] = v["delta"].clone()
            }
            "response.output_item.added" if item["type"] == "function_call" => {
                ensure!(self.tools.len() < 1024, "too many tools");
                let mut call = json!({"type":"function","id":item["call_id"],"function":{"name":item["name"],"arguments":text(item,"arguments")}});
                self.ids.push(text(item, "id").to_owned());
                self.tools.push(call.clone());
                call["index"] = json!(self.tools.len() - 1);
                delta["tool_calls"] = json!([call])
            }
            "response.function_call_arguments.delta"
            | "response.function_call_arguments.done"
            | "response.output_item.done" => {
                let item_done = v["type"] == "response.output_item.done";
                if item_done && item["type"] != "function_call" {
                    return Ok(String::new());
                }
                let source = if item_done { item } else { v };
                let id = text(source, if item_done { "id" } else { "item_id" });
                let i = self
                    .ids
                    .iter()
                    .position(|s| s == id)
                    .context("unknown call")?;
                let f = &mut self.tools[i]["function"];
                let existing = text(f, "arguments");
                let part = if v["type"] == "response.function_call_arguments.delta" {
                    text(v, "delta")
                } else {
                    text(source, "arguments")
                        .strip_prefix(existing)
                        .unwrap_or("")
                };
                if part.is_empty() {
                    return Ok(String::new());
                }
                ensure!(
                    existing.len() + part.len() <= 4 << 20,
                    "arguments too large"
                );
                f["arguments"] = json!(format!("{existing}{part}"));
                delta["tool_calls"] = json!([{"index":i,"function":{"arguments":part}}])
            }
            "response.completed" | "response.incomplete" => {
                if v["type"] == "response.incomplete" {
                    self.incomplete =
                        Some(match text(&v["response"]["incomplete_details"], "reason") {
                            "content_filter" => "content_filter",
                            _ => "length",
                        });
                }
                let u = &v["response"]["usage"];
                if u.is_object() {
                    let a = count(u, "input_tokens").max(count(u, "prompt_tokens"));
                    let b = count(u, "output_tokens").max(count(u, "completion_tokens"));
                    self.usage = json!({"prompt_tokens":a,"completion_tokens":b,"total_tokens":u["total_tokens"].as_u64().unwrap_or_else(||a.saturating_add(b))});
                }
                self.done = true
            }
            "response.failed" | "error" => {
                self.failed = true;
                self.done = true;
                self.incomplete = Some("stop");
            }
            _ => return Ok(String::new()),
        }
        let mut chunk = json!({"id":self.id,"created":self.created,"model":self.model,"object":"chat.completion.chunk","choices":[{"index":0,"delta":delta,"finish_reason":self.done.then(||self.reason())}]});
        if self.done && self.usage.is_object() {
            chunk["usage"] = self.usage.clone()
        }
        if self.failed {
            let error = json!({"error":{"type":"upstream_error","message":"upstream failed"}});
            return Ok(format!(
                "data: {chunk}\n\ndata: {error}\n\ndata: [DONE]\n\n"
            ));
        }
        Ok(format!(
            "data: {chunk}\n\n{}",
            if self.done { "data: [DONE]\n\n" } else { "" }
        ))
    }
    pub fn finish(self) -> Value {
        let mut message = json!({"role":"assistant","content":self.content});
        if !self.tools.is_empty() {
            if self.content.is_empty() {
                message["content"] = Value::Null;
            }
            message["tool_calls"] = json!(self.tools)
        }
        let mut result = json!({"id":self.id,"created":self.created,"model":self.model,"object":"chat.completion","choices":[{"index":0,"message":message,"finish_reason":self.reason()}]});
        if self.usage.is_object() {
            result["usage"] = self.usage;
        }
        result
    }
}
fn response_object(v: &Value, model: &str) -> Value {
    let m = &v["choices"][0]["message"];
    let s = plain(&m["content"]);
    let mut output = vec![];
    if !s.is_empty() || m["tool_calls"].as_array().is_none_or(Vec::is_empty) {
        output.push(json!({"id":format!("msg_{}",uuid::Uuid::new_v4()),"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":s,"annotations":[]}]}))
    }
    for c in m["tool_calls"].as_array().into_iter().flatten() {
        output.push(json!({"id":format!("fc_{}",uuid::Uuid::new_v4()),"type":"function_call","call_id":c["id"],"name":c["function"]["name"],"arguments":c["function"]["arguments"],"status":"completed"}))
    }
    let u = &v["usage"];
    let created = v["created"]
        .as_i64()
        .filter(|n| *n > 0)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let id = v["id"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| format!("resp_{}", uuid::Uuid::new_v4()));
    let mut result = json!({"object":"response","created_at":created,"status":"completed","id":id,"model":model,"output":output});
    if u.is_object() {
        let a = count(u, "prompt_tokens").max(count(u, "input_tokens"));
        let b = count(u, "completion_tokens").max(count(u, "output_tokens"));
        result["usage"] = json!({"input_tokens":a,"output_tokens":b,"total_tokens":u["total_tokens"].as_u64().unwrap_or_else(||a.saturating_add(b))});
    }
    result
}
pub fn reverse(v: &Value, model: &str, stream: bool) -> Response {
    let result = response_object(v, model);
    if !stream {
        return Json(result).into_response();
    }
    let mut events = String::new();
    let mut emit = |name: &str, mut event: Value| {
        event["type"] = json!(name);
        events.push_str(&format!("event: {name}\ndata: {event}\n\n"));
    };
    emit(
        "response.created",
        json!({"response":{"object":"response","id":result["id"],"created_at":result["created_at"],"model":model,"status":"in_progress","output":[]}}),
    );
    for (i, item) in result["output"].as_array().unwrap().iter().enumerate() {
        let mut start = item.clone();
        if item["type"] == "message" {
            start["content"][0]["text"] = json!("");
        } else {
            start["arguments"] = json!("");
        }
        emit(
            "response.output_item.added",
            json!({"output_index":i,"item":start}),
        );
        if item["type"] == "message" {
            let s = &item["content"][0]["text"];
            emit(
                "response.output_text.delta",
                json!({"item_id":item["id"],"output_index":i,"content_index":0,"delta":s}),
            );
            emit(
                "response.output_text.done",
                json!({"item_id":item["id"],"output_index":i,"content_index":0,"text":s}),
            );
        } else {
            emit(
                "response.function_call_arguments.delta",
                json!({"item_id":item["id"],"output_index":i,"delta":item["arguments"]}),
            );
            emit(
                "response.function_call_arguments.done",
                json!({"item_id":item["id"],"output_index":i,"arguments":item["arguments"]}),
            );
        }
        emit(
            "response.output_item.done",
            json!({"output_index":i,"item":item}),
        );
    }
    emit("response.completed", json!({"response":result}));
    ([("content-type", "text/event-stream")], events).into_response()
}
