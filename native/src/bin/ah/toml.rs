// Strict dependency-free TOML subset for project configuration files.
// Supported: comments, [table] and [table.sub], bare keys, basic/literal
// strings, integers, booleans and arrays of strings on one line. Anything
// else (inline tables, floats, multiline values, dates, dotted keys) fails
// closed instead of being interpreted ambiguously.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    String(String),
    Int(i64),
    Bool(bool),
    Array(Vec<String>),
    Table(BTreeMap<String, Value>),
}

impl Value {
    #[allow(dead_code)]
    pub fn as_table(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Value::Table(t) => Some(t),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TomlError {
    pub line: usize,
    pub message: String,
}

impl TomlError {
    pub fn new(message: impl Into<String>, line: usize) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for TomlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line > 0 {
            write!(f, "line {}: {}", self.line, self.message)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

type Result<T> = std::result::Result<T, TomlError>;

fn fail<T>(line: usize, message: impl Into<String>) -> Result<T> {
    Err(TomlError::new(message, line))
}

fn strip_comment(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut quote: Option<char> = None;
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if quote == Some('"') {
            out.push(ch);
            if ch == '\\' {
                i += 1;
                if i < chars.len() {
                    out.push(chars[i]);
                }
            } else if ch == '"' {
                quote = None;
            }
        } else if quote == Some('\'') {
            out.push(ch);
            if ch == '\'' {
                quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            out.push(ch);
        } else if ch == '#' {
            break;
        } else {
            out.push(ch);
        }
        i += 1;
    }
    out
}

fn parse_string(raw: &str, line: usize) -> Result<String> {
    if raw.starts_with('"') {
        if raw.chars().count() < 2 || !raw.ends_with('"') {
            return fail(line, "unterminated basic string");
        }
        let mut chars = raw.chars();
        chars.next();
        chars.next_back();
        let body: Vec<char> = chars.collect();
        let mut out = String::new();
        let mut i = 0;
        while i < body.len() {
            let ch = body[i];
            if ch == '"' {
                return fail(line, "unescaped quote in basic string");
            }
            if ch != '\\' {
                out.push(ch);
                i += 1;
                continue;
            }
            i += 1;
            if i >= body.len() {
                return fail(line, "dangling escape in basic string");
            }
            let esc = body[i];
            match esc {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                _ => return fail(line, format!("unsupported escape \\{}", esc)),
            }
            i += 1;
        }
        return Ok(out);
    }
    if raw.starts_with('\'') {
        if raw.chars().count() < 2 || !raw.ends_with('\'') {
            return fail(line, "unterminated literal string");
        }
        let mut chars = raw.chars();
        chars.next();
        chars.next_back();
        let body: String = chars.collect();
        if body.contains('\'') {
            return fail(line, "unescaped quote in literal string");
        }
        return Ok(body);
    }
    fail(line, "expected a string")
}

fn split_array_items(body: &str, line: usize) -> Result<Vec<String>> {
    let chars: Vec<char> = body.chars().collect();
    let mut items: Vec<String> = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            if q == '"' && ch == '\\' {
                i += 1;
            } else if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch == ',' {
            let piece: String = chars[start..i].iter().collect();
            items.push(piece.trim().to_string());
            start = i + 1;
        } else if ch == '[' || ch == ']' || ch == '{' || ch == '}' {
            return fail(line, "nested collections are not supported");
        }
        i += 1;
    }
    if quote.is_some() {
        return fail(line, "unterminated string in array");
    }
    let tail: String = chars[start..].iter().collect();
    let tail = tail.trim();
    if !tail.is_empty() {
        items.push(tail.to_string());
    } else if !items.is_empty() && !body.trim_end().ends_with(',') {
        return fail(line, "invalid array");
    }
    if items.is_empty() && !body.trim().is_empty() {
        return fail(line, "invalid array");
    }
    Ok(items)
}

fn parse_value(raw: &str, line: usize) -> Result<Value> {
    let value = raw.trim();
    if value.is_empty() {
        return fail(line, "missing value");
    }
    if value.starts_with('"') || value.starts_with('\'') {
        return Ok(Value::String(parse_string(value, line)?));
    }
    if value.starts_with('[') {
        if !value.ends_with(']') {
            return fail(line, "multiline arrays are not supported");
        }
        let body = &value[1..value.len() - 1];
        let items = split_array_items(body, line)?;
        let mut out = Vec::new();
        for item in items {
            if !(item.starts_with('"') || item.starts_with('\'')) {
                return fail(line, "arrays may contain only strings");
            }
            out.push(parse_string(&item, line)?);
        }
        return Ok(Value::Array(out));
    }
    if value == "true" {
        return Ok(Value::Bool(true));
    }
    if value == "false" {
        return Ok(Value::Bool(false));
    }
    if is_int_literal(value) {
        let parsed: i64 = match value.parse() {
            Ok(v) => v,
            Err(_) => return fail(line, "integer out of range"),
        };
        const MAX_SAFE: i64 = 9_007_199_254_740_991;
        if parsed > MAX_SAFE || parsed < -MAX_SAFE {
            return fail(line, "integer out of range");
        }
        return Ok(Value::Int(parsed));
    }
    if is_bare_value(value) {
        return fail(line, format!("unsupported bare value: {}", value));
    }
    fail(line, "invalid value")
}

fn is_int_literal(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut i = 0;
    if bytes.first() == Some(&b'-') {
        i = 1;
    }
    if i >= bytes.len() {
        return false;
    }
    let rest = &bytes[i..];
    if rest == b"0" {
        return true;
    }
    if rest.first() == Some(&b'0') {
        return false;
    }
    rest.iter().all(|b| b.is_ascii_digit())
}

fn is_bare_value(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '+' | '-'))
}

fn parse_key(raw: &str, line: usize) -> Result<String> {
    let key = raw.trim();
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        let shown = if key.is_empty() { "(empty)" } else { key };
        return fail(line, format!("invalid key: {}", shown));
    }
    Ok(key.to_string())
}

pub fn parse_toml(text: &str) -> Result<Value> {
    let mut root: BTreeMap<String, Value> = BTreeMap::new();
    let mut current_path: Vec<String> = Vec::new();
    let mut declared: HashSet<String> = HashSet::new();

    // JS split(/\r?\n/): split on '\n' and strip one preceding '\r'.
    let raw_lines: Vec<&str> = text.split('\n').collect();
    for (index, raw_line) in raw_lines.iter().enumerate() {
        let line_no = index + 1;
        let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if raw_line.contains('\t') {
            return fail(line_no, "tab characters are not supported");
        }
        let stripped = strip_comment(raw_line);
        let line = stripped.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if !line.ends_with(']') {
                return fail(line_no, "unterminated table header");
            }
            if line.starts_with("[[") {
                return fail(line_no, "array tables are not supported");
            }
            let inner = &line[1..line.len() - 1];
            let mut parts = Vec::new();
            for part in inner.split('.') {
                parts.push(parse_key(part, line_no)?);
            }
            let key = parts.join(".");
            if declared.contains(&key) {
                return fail(line_no, format!("duplicate table [{}]", key));
            }
            declared.insert(key.clone());
            current_path = parts.clone();
            // Validate conflicts by walking the root.
            let mut target = &mut root;
            for part in &parts {
                let entry = target
                    .entry(part.clone())
                    .or_insert_with(|| Value::Table(BTreeMap::new()));
                match entry {
                    Value::Table(t) => target = t,
                    _ => {
                        return fail(
                            line_no,
                            format!("table [{}] conflicts with an existing value", key),
                        )
                    }
                }
            }
            continue;
        }
        let eq = match line.find('=') {
            Some(pos) => pos,
            None => return fail(line_no, "expected key = value"),
        };
        let key = parse_key(&line[..eq], line_no)?;
        let value = parse_value(&line[eq + 1..], line_no)?;
        // Walk to current table.
        let mut target = &mut root;
        for part in &current_path {
            target = match target.get_mut(part) {
                Some(Value::Table(t)) => t,
                _ => unreachable!("current table must exist"),
            };
        }
        if target.contains_key(&key) {
            return fail(line_no, format!("duplicate key: {}", key));
        }
        target.insert(key, value);
    }
    Ok(Value::Table(root))
}
