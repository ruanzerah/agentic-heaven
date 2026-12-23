//! Orchestrator GitHub App adapter.
//!
//! The App credentials (App ID + private key) live only in the control plane
//! environment. The module generates the RS256 JWT, exchanges it for a
//! short-lived installation token (cached in memory) and performs the API
//! operations used by the adapter: PRs, comments, checks and merge. Git
//! operations live in `workspace.rs`, which receives the token only as a
//! temporary git config header (never in the URL or persisted config).

use base64::Engine as _;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use reqwest::blocking::Client;
use reqwest::Method;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_API_URL: &str = "https://api.github.com";
pub const DEFAULT_WEB_URL: &str = "https://github.com";
const USER_AGENT: &str = "agentic-heaven-orchestrator";
const TOKEN_SAFETY_SECS: u64 = 120;

#[derive(Debug, Clone)]
pub struct GitHubError(pub String);

impl fmt::Display for GitHubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for GitHubError {}

#[derive(Clone)]
struct CachedToken {
    token: String,
    installation_id: u64,
    expires_at: u64,
}

impl CachedToken {
    fn valid_at(&self, now: u64) -> Option<(String, u64)> {
        (self.expires_at > now.saturating_add(TOKEN_SAFETY_SECS))
            .then(|| (self.token.clone(), self.installation_id))
    }
}

pub struct GitHubApp {
    app_id: u64,
    private_key_pem: String,
    installation_id: Option<u64>,
    api_base: String,
    web_base: String,
    http: Client,
    tokens: Mutex<HashMap<String, CachedToken>>,
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn validate_repo(repo: &str) -> Result<String, GitHubError> {
    let clean = repo
        .trim()
        .trim_matches('/')
        .strip_suffix(".git")
        .unwrap_or(repo.trim().trim_matches('/'))
        .to_string();
    let Some((owner, name)) = clean.split_once('/') else {
        return Err(GitHubError(format!(
            "invalid repository: {repo} (use owner/repo)"
        )));
    };
    let valid_part = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    // Revalidation by the API client and token issuer must keep the same target.
    if !valid_part(owner) || !valid_part(name) || name.ends_with(".git") {
        return Err(GitHubError(format!(
            "invalid repository: {repo} (use owner/repo)"
        )));
    }
    Ok(format!("{owner}/{name}"))
}

/// Minimal percent-encoding for query values (PR head/base).
fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn decode_private_key() -> Result<String, GitHubError> {
    if let Some(b64) = env_nonempty("GITHUB_APP_PRIVATE_KEY_B64") {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .map_err(|e| GitHubError(format!("invalid GITHUB_APP_PRIVATE_KEY_B64: {e}")))?;
        let pem = String::from_utf8(bytes)
            .map_err(|_| GitHubError("GITHUB_APP_PRIVATE_KEY_B64 is not UTF-8".into()))?;
        return Ok(pem);
    }
    if let Some(pem) = env_nonempty("GITHUB_APP_PRIVATE_KEY") {
        return Ok(pem.replace("\\n", "\n"));
    }
    Err(GitHubError(
        "missing GitHub App credentials (GITHUB_APP_PRIVATE_KEY_B64 or GITHUB_APP_PRIVATE_KEY)"
            .into(),
    ))
}

impl GitHubApp {
    pub fn from_env() -> Result<Self, GitHubError> {
        let raw_id = env_nonempty("GITHUB_APP_ID")
            .ok_or_else(|| GitHubError("GITHUB_APP_ID missing".into()))?;
        if !raw_id.chars().all(|c| c.is_ascii_digit()) {
            return Err(GitHubError(
                "invalid GITHUB_APP_ID (use the numeric App ID)".into(),
            ));
        }
        let app_id = raw_id
            .parse::<u64>()
            .map_err(|_| GitHubError("invalid GITHUB_APP_ID".into()))?;
        let private_key_pem = decode_private_key()?;
        let installation_id = match env_nonempty("GITHUB_APP_INSTALLATION_ID") {
            Some(raw) => {
                if !raw.chars().all(|c| c.is_ascii_digit()) {
                    return Err(GitHubError(
                        "invalid GITHUB_APP_INSTALLATION_ID (use the installation number)".into(),
                    ));
                }
                Some(
                    raw.parse::<u64>()
                        .map_err(|_| GitHubError("invalid GITHUB_APP_INSTALLATION_ID".into()))?,
                )
            }
            None => None,
        };
        let api_base = env_nonempty("GITHUB_API_URL")
            .unwrap_or_else(|| DEFAULT_API_URL.to_string())
            .trim_end_matches('/')
            .to_string();
        let web_base = env_nonempty("GITHUB_WEB_URL")
            .unwrap_or_else(|| DEFAULT_WEB_URL.to_string())
            .trim_end_matches('/')
            .to_string();
        Self::from_parts(app_id, private_key_pem, installation_id, api_base, web_base)
    }

    /// Reads credentials from the environment only if at least one App variable
    /// is present. With none, returns `None` (a local control plane without
    /// GitHub keeps working). With partial/invalid configuration, fails.
    pub fn from_env_optional() -> Result<Option<Self>, GitHubError> {
        let present = env_nonempty("GITHUB_APP_ID").is_some()
            || env_nonempty("GITHUB_APP_PRIVATE_KEY").is_some()
            || env_nonempty("GITHUB_APP_PRIVATE_KEY_B64").is_some();
        if !present {
            return Ok(None);
        }
        Self::from_env().map(Some)
    }

    fn from_parts(
        app_id: u64,
        private_key_pem: String,
        installation_id: Option<u64>,
        api_base: String,
        web_base: String,
    ) -> Result<Self, GitHubError> {
        if !private_key_pem.contains("PRIVATE KEY") {
            return Err(GitHubError("App private key missing or invalid".into()));
        }
        EncodingKey::from_rsa_pem(private_key_pem.as_bytes())
            .map_err(|e| GitHubError(format!("invalid App private key: {e}")))?;
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(45))
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| GitHubError(format!("failed to create HTTP client: {e}")))?;
        Ok(Self {
            app_id,
            private_key_pem,
            installation_id,
            api_base,
            web_base,
            http,
            tokens: Mutex::new(HashMap::new()),
        })
    }

    /// Controlled construction for local tests (does not read secrets from the environment).
    #[doc(hidden)]
    pub fn from_config_for_tests(
        app_id: u64,
        private_key_pem: &str,
        installation_id: Option<u64>,
        api_base: &str,
        web_base: &str,
    ) -> Result<Self, GitHubError> {
        Self::from_parts(
            app_id,
            private_key_pem.to_string(),
            installation_id,
            api_base.trim_end_matches('/').to_string(),
            web_base.trim_end_matches('/').to_string(),
        )
    }

    pub fn clone_url(&self, repo: &str) -> Result<String, GitHubError> {
        let repo = validate_repo(repo)?;
        Ok(format!("{}/{repo}.git", self.web_base))
    }

    fn create_jwt(&self) -> Result<String, GitHubError> {
        let now = now_secs();
        let claims = json!({
            "iat": now.saturating_sub(60),
            "exp": now.saturating_add(540),
            "iss": self.app_id.to_string(),
        });
        let key = EncodingKey::from_rsa_pem(self.private_key_pem.as_bytes())
            .map_err(|e| GitHubError(format!("invalid App private key: {e}")))?;
        encode(&Header::new(Algorithm::RS256), &claims, &key)
            .map_err(|e| GitHubError(format!("failed to sign App JWT: {e}")))
    }

    fn execute(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> Result<(u16, Value), GitHubError> {
        let url = if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else {
            format!("{}{}", self.api_base, path)
        };
        let mut req = self
            .http
            .request(method, &url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        if let Some(body) = body {
            req = req.json(body);
        }
        let resp = req
            .send()
            .map_err(|e| GitHubError(format!("network failure calling GitHub: {e}")))?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .map_err(|e| GitHubError(format!("failed to read GitHub response: {e}")))?;
        let value = if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&text)
                .unwrap_or_else(|_| json!({"message": text.chars().take(500).collect::<String>()}))
        };
        Ok((status, value))
    }

    fn ensure_ok(action: &str, status: u16, value: Value) -> Result<Value, GitHubError> {
        if (200..300).contains(&status) {
            return Ok(value);
        }
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        let hint = match status {
            401 => " (invalid App ID/private key or expired token)",
            403 => " (the App lacks permission for this operation)",
            404 => " (App not installed, repo outside the installation or missing resource)",
            _ => "",
        };
        Err(GitHubError(format!(
            "{action}: HTTP {status} {message}{hint}"
        )))
    }

    fn installation_token(&self, repo: &str) -> Result<(String, u64), GitHubError> {
        let repo = validate_repo(repo)?;
        let (_, name) = repo
            .split_once('/')
            .ok_or_else(|| GitHubError("expected owner/repo".into()))?;
        {
            let cache = self
                .tokens
                .lock()
                .map_err(|_| GitHubError("corrupted token cache".into()))?;
            if let Some(token) = cache
                .get(&repo)
                .and_then(|cached| cached.valid_at(now_secs()))
            {
                return Ok(token);
            }
        }
        // GitHub scopes issuance by name alone. Verify the owner too, even when
        // configuration pins the App to a single installation.
        let jwt = self.create_jwt()?;
        let path = format!("/repos/{repo}/installation");
        let (status, value) = self.execute(Method::GET, &path, Some(&jwt), None)?;
        let installation_id = Self::ensure_ok("resolve installation", status, value)?
            .get("id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
            .ok_or_else(|| GitHubError("installation response without valid id".into()))?;
        if self.installation_id.is_some_and(|id| id != installation_id) {
            return Err(GitHubError(format!(
                "GitHub installation mismatch for {repo}"
            )));
        }
        let path = format!("/app/installations/{installation_id}/access_tokens");
        let body = json!({"repositories": [name]});
        let (status, value) = self.execute(Method::POST, &path, Some(&jwt), Some(&body))?;
        let value = Self::ensure_ok("generate installation token", status, value)?;
        let token = value
            .get("token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| GitHubError("token response without token".into()))?
            .to_string();
        let expires_at = now_secs().saturating_add(55 * 60);
        {
            let mut cache = self
                .tokens
                .lock()
                .map_err(|_| GitHubError("corrupted token cache".into()))?;
            cache.insert(
                repo,
                CachedToken {
                    token: token.clone(),
                    installation_id,
                    expires_at,
                },
            );
        }
        Ok((token, installation_id))
    }

    /// Installation token scoped to a verified repository. Internal to the
    /// adapter; must not be exposed to workers or written to disk/logs.
    pub fn installation_token_for_repo(&self, repo: &str) -> Result<String, GitHubError> {
        Ok(self.installation_token(repo)?.0)
    }

    fn api(
        &self,
        method: Method,
        repo: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, GitHubError> {
        let token = self.installation_token_for_repo(repo)?;
        let (status, value) = self.execute(method, path, Some(&token), body)?;
        Ok(value).and_then(|v| Self::ensure_ok("GitHub API", status, v))
    }

    fn api_status(
        &self,
        method: Method,
        repo: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value), GitHubError> {
        let token = self.installation_token_for_repo(repo)?;
        self.execute(method, path, Some(&token), body)
    }

    pub fn get_repo(&self, repo: &str) -> Result<Value, GitHubError> {
        let repo = validate_repo(repo)?;
        self.api(Method::GET, &repo, &format!("/repos/{repo}"), None)
    }

    pub fn get_pr(&self, repo: &str, number: u64) -> Result<Value, GitHubError> {
        let repo = validate_repo(repo)?;
        self.api(
            Method::GET,
            &repo,
            &format!("/repos/{repo}/pulls/{number}"),
            None,
        )
    }

    pub fn find_open_pr(
        &self,
        repo: &str,
        head_branch: &str,
        base_branch: &str,
    ) -> Result<Option<Value>, GitHubError> {
        let repo = validate_repo(repo)?;
        let owner = repo.split_once('/').map(|(o, _)| o).unwrap_or("");
        let path = format!(
            "/repos/{repo}/pulls?state=open&head={owner}:{}&base={}&per_page=100",
            encode_query(head_branch),
            encode_query(base_branch)
        );
        let value = self.api(Method::GET, &repo, &path, None)?;
        let Some(items) = value.as_array() else {
            return Ok(None);
        };
        for pr in items {
            let head = pr
                .get("head")
                .and_then(|v| v.get("ref"))
                .and_then(Value::as_str);
            let base = pr
                .get("base")
                .and_then(|v| v.get("ref"))
                .and_then(Value::as_str);
            if head == Some(head_branch) && base == Some(base_branch) {
                return Ok(Some(pr.clone()));
            }
        }
        Ok(None)
    }

    pub fn create_or_update_pr(
        &self,
        repo: &str,
        head_branch: &str,
        base_branch: &str,
        title: &str,
        body: &str,
    ) -> Result<Value, GitHubError> {
        let repo = validate_repo(repo)?;
        if let Some(existing) = self.find_open_pr(&repo, head_branch, base_branch)? {
            let number = existing
                .get("number")
                .and_then(Value::as_u64)
                .ok_or_else(|| GitHubError("existing PR without number".into()))?;
            let payload = json!({"title": title, "body": body});
            return self.api(
                Method::PATCH,
                &repo,
                &format!("/repos/{repo}/pulls/{number}"),
                Some(&payload),
            );
        }
        let payload = json!({
            "title": title,
            "body": body,
            "head": head_branch,
            "base": base_branch,
        });
        let (status, value) = self.api_status(
            Method::POST,
            &repo,
            &format!("/repos/{repo}/pulls"),
            Some(&payload),
        )?;
        if (200..300).contains(&status) {
            return Ok(value);
        }
        if status == 422 {
            if let Some(existing) = self.find_open_pr(&repo, head_branch, base_branch)? {
                let number = existing
                    .get("number")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| GitHubError("existing PR without number".into()))?;
                let payload = json!({"title": title, "body": body});
                return self.api(
                    Method::PATCH,
                    &repo,
                    &format!("/repos/{repo}/pulls/{number}"),
                    Some(&payload),
                );
            }
        }
        Self::ensure_ok("open PR", status, value)
    }

    pub fn post_comment(&self, repo: &str, number: u64, body: &str) -> Result<Value, GitHubError> {
        let repo = validate_repo(repo)?;
        let payload = json!({"body": body});
        self.api(
            Method::POST,
            &repo,
            &format!("/repos/{repo}/issues/{number}/comments"),
            Some(&payload),
        )
    }

    pub fn create_review(
        &self,
        repo: &str,
        number: u64,
        event: &str,
        body: &str,
        comments: Option<&Value>,
    ) -> Result<Value, GitHubError> {
        let repo = validate_repo(repo)?;
        let event = match event {
            "APPROVE" | "REQUEST_CHANGES" | "COMMENT" => event,
            other => {
                return Err(GitHubError(format!(
                    "invalid review event: {other} (use APPROVE|REQUEST_CHANGES|COMMENT)"
                )))
            }
        };
        let mut payload = Map::new();
        payload.insert("event".into(), json!(event));
        if !body.trim().is_empty() {
            payload.insert("body".into(), json!(body));
        }
        if let Some(comments) = comments {
            if let Some(items) = comments.as_array() {
                if !items.is_empty() {
                    payload.insert("comments".into(), json!(items));
                }
            }
        }
        self.api(
            Method::POST,
            &repo,
            &format!("/repos/{repo}/pulls/{number}/reviews"),
            Some(&Value::Object(payload)),
        )
    }

    pub fn create_commit_status(
        &self,
        repo: &str,
        sha: &str,
        state: &str,
        context: &str,
        description: &str,
        target_url: Option<&str>,
    ) -> Result<Value, GitHubError> {
        let repo = validate_repo(repo)?;
        let state = match state {
            "error" | "failure" | "pending" | "success" => state,
            other => return Err(GitHubError(format!("invalid commit status state: {other}"))),
        };
        let mut payload = Map::new();
        payload.insert("state".into(), json!(state));
        payload.insert("context".into(), json!(context));
        if !description.trim().is_empty() {
            payload.insert(
                "description".into(),
                json!(description.chars().take(140).collect::<String>()),
            );
        }
        if let Some(url) = target_url {
            if !url.trim().is_empty() {
                payload.insert("target_url".into(), json!(url));
            }
        }
        self.api(
            Method::POST,
            &repo,
            &format!("/repos/{repo}/statuses/{sha}"),
            Some(&Value::Object(payload)),
        )
    }

    pub fn list_reviews(&self, repo: &str, number: u64) -> Result<Value, GitHubError> {
        let repo = validate_repo(repo)?;
        self.api(
            Method::GET,
            &repo,
            &format!("/repos/{repo}/pulls/{number}/reviews?per_page=100"),
            None,
        )
    }

    pub fn close_pr(&self, repo: &str, number: u64) -> Result<Value, GitHubError> {
        let repo = validate_repo(repo)?;
        let payload = json!({"state": "closed"});
        self.api(
            Method::PATCH,
            &repo,
            &format!("/repos/{repo}/pulls/{number}"),
            Some(&payload),
        )
    }

    pub fn create_check_run(
        &self,
        repo: &str,
        name: &str,
        head_sha: &str,
        status: &str,
        conclusion: Option<&str>,
        details_url: Option<&str>,
        output_title: Option<&str>,
        output_summary: Option<&str>,
    ) -> Result<Value, GitHubError> {
        let repo = validate_repo(repo)?;
        let mut payload = Map::new();
        payload.insert("name".into(), json!(name));
        payload.insert("head_sha".into(), json!(head_sha));
        payload.insert("status".into(), json!(status));
        if let Some(conclusion) = conclusion {
            payload.insert("conclusion".into(), json!(conclusion));
        }
        if let Some(details_url) = details_url {
            payload.insert("details_url".into(), json!(details_url));
        }
        if output_title.is_some() || output_summary.is_some() {
            payload.insert(
                "output".into(),
                json!({
                    "title": output_title.unwrap_or(name),
                    "summary": output_summary.unwrap_or(""),
                }),
            );
        }
        self.api(
            Method::POST,
            &repo,
            &format!("/repos/{repo}/check-runs"),
            Some(&Value::Object(payload)),
        )
    }

    pub fn update_check_run(
        &self,
        repo: &str,
        check_run_id: u64,
        status: &str,
        conclusion: Option<&str>,
        output_title: Option<&str>,
        output_summary: Option<&str>,
    ) -> Result<Value, GitHubError> {
        let repo = validate_repo(repo)?;
        let mut payload = Map::new();
        payload.insert("status".into(), json!(status));
        if let Some(conclusion) = conclusion {
            payload.insert("conclusion".into(), json!(conclusion));
        }
        if output_title.is_some() || output_summary.is_some() {
            payload.insert(
                "output".into(),
                json!({
                    "title": output_title.unwrap_or("CI"),
                    "summary": output_summary.unwrap_or(""),
                }),
            );
        }
        self.api(
            Method::PATCH,
            &repo,
            &format!("/repos/{repo}/check-runs/{check_run_id}"),
            Some(&Value::Object(payload)),
        )
    }

    pub fn list_check_runs(&self, repo: &str, git_ref: &str) -> Result<Value, GitHubError> {
        let repo = validate_repo(repo)?;
        self.api(
            Method::GET,
            &repo,
            &format!("/repos/{repo}/commits/{git_ref}/check-runs"),
            None,
        )
    }

    pub fn merge_pr(
        &self,
        repo: &str,
        number: u64,
        expected_head_sha: &str,
        commit_title: Option<&str>,
    ) -> Result<Value, GitHubError> {
        let repo = validate_repo(repo)?;
        let mut payload = Map::new();
        payload.insert("sha".into(), json!(expected_head_sha));
        payload.insert("merge_method".into(), json!("merge"));
        if let Some(title) = commit_title {
            payload.insert("commit_title".into(), json!(title));
        }
        let value = self.api(
            Method::PUT,
            &repo,
            &format!("/repos/{repo}/pulls/{number}/merge"),
            Some(&Value::Object(payload)),
        )?;
        if value.get("merged").and_then(Value::as_bool) != Some(true) {
            return Err(GitHubError(format!(
                "GitHub did not confirm merge of PR #{number}: {}",
                value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("response without merged=true")
            )));
        }
        Ok(value)
    }
}

/// HTTP authorization header for git to talk to GitHub on behalf of the
/// installation, without putting the token in the URL/remote.
pub fn git_authorization_header(token: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD
        .encode(format!("x-access-token:{token}").as_bytes());
    format!("Authorization: Basic {encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_token_preserves_resolved_id_until_safety_window() {
        let cached = CachedToken {
            token: "scoped".into(),
            installation_id: 87,
            expires_at: 1000,
        };
        assert_eq!(cached.valid_at(879), Some(("scoped".into(), 87)));
        assert_eq!(cached.valid_at(880), None);
        assert_eq!(cached.valid_at(1000), None);
    }

    #[test]
    fn validate_repo_rejects_traversal_and_accepts_owner_name() {
        assert_eq!(
            validate_repo("ruanzerah/exodus").unwrap(),
            "ruanzerah/exodus"
        );
        assert_eq!(
            validate_repo("https://github.com/ruanzerah/exodus.git")
                .unwrap_err()
                .0
                .contains("invalid"),
            true
        );
        assert!(validate_repo("owner/../repo").is_err());
        assert!(validate_repo("owner/repo.git.git").is_err());
        assert!(validate_repo("no-slash").is_err());
        assert!(validate_repo("a/b/c").is_err());
    }

    #[test]
    fn git_auth_header_is_basic_x_access_token() {
        let header = git_authorization_header("tok123");
        assert!(header.starts_with("Authorization: Basic "));
        let payload = header.trim_start_matches("Authorization: Basic ");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), "x-access-token:tok123");
    }
}
