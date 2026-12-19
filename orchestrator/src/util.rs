use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// Converte dias desde 1970-01-01 em (ano, mes, dia) — algoritmo civil_from_days.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month_raw = if mp < 10 { mp + 3 } else { mp - 9 };
    let m = month_raw as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Formata um timestamp Unix (segundos UTC) no padrao `YYYY-MM-DDTHH:MM:SSZ`.
fn format_unix_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hour, minute, second
    )
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Timestamp UTC no formato `YYYY-MM-DDTHH:MM:SSZ`.
pub fn now_utc() -> String {
    format_unix_utc(unix_now())
}

/// Timestamp UTC `secs` segundos no futuro (ex.: expiracao de lease).
pub fn now_plus_secs(secs: u64) -> String {
    format_unix_utc(unix_now().saturating_add(secs as i64))
}

/// Timestamp UTC `secs` segundos no passado (ex.: corte de recuperacao de
/// processamento orfao).
pub fn now_minus_secs(secs: u64) -> String {
    format_unix_utc(unix_now().saturating_sub(secs as i64))
}

pub fn sha256_hex(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        out.push_str(&format!("{:02x}", byte));
    }
    out
}

pub fn token_hash(token: &str) -> String {
    sha256_hex(token)
}

pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    if let Ok(mut file) = File::open("/dev/urandom") {
        if file.read_exact(&mut buf).is_ok() {
            return buf;
        }
    }
    // Fallback (nunca esperado em Linux): deriva entropia de tempo/pid.
    let seed = format!("{}-{}-{}", now_utc(), std::process::id(), buf.len());
    for (idx, byte) in buf.iter_mut().enumerate() {
        let mut h = Sha256::new();
        h.update(seed.as_bytes());
        h.update((idx as u64).to_le_bytes());
        let digest = h.finalize();
        *byte = digest[0];
    }
    buf
}

pub fn random_hex(n: usize) -> String {
    let bytes = random_bytes(n);
    let mut out = String::with_capacity(n * 2);
    for byte in bytes {
        out.push_str(&format!("{:02x}", byte));
    }
    out
}

/// Serializa JSON de forma deterministica (chaves ordenadas, UTF-8).
pub fn dumps(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".into())
}

pub fn loads(text: &str, default: Value) -> Value {
    serde_json::from_str(text).unwrap_or(default)
}
