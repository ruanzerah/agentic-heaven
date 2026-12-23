use serde_json::{json, Value};
use std::fmt;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const INFRA_GID: u32 = 10001;
const MAX_WORKER_BUNDLE_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct WorkspaceError(pub String);

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for WorkspaceError {}

fn safe_id(value: &str) -> bool {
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
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

fn safe_agent(value: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    if chars.is_empty() || chars.len() > 63 {
        return false;
    }
    let first = chars[0];
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    chars[1..]
        .iter()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn valid_branch(branch: &str) -> bool {
    let Some(rest) = branch.strip_prefix("feat/") else {
        return false;
    };
    if rest.is_empty() || branch.contains("..") || branch.ends_with('/') {
        return false;
    }
    rest.chars()
        .all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
}

fn safe_ref(value: &str) -> bool {
    if value.is_empty()
        || value.len() > 128
        || value.contains("..")
        || value.starts_with('/')
        || value.ends_with('/')
        || value.ends_with(".lock")
    {
        return false;
    }
    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// Sets the group of shared directories to `infra` (10001) when the process
/// runs as root in the container. Root without CAP_CHOWN can still change the
/// group to a supplementary gid (compose adds 10001).
fn set_group_infra(path: &Path) -> Result<(), WorkspaceError> {
    if !is_root() {
        return Ok(());
    }
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let raw = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| WorkspaceError(format!("invalid path: {}", path.display())))?;
    let rc = unsafe { libc::chown(raw.as_ptr(), u32::MAX, INFRA_GID as libc::gid_t) };
    if rc != 0 {
        return Err(WorkspaceError(format!(
            "failed to set group of {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

// Only the last directory (project) accepts group writes. Parent directories
// belong to the supervisor and prevent rename/unlink by the worker uid.
fn inbox_dir(path: &Path, project: bool) -> Result<bool, WorkspaceError> {
    use std::os::unix::fs::MetadataExt;
    match fs::symlink_metadata(path) {
        Ok(meta)
            if meta.is_dir()
                && meta.uid() == unsafe { libc::geteuid() }
                && (project || meta.mode() & 0o022 == 0) =>
        {
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        _ => Err(WorkspaceError(format!(
            "unsafe inbox directory: {}",
            path.display()
        ))),
    }
}

fn ensure_secure_dir(path: &Path, mode: u32, group_infra: bool) -> Result<(), WorkspaceError> {
    fs::create_dir_all(path)
        .map_err(|e| WorkspaceError(format!("failed to create {}: {e}", path.display())))?;
    if group_infra {
        set_group_infra(path)?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| {
        WorkspaceError(format!(
            "failed to set permissions on {}: {e}",
            path.display()
        ))
    })
}

/// Encodes the branch into a single filename component, with no `/` or `..`
/// (the worker bundle lives at `incoming/<project>/<branch>.bundle`).
/// `%` is not allowed in valid branches, so the encoding is injective.
fn branch_file_component(branch: &str) -> Result<String, WorkspaceError> {
    if !valid_branch(branch) {
        return Err(WorkspaceError(format!("invalid branch: {branch}")));
    }
    let mut out = String::with_capacity(branch.len() + 8);
    for byte in branch.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    Ok(out)
}

/// Temporary network authorization for a git command (e.g. GitHub App
/// installation token). The header only enters the process environment via
/// `http.<scope>.extraheader`; it never goes into a URL, remote or persisted
/// config.
#[derive(Clone)]
pub struct RemoteAuth {
    scope: String,
    header: String,
}

impl RemoteAuth {
    pub fn for_url(url: &str, header: impl Into<String>) -> Option<Self> {
        let parsed = reqwest::Url::parse(url).ok()?;
        if !(url.starts_with("https://") || url.starts_with("http://"))
            || url.starts_with("https:///")
            || url.starts_with("http:///")
            || url.contains(['@', '?', '#', '\\'])
            || url.chars().any(|c| c.is_control() || c.is_whitespace())
            || parsed.host().is_none()
        {
            return None;
        }
        Some(Self {
            scope: url.to_owned(),
            header: header.into(),
        })
    }

    // Never repair a stale origin: doing so would authorize unrelated cached refs.
    // A pushurl can mask pushInsteadOf in `remote get-url`, while a push by
    // explicit URL still uses the rewrite. Managed caches need no rewrites.
    fn check_cache(
        &self,
        cache: &Path,
        url: &str,
        allow_clone: bool,
    ) -> Result<(), WorkspaceError> {
        if self.scope != url {
            return Err(auth_refused());
        }
        if allow_clone
            && matches!(cache.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(());
        }
        if cache.is_symlink() || cache.join(".git").is_symlink() || !cache.join(".git").is_dir() {
            return Err(auth_refused());
        }
        let output = base_git(cache)
            .arg("-C")
            .arg(cache)
            .args([
                "--git-dir=.git",
                "config",
                "--null",
                "--get-regexp",
                r"^(remote\.origin\.(url|pushurl)|url\..*\.(insteadof|pushinsteadof))$",
            ])
            .output()
            .map_err(|_| auth_refused())?;
        let config = std::str::from_utf8(&output.stdout).map_err(|_| auth_refused())?;
        let mut origin = None;
        let mut push = None;
        for entry in config.split_terminator('\0') {
            match entry.split_once('\n') {
                Some(("remote.origin.url", value)) if origin.is_none() => origin = Some(value),
                Some(("remote.origin.pushurl", value)) if push.is_none() => push = Some(value),
                _ => return Err(auth_refused()),
            }
        }
        if !output.status.success() || origin != Some(url) || push.unwrap_or(url) != url {
            return Err(auth_refused());
        }
        Ok(())
    }
}

fn auth_refused() -> WorkspaceError {
    WorkspaceError("authenticated git operation refused".into())
}

fn base_git_auth(_home: &Path, auth: Option<&RemoteAuth>) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear();
    cmd.env(
        "PATH",
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
    );
    // Never read global/system config from a HOME that may be writable by the
    // worker (e.g. /data/workspace). All config comes only from the controlled
    // environment below (safe.directory and, when needed, the HTTP header).
    cmd.env("HOME", "/nonexistent");
    cmd.env("XDG_CONFIG_HOME", "/nonexistent");
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd.env("GIT_CONFIG_SYSTEM", "/dev/null");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    // The container runs as root over the /data volume (uid 10001); accepting
    // the managed repository avoids git's "dubious ownership" error.
    cmd.env("GIT_CONFIG_COUNT", "1");
    cmd.env("GIT_CONFIG_KEY_0", "safe.directory");
    cmd.env("GIT_CONFIG_VALUE_0", "*");
    if let Some(auth) = auth {
        cmd.env("GIT_CONFIG_COUNT", "3");
        cmd.env(
            "GIT_CONFIG_KEY_1",
            format!("http.{}.extraheader", auth.scope),
        );
        cmd.env("GIT_CONFIG_VALUE_1", &auth.header);
        cmd.env("GIT_CONFIG_KEY_2", "http.followRedirects");
        cmd.env("GIT_CONFIG_VALUE_2", "false");
    }
    cmd
}

fn base_git(home: &Path) -> Command {
    base_git_auth(home, None)
}

fn git_output_auth(
    cwd: &Path,
    args: &[&str],
    home: &Path,
    auth: Option<&RemoteAuth>,
) -> Result<(bool, String, String), WorkspaceError> {
    let mut cmd = base_git_auth(home, auth);
    cmd.arg("-C").arg(cwd).args(args);
    let out = cmd
        .output()
        .map_err(|e| WorkspaceError(format!("failed to run git: {e}")))?;
    if auth.is_some() && !out.status.success() {
        return Err(auth_refused());
    }
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

fn git_output(
    cwd: &Path,
    args: &[&str],
    home: &Path,
) -> Result<(bool, String, String), WorkspaceError> {
    git_output_auth(cwd, args, home, None)
}

pub struct WorkspaceManager {
    pub root: PathBuf,
    pub workers_root: PathBuf,
    incoming: PathBuf,
}

impl WorkspaceManager {
    pub fn new(root: &str) -> Result<Self, WorkspaceError> {
        let base = PathBuf::from(root);
        let workers_base = std::env::var("ORCHESTRATOR_WORKERS_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| base.clone());
        fs::create_dir_all(&base)
            .map_err(|e| WorkspaceError(format!("failed to create workspace: {e}")))?;
        // The workspace root is read-only for the agent uid/gid (infra group
        // 0750): the worker only writes to worktrees/<project> and
        // incoming/<project>, prepared by the orchestrator with 2770. Thus the
        // agent cannot replace the repos/<project> cache or create links in the
        // directories controlled by the control plane.
        set_group_infra(&base)?;
        fs::set_permissions(&base, fs::Permissions::from_mode(0o750)).map_err(|e| {
            WorkspaceError(format!(
                "failed to set permissions on {}: {e}",
                base.display()
            ))
        })?;
        for sub in ["repos", "ci-logs"] {
            ensure_secure_dir(&base.join(sub), 0o750, true)
                .map_err(|e| WorkspaceError(format!("failed to create {sub}: {}", e.0)))?;
        }
        ensure_secure_dir(&workers_base.join("worktrees"), 0o750, true)
            .map_err(|e| WorkspaceError(format!("failed to create worktrees: {}", e.0)))?;
        ensure_secure_dir(&base.join("incoming"), 0o750, true)
            .map_err(|e| WorkspaceError(format!("failed to create incoming: {}", e.0)))?;
        let root = fs::canonicalize(&base)
            .map_err(|e| WorkspaceError(format!("failed to resolve {base:?}: {e}")))?;
        let workers_root = fs::canonicalize(&workers_base).map_err(|e| {
            WorkspaceError(format!(
                "failed to resolve workers root {}: {e}",
                workers_base.display()
            ))
        })?;
        let incoming = root.join("incoming");
        Ok(Self {
            root,
            workers_root,
            incoming,
        })
    }

    pub fn has_inbox(base: &Path, agent: &str) -> Result<bool, WorkspaceError> {
        if !safe_agent(agent) || !inbox_dir(base, false)? {
            return Err(WorkspaceError("invalid agent or inbox root".into()));
        }
        inbox_dir(&base.join(agent), false)
    }

    pub fn with_inbox(mut self, base: &Path, agent: &str) -> Result<Self, WorkspaceError> {
        if !Self::has_inbox(base, agent)? {
            return Err(WorkspaceError("inbox volume missing".into()));
        }
        self.incoming = base.join(agent).join("incoming");
        // New volume: Ok(false) indicates absence. Errors (including symlinks)
        // abort preparation before any chmod/chown.
        if !inbox_dir(&self.incoming, false)? {
            fs::create_dir_all(&self.incoming)
                .map_err(|e| WorkspaceError(format!("failed to initialize incoming: {e}")))?;
        }
        ensure_secure_dir(&self.incoming, 0o750, true)?;
        Ok(self)
    }

    pub fn worktree_path(
        &self,
        project_id: &str,
        agent_id: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("invalid project_id: {project_id}")));
        }
        if !safe_agent(agent_id) {
            return Err(WorkspaceError(format!("invalid agent_id: {agent_id}")));
        }
        Ok(self
            .workers_root
            .join("worktrees")
            .join(project_id)
            .join(format!("agent-{agent_id}")))
    }

    /// Prepares the only directories writable by the worker agent for the
    /// project: `worktrees/<project>` (checkouts) and `incoming/<project>`
    /// (bundles exported by the worker). Both are root:infra 2770; the
    /// `repos/<project>` cache and the root remain read-only for the group.
    pub fn ensure_worker_dirs(&self, project_id: &str) -> Result<(), WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("invalid project_id: {project_id}")));
        }
        let worktrees = self.workers_root.join("worktrees").join(project_id);
        ensure_secure_dir(&worktrees, 0o2770, true)?;
        let incoming = self.incoming.join(project_id);
        inbox_dir(&self.incoming, false)?;
        inbox_dir(&incoming, true)?;
        ensure_secure_dir(&incoming, 0o2770, true)?;
        Ok(())
    }

    /// Path of the bundle exported by the worker (`incoming/<project>/<branch>.bundle`)
    /// as a single filename component (no agent-controlled subdirectories).
    pub fn incoming_bundle_path(
        &self,
        project_id: &str,
        branch: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("invalid project_id: {project_id}")));
        }
        let component = branch_file_component(branch)?;
        Ok(self
            .incoming
            .join(project_id)
            .join(format!("{component}.bundle")))
    }

    /// Imports the worker bundle into the control plane's trusted cache.
    /// The bundle is just a regular data file: we validate type/size, read it
    /// via O_NOFOLLOW/O_NONBLOCK and copy it to a root-owned file in the cache
    /// before running `git fetch` with isolated config (no credentials)
    /// against the cache, never against the agent-writable checkout. If the
    /// bundle does not exist, returns Ok(false).
    pub fn import_worker_bundle(
        &self,
        project_id: &str,
        branch: &str,
    ) -> Result<bool, WorkspaceError> {
        self.fetch_bundle(project_id, branch, None)
    }

    pub(crate) fn fetch_bundle(
        &self,
        project_id: &str,
        branch: &str,
        checkpoint: Option<&str>,
    ) -> Result<bool, WorkspaceError> {
        let bundle = self.incoming_bundle_path(project_id, branch)?;
        if !inbox_dir(&self.incoming, false)? || !inbox_dir(&self.incoming.join(project_id), true)?
        {
            return Ok(false);
        }
        let meta = match fs::symlink_metadata(&bundle) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(WorkspaceError(format!(
                    "failed to inspect bundle {}: {err}",
                    bundle.display()
                )))
            }
        };
        if meta.file_type().is_symlink() {
            return Err(WorkspaceError(format!(
                "worker bundle rejected (symlink): {}",
                bundle.display()
            )));
        }
        if !meta.is_file() {
            return Err(WorkspaceError(format!(
                "worker bundle is not a regular file: {}",
                bundle.display()
            )));
        }
        if meta.len() > MAX_WORKER_BUNDLE_BYTES {
            return Err(WorkspaceError(format!(
                "worker bundle exceeds the limit of {MAX_WORKER_BUNDLE_BYTES} bytes"
            )));
        }
        let cache = self.repo_cache_path(project_id)?;
        if !cache.join(".git").is_dir() {
            return Err(WorkspaceError(format!(
                "project cache {project_id} does not exist for bundle import"
            )));
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&bundle)
            .map_err(|e| {
                WorkspaceError(format!(
                    "failed to safely open bundle {}: {e}",
                    bundle.display()
                ))
            })?;
        let opened_meta = file
            .metadata()
            .map_err(|e| WorkspaceError(format!("failed to read bundle metadata: {e}")))?;
        if !opened_meta.is_file() || opened_meta.len() > MAX_WORKER_BUNDLE_BYTES {
            return Err(WorkspaceError(
                "worker bundle invalid after open (type/size)".into(),
            ));
        }
        let tmpdir = cache.join(".git").join("worker-imports");
        ensure_secure_dir(&tmpdir, 0o700, false)?;
        let tmp_path = tmpdir.join(format!("{}.bundle", crate::util::random_hex(8)));
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|e| WorkspaceError(format!("failed to create temporary bundle: {e}")))?;
        let mut limited = file.take(MAX_WORKER_BUNDLE_BYTES + 1);
        let copied = std::io::copy(&mut limited, &mut out)
            .map_err(|e| WorkspaceError(format!("failed to copy worker bundle: {e}")))?;
        drop(out);
        if copied == 0 || copied > MAX_WORKER_BUNDLE_BYTES {
            let _ = fs::remove_file(&tmp_path);
            return Err(WorkspaceError(
                "worker bundle empty or over the limit".into(),
            ));
        }
        let tmp_str = tmp_path.to_string_lossy().to_string();
        let source = format!("refs/heads/{branch}");
        let result = if let Some(expected) = checkpoint {
            // Inspect the private copy. Fetch objects only; the transaction
            // promotes the verified commit after validating the lease.
            git_output(&cache, &["bundle", "list-heads", &tmp_str], &self.root).and_then(
                |(ok, heads, _)| {
                    if !ok || heads != format!("{expected} {source}") {
                        return Ok((false, String::new(), "bundle checkpoint mismatch".into()));
                    }
                    git_output(
                        &cache,
                        &[
                            "fetch",
                            "--no-tags",
                            "--no-write-fetch-head",
                            &tmp_str,
                            &source,
                        ],
                        &self.root,
                    )
                },
            )
        } else {
            git_output(
                &cache,
                &[
                    "fetch",
                    "--no-tags",
                    &tmp_str,
                    &format!("+{source}:{source}"),
                ],
                &self.root,
            )
        };
        let _ = fs::remove_file(&tmp_path);
        let (ok, _, stderr) = result?;
        if !ok {
            return Err(WorkspaceError(format!(
                "failed to import worker bundle for {branch}: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        // The bundle in incoming/ is not removed here to avoid a race with an
        // atomic re-export by the worker; it is only inert data and the import
        // is idempotent (the worker rewrites the file via rename).
        Ok(true)
    }

    /// Materializes a root-owned checkout of the trusted branch/head from the
    /// cache for CI. The clone is made from the control plane cache (never from
    /// an agent-writable worktree), with isolated config/env; the clone HEAD
    /// must be exactly the observed `head_sha`. The caller removes the
    /// directory at the end.
    pub fn export_branch_checkout(
        &self,
        project_id: &str,
        branch: &str,
        head_sha: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("invalid project_id: {project_id}")));
        }
        if !valid_branch(branch) {
            return Err(WorkspaceError(format!("invalid branch: {branch}")));
        }
        if !(40..=64).contains(&head_sha.len()) || !head_sha.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err(WorkspaceError(format!("invalid head_sha: {head_sha}")));
        }
        let cache = self.repo_cache_path(project_id)?;
        if !cache.join(".git").is_dir() {
            return Err(WorkspaceError(format!(
                "project cache {project_id} does not exist for CI checkout"
            )));
        }
        let ci_root = self.root.join("ci-checkouts").join(project_id);
        ensure_secure_dir(&ci_root, 0o750, true)?;
        let dest = ci_root.join(format!(
            "{}-{}",
            &head_sha[..12],
            crate::util::random_hex(6)
        ));
        if dest.exists() {
            return Err(WorkspaceError(format!(
                "CI checkout already exists: {}",
                dest.display()
            )));
        }
        let mut cmd = base_git(&self.root);
        cmd.arg("clone")
            .arg("--no-local")
            .arg("--depth")
            .arg("1")
            .arg("--single-branch")
            .arg("--branch")
            .arg(branch)
            .arg("--no-tags")
            .arg(&cache)
            .arg(&dest);
        let out = cmd
            .output()
            .map_err(|e| WorkspaceError(format!("failed to run CI git clone: {e}")))?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&dest);
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(WorkspaceError(format!(
                "failed to export CI checkout of {branch}: {}",
                err.trim().chars().take(1000).collect::<String>()
            )));
        }
        set_group_infra(&dest)?;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o750)).map_err(|e| {
            WorkspaceError(format!(
                "failed to set permissions on CI checkout {}: {e}",
                dest.display()
            ))
        })?;
        let (ok, sha, stderr) = git_output(&dest, &["rev-parse", "HEAD"], &self.root)?;
        if !ok || sha != head_sha {
            let _ = fs::remove_dir_all(&dest);
            return Err(WorkspaceError(format!(
                "CI checkout of {branch} does not match the observed head ({head_sha}): {}",
                if ok { sha } else { stderr }
            )));
        }
        Ok(dest)
    }

    /// Project git cache in the control plane volume (`repos/<project>`):
    /// used for PM/merge/conflict/CI without setting up the workers' checkout.
    pub fn repo_cache_path(&self, project_id: &str) -> Result<PathBuf, WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("invalid project_id: {project_id}")));
        }
        Ok(self.root.join("repos").join(project_id))
    }

    pub fn canonical_repo(&self, project_id: &str) -> Result<PathBuf, WorkspaceError> {
        self.repo_cache_path(project_id)
    }

    /// Rejects git sources/origins inside worktrees writable by the agent:
    /// the control plane must never run git there.
    fn reject_worker_writable_source(
        &self,
        path: &Path,
        label: &str,
    ) -> Result<(), WorkspaceError> {
        let worktrees = self.workers_root.join("worktrees");
        if let (Ok(candidate), Ok(wt)) = (fs::canonicalize(path), fs::canonicalize(&worktrees)) {
            if candidate.starts_with(&wt) {
                return Err(WorkspaceError(format!(
                    "{label} rejected inside worker-writable worktree: {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    pub fn import_repo(
        &self,
        project_id: &str,
        source_repo: &str,
        bare: bool,
    ) -> Result<PathBuf, WorkspaceError> {
        let source = PathBuf::from(source_repo);
        if !source.is_dir() {
            return Err(WorkspaceError(format!(
                "repo_path does not exist: {}",
                source.display()
            )));
        }
        self.reject_worker_writable_source(&source, "source repo")?;
        let dest = self.canonical_repo(project_id)?;
        if dest.exists() {
            return Ok(dest);
        }
        let mut cmd = base_git(&self.root);
        cmd.arg("clone").arg("--no-hardlinks");
        if bare {
            cmd.arg("--bare");
        }
        cmd.arg(&source).arg(&dest);
        let out = cmd
            .output()
            .map_err(|e| WorkspaceError(format!("failed to run git clone: {e}")))?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&dest);
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(WorkspaceError(format!(
                "failed to import repo {project_id}: {}",
                err.trim().chars().take(1000).collect::<String>()
            )));
        }
        Ok(dest)
    }

    /// Synchronizes the project git cache from the source repo (typically the
    /// GitHub clone managed by the infra). Creates the cache on the first pull.
    pub fn sync_repo_pull(
        &self,
        project_id: &str,
        source_repo: &str,
        base_branch: &str,
    ) -> Result<Value, WorkspaceError> {
        self.sync_pull_source(project_id, source_repo, base_branch, None, false)
    }

    /// Synchronizes the git cache directly from an HTTPS remote (GitHub App),
    /// authenticating with a temporary header via `RemoteAuth`.
    pub fn sync_remote_pull(
        &self,
        project_id: &str,
        remote_url: &str,
        base_branch: &str,
        auth: Option<&RemoteAuth>,
    ) -> Result<Value, WorkspaceError> {
        self.sync_pull_source(project_id, remote_url, base_branch, auth, true)
    }

    fn sync_pull_source(
        &self,
        project_id: &str,
        source_repo: &str,
        base_branch: &str,
        auth: Option<&RemoteAuth>,
        remote: bool,
    ) -> Result<Value, WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("invalid project_id: {project_id}")));
        }
        if !safe_ref(base_branch) {
            return Err(WorkspaceError(format!(
                "invalid base_branch: {base_branch}"
            )));
        }
        let dest = self.repo_cache_path(project_id)?;
        if let Some(auth) = auth {
            auth.check_cache(&dest, source_repo, true)?;
        } else if remote {
            if !(source_repo.starts_with("https://") || source_repo.starts_with("http://")) {
                return Err(WorkspaceError(format!(
                    "invalid remote (use https://): {source_repo}"
                )));
            }
        } else {
            let source = PathBuf::from(source_repo);
            if !source.is_dir() {
                return Err(WorkspaceError(format!(
                    "source repo does not exist: {}",
                    source.display()
                )));
            }
            self.reject_worker_writable_source(&source, "source repo")?;
            // A local fetch must never replace refs under an HTTP origin.
            if dest.join(".git").is_dir() {
                let (ok, origin, _) =
                    git_output(&dest, &["remote", "get-url", "--all", "origin"], &dest)?;
                if !ok || origin.lines().count() != 1 || !Path::new(&origin).is_absolute() {
                    return Err(WorkspaceError(
                        "local sync requires a local cache origin".into(),
                    ));
                }
            }
            if !(source.join(".git").exists() || source.join("HEAD").exists()) {
                return Err(WorkspaceError(format!(
                    "source repo is not git: {}",
                    source.display()
                )));
            }
        }
        let mut cloned = false;
        if !dest.join(".git").is_dir() {
            if dest.exists() && auth.is_none() {
                fs::remove_dir_all(&dest)
                    .map_err(|e| WorkspaceError(format!("failed to clean old cache: {e}")))?;
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    WorkspaceError(format!("failed to create cache directory: {e}"))
                })?;
            }
            let mut cmd = base_git_auth(&self.root, auth);
            cmd.arg("clone")
                .arg("--no-hardlinks")
                .arg("--branch")
                .arg(base_branch)
                .arg(source_repo)
                .arg(&dest);
            let out = cmd
                .output()
                .map_err(|e| WorkspaceError(format!("failed to clone cache: {e}")))?;
            if !out.status.success() {
                if auth.is_some() {
                    return Err(auth_refused());
                }
                let _ = fs::remove_dir_all(&dest);
                let err = String::from_utf8_lossy(&out.stderr);
                return Err(WorkspaceError(format!(
                    "failed to import cache {project_id}: {}",
                    err.trim().chars().take(1000).collect::<String>()
                )));
            }
            if !dest.join(".git").is_dir() {
                let _ = fs::remove_dir_all(&dest);
                return Err(WorkspaceError(
                    "cache is not self-contained (external gitdir detected)".into(),
                ));
            }
            cloned = true;
        } else {
            if remote && auth.is_none() {
                let _ = git_output(&dest, &["remote", "set-url", "origin", source_repo], &dest);
            }
            let refspec = format!("+refs/heads/{base_branch}:refs/remotes/origin/{base_branch}");
            let (ok, _, stderr) = git_output_auth(
                &dest,
                &["fetch", "--no-tags", source_repo, &refspec],
                &dest,
                auth,
            )?;
            if !ok {
                return Err(WorkspaceError(format!(
                    "failed to update cache {project_id}: {}",
                    stderr.chars().take(1000).collect::<String>()
                )));
            }
            let target = format!("refs/remotes/origin/{base_branch}");
            let (ok, _, stderr) = git_output(
                &dest,
                &["checkout", "-f", "-B", base_branch, &target],
                &dest,
            )?;
            if !ok {
                return Err(WorkspaceError(format!(
                    "failed to reset {base_branch} in cache {project_id}: {}",
                    stderr.chars().take(1000).collect::<String>()
                )));
            }
            let _ = git_output(&dest, &["clean", "-fd"], &dest);
        }
        let (ok, sha, stderr) = git_output(
            &dest,
            &["rev-parse", &format!("refs/heads/{base_branch}")],
            &dest,
        )?;
        if !ok {
            return Err(WorkspaceError(format!(
                "cache head unavailable: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        Ok(json!({
            "project_id": project_id,
            "path": dest.to_string_lossy(),
            "base_branch": base_branch,
            "head_sha": sha,
            "cloned": cloned,
        }))
    }

    /// Publishes a feature branch from the cache to the HTTPS remote (GitHub
    /// App) using a temporary authorization header.
    pub fn push_branch_to_remote(
        &self,
        project_id: &str,
        branch: &str,
        remote_url: &str,
        auth: Option<&RemoteAuth>,
    ) -> Result<Value, WorkspaceError> {
        if !valid_branch(branch) {
            return Err(WorkspaceError(format!("invalid branch: {branch}")));
        }
        self.push_ref_to_remote(project_id, branch, remote_url, auth)
    }

    /// Publishes the base branch (e.g. main) from the cache to the HTTPS
    /// remote; used when the merge happens in the local canonical repo and
    /// must be reflected on GitHub, or for administrative sync.
    pub fn push_base_branch_to_remote(
        &self,
        project_id: &str,
        branch: &str,
        remote_url: &str,
        auth: Option<&RemoteAuth>,
    ) -> Result<Value, WorkspaceError> {
        if !safe_ref(branch) {
            return Err(WorkspaceError(format!("invalid base branch: {branch}")));
        }
        self.push_ref_to_remote(project_id, branch, remote_url, auth)
    }

    fn push_ref_to_remote(
        &self,
        project_id: &str,
        branch: &str,
        remote_url: &str,
        auth: Option<&RemoteAuth>,
    ) -> Result<Value, WorkspaceError> {
        let dest = self.repo_cache_path(project_id)?;
        if let Some(auth) = auth {
            auth.check_cache(&dest, remote_url, false)?;
        } else if !(remote_url.starts_with("https://") || remote_url.starts_with("http://")) {
            return Err(WorkspaceError(format!(
                "invalid remote (use https://): {remote_url}"
            )));
        }
        if !dest.join(".git").is_dir() {
            return Err(WorkspaceError(format!(
                "project cache {project_id} does not exist"
            )));
        }
        let (ok, sha, stderr) = git_output(
            &dest,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
            &dest,
        )?;
        if !ok {
            return Err(WorkspaceError(format!(
                "branch {branch} missing from cache: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
        let (ok, out, stderr) = git_output_auth(
            &dest,
            &["push", "--porcelain", remote_url, &refspec],
            &dest,
            auth,
        )?;
        if !ok {
            return Err(WorkspaceError(format!(
                "git push of {branch} failed (rebase/update the branch): {}",
                stderr.chars().take(1200).collect::<String>()
            )));
        }
        let mut result = json!({
            "project_id": project_id,
            "branch": branch,
            "head_sha": sha,
        });
        if auth.is_none() {
            result["remote"] = json!(remote_url);
            result["detail"] = json!(out.chars().take(2000).collect::<String>());
        }
        Ok(result)
    }

    /// Updates the cache with the remote branch of a PR (GitHub) and returns
    /// the SHA.
    pub fn fetch_remote_branch(
        &self,
        project_id: &str,
        branch: &str,
        remote_url: &str,
        auth: Option<&RemoteAuth>,
    ) -> Result<String, WorkspaceError> {
        if !valid_branch(branch) {
            return Err(WorkspaceError(format!("invalid branch: {branch}")));
        }
        let dest = self.repo_cache_path(project_id)?;
        if let Some(auth) = auth {
            auth.check_cache(&dest, remote_url, false)?;
        } else if !(remote_url.starts_with("https://") || remote_url.starts_with("http://")) {
            return Err(WorkspaceError(format!(
                "invalid remote (use https://): {remote_url}"
            )));
        }
        if !dest.join(".git").is_dir() {
            return Err(WorkspaceError(format!(
                "project cache {project_id} does not exist"
            )));
        }
        let refspec_remote = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
        let refspec_local = format!("+refs/heads/{branch}:refs/heads/{branch}");
        let (ok, _, stderr) = git_output_auth(
            &dest,
            &[
                "fetch",
                "--no-tags",
                remote_url,
                &refspec_remote,
                &refspec_local,
            ],
            &dest,
            auth,
        )?;
        if !ok {
            return Err(WorkspaceError(format!(
                "failed to fetch remote branch {branch}: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        let (ok, sha, stderr) = git_output(
            &dest,
            &[
                "rev-parse",
                "--verify",
                &format!("refs/remotes/origin/{branch}"),
            ],
            &dest,
        )?;
        if !ok {
            return Err(WorkspaceError(format!(
                "remote branch {branch} has no SHA: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        Ok(sha)
    }

    /// Moves the base branch from the cache back to the source repo
    /// (fast-forward only), to publish the merge in the canonical repo.
    pub fn sync_repo_push(
        &self,
        project_id: &str,
        origin_repo: &str,
        base_branch: &str,
    ) -> Result<Value, WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("invalid project_id: {project_id}")));
        }
        if !safe_ref(base_branch) {
            return Err(WorkspaceError(format!(
                "invalid base_branch: {base_branch}"
            )));
        }
        let dest = self.repo_cache_path(project_id)?;
        if !dest.join(".git").is_dir() {
            return Err(WorkspaceError(format!(
                "project cache {project_id} does not exist"
            )));
        }
        let origin = PathBuf::from(origin_repo);
        if !origin.is_dir() {
            return Err(WorkspaceError(format!(
                "source repo does not exist: {}",
                origin.display()
            )));
        }
        self.reject_worker_writable_source(&origin, "source repo")?;
        let is_worktree = origin.join(".git").is_dir();
        if !is_worktree && !origin.join("HEAD").exists() {
            return Err(WorkspaceError(format!(
                "source repo is not git: {}",
                origin.display()
            )));
        }
        let (ok, sha, stderr) = git_output(
            &dest,
            &["rev-parse", &format!("refs/heads/{base_branch}")],
            &dest,
        )?;
        if !ok {
            return Err(WorkspaceError(format!(
                "branch {base_branch} missing from cache: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        let dest_str = dest.to_string_lossy().to_string();
        let refspec = format!("+refs/heads/{base_branch}:refs/remotes/orchestrator/{base_branch}");
        let (ok, _, stderr) = git_output(
            &origin,
            &["fetch", "--no-tags", &dest_str, &refspec],
            &origin,
        )?;
        if !ok {
            return Err(WorkspaceError(format!(
                "failed to fetch cache into origin: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        let old = git_output(
            &origin,
            &[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{base_branch}"),
            ],
            &origin,
        )
        .ok()
        .filter(|(ok, value, _)| *ok && !value.is_empty())
        .map(|(_, value, _)| value);
        if let Some(old_sha) = old.as_deref() {
            if old_sha != sha {
                let (ok, _, stderr) = git_output(
                    &origin,
                    &["merge-base", "--is-ancestor", old_sha, &sha],
                    &origin,
                )?;
                if !ok {
                    return Err(WorkspaceError(format!(
                        "origin {base_branch} is not an ancestor of the merge (non-fast-forward): {}",
                        stderr.chars().take(1000).collect::<String>()
                    )));
                }
            }
        }
        let current = git_output(
            &origin,
            &["symbolic-ref", "--quiet", "--short", "HEAD"],
            &origin,
        )
        .ok()
        .filter(|(ok, value, _)| *ok && !value.is_empty())
        .map(|(_, value, _)| value)
        .unwrap_or_default();
        let (method, out) = if is_worktree && current == base_branch {
            let remote_ref = format!("refs/remotes/orchestrator/{base_branch}");
            let (ok, out, stderr) =
                git_output(&origin, &["merge", "--ff-only", &remote_ref], &origin)?;
            if !ok {
                return Err(WorkspaceError(format!(
                    "failed to advance {base_branch} at origin: {}",
                    stderr.chars().take(1000).collect::<String>()
                )));
            }
            ("merge_ff_only", out)
        } else {
            let (ok, out, stderr) = git_output(
                &origin,
                &["update-ref", &format!("refs/heads/{base_branch}"), &sha],
                &origin,
            )?;
            if !ok {
                return Err(WorkspaceError(format!(
                    "failed to update {base_branch} at origin: {}",
                    stderr.chars().take(1000).collect::<String>()
                )));
            }
            ("update_ref", out)
        };
        Ok(json!({
            "project_id": project_id,
            "origin_head_sha": sha,
            "base_branch": base_branch,
            "method": method,
            "origin_branch": current,
            "detail": out,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::OsString;

    fn env_map(cmd: &Command) -> HashMap<String, OsString> {
        cmd.get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().to_string(), v?.to_os_string())))
            .collect()
    }

    #[test]
    fn git_auth_env_scopes_header_and_never_puts_token_in_args() {
        let auth = RemoteAuth::for_url(
            "https://github.com/ruanzerah/exodus.git",
            "Authorization: Basic c2VjcmV0",
        )
        .expect("https auth");
        assert_eq!(auth.scope, "https://github.com/ruanzerah/exodus.git");
        let cmd = base_git_auth(Path::new("/tmp"), Some(&auth));
        let env = env_map(&cmd);
        assert_eq!(env.get("GIT_CONFIG_COUNT").unwrap(), "3");
        assert_eq!(env.get("GIT_CONFIG_KEY_2").unwrap(), "http.followRedirects");
        assert_eq!(env.get("GIT_CONFIG_VALUE_2").unwrap(), "false");
        assert_eq!(
            env.get("GIT_CONFIG_KEY_1").unwrap(),
            "http.https://github.com/ruanzerah/exodus.git.extraheader"
        );
        assert_eq!(
            env.get("GIT_CONFIG_VALUE_1").unwrap(),
            "Authorization: Basic c2VjcmV0"
        );
        // The token/key does not appear in the process arguments.
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert!(args.is_empty());
        // Without auth, only safe.directory is configured; global/system config
        // and HOME do not point to directories the worker could write to.
        let plain = base_git_auth(Path::new("/tmp"), None);
        let plain_env = env_map(&plain);
        assert_eq!(plain_env.get("GIT_CONFIG_COUNT").unwrap(), "1");
        assert!(!plain_env.contains_key("GIT_CONFIG_KEY_1"));
        assert_eq!(plain_env.get("GIT_CONFIG_GLOBAL").unwrap(), "/dev/null");
        assert_eq!(plain_env.get("GIT_CONFIG_NOSYSTEM").unwrap(), "1");
        assert_eq!(plain_env.get("HOME").unwrap(), "/nonexistent");
    }

    #[test]
    fn remote_auth_rejects_non_http_urls() {
        assert!(RemoteAuth::for_url("git@github.com:owner/repo.git", "x").is_none());
        assert!(RemoteAuth::for_url("file:///tmp/repo", "x").is_none());
        assert!(RemoteAuth::for_url("https:///nohost", "x").is_none());
        assert!(RemoteAuth::for_url("https://user:fixture@localhost/repo", "x").is_none());
        assert!(RemoteAuth::for_url("https://localhost/repo?token=fixture", "x").is_none());
    }

    #[test]
    fn push_helpers_validate_branch_names() {
        let tmp = std::env::temp_dir().join(format!(
            "orch-ws-auth-{}-{}",
            std::process::id(),
            crate::util::random_hex(6)
        ));
        fs::create_dir_all(&tmp).unwrap();
        let wm = WorkspaceManager::new(&tmp.to_string_lossy()).unwrap();
        let err = wm
            .push_branch_to_remote("proj", "main", "https://github.com/o/r.git", None)
            .unwrap_err();
        assert!(err.0.contains("invalid branch"), "{err}");
        let err = wm
            .push_base_branch_to_remote("proj", "main;rm -rf", "https://github.com/o/r.git", None)
            .unwrap_err();
        assert!(err.0.contains("invalid base branch"), "{err}");
        let err = wm
            .push_base_branch_to_remote("proj", "main", "https://github.com/o/r.git", None)
            .unwrap_err();
        assert!(err.0.contains("project cache proj does not exist"), "{err}");
        let _ = fs::remove_dir_all(&tmp);
    }
}
