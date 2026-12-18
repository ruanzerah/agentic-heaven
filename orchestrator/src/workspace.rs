use serde_json::{json, Value};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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

fn base_git(home: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear();
    cmd.env(
        "PATH",
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
    );
    cmd.env("HOME", home);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    // O container roda como root sobre o volume /data (uid 10001); aceitar o
    // repositorio gerenciado evita o erro de "dubious ownership" do git.
    cmd.env("GIT_CONFIG_COUNT", "1");
    cmd.env("GIT_CONFIG_KEY_0", "safe.directory");
    cmd.env("GIT_CONFIG_VALUE_0", "*");
    cmd
}

fn git_output(
    cwd: &Path,
    args: &[&str],
    home: &Path,
) -> Result<(bool, String, String), WorkspaceError> {
    let mut cmd = base_git(home);
    cmd.arg("-C").arg(cwd).args(args);
    let out = cmd
        .output()
        .map_err(|e| WorkspaceError(format!("falha ao executar git: {e}")))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

pub struct WorkspaceManager {
    pub root: PathBuf,
    pub workers_root: PathBuf,
}

impl WorkspaceManager {
    pub fn new(root: &str) -> Result<Self, WorkspaceError> {
        let base = PathBuf::from(root);
        let workers_base = std::env::var("ORCHESTRATOR_WORKERS_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| base.clone());
        for sub in ["repos", "ci-logs"] {
            fs::create_dir_all(base.join(sub))
                .map_err(|e| WorkspaceError(format!("nao consegui criar {sub}: {e}")))?;
        }
        fs::create_dir_all(workers_base.join("worktrees"))
            .map_err(|e| WorkspaceError(format!("nao consegui criar worktrees: {e}")))?;
        let root = fs::canonicalize(&base)
            .map_err(|e| WorkspaceError(format!("nao consegui resolver {root}: {e}")))?;
        let workers_root = fs::canonicalize(&workers_base).map_err(|e| {
            WorkspaceError(format!(
                "nao consegui resolver workers root {}: {e}",
                workers_base.display()
            ))
        })?;
        Ok(Self { root, workers_root })
    }

    pub fn worktree_path(
        &self,
        project_id: &str,
        agent_id: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("project_id invalido: {project_id}")));
        }
        if !safe_agent(agent_id) {
            return Err(WorkspaceError(format!("agent_id invalido: {agent_id}")));
        }
        Ok(self
            .workers_root
            .join("worktrees")
            .join(project_id)
            .join(format!("agent-{agent_id}")))
    }

    /// Cache git do projeto no volume do control plane (`repos/<project>`):
    /// usado para PM/merge/conflito/CI sem montar o checkout dos workers.
    pub fn repo_cache_path(&self, project_id: &str) -> Result<PathBuf, WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("project_id invalido: {project_id}")));
        }
        Ok(self.root.join("repos").join(project_id))
    }

    pub fn canonical_repo(&self, project_id: &str) -> Result<PathBuf, WorkspaceError> {
        self.repo_cache_path(project_id)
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
                "repo_path nao existe: {}",
                source.display()
            )));
        }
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
            .map_err(|e| WorkspaceError(format!("falha ao executar git clone: {e}")))?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&dest);
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(WorkspaceError(format!(
                "falha ao importar repo {project_id}: {}",
                err.trim().chars().take(1000).collect::<String>()
            )));
        }
        Ok(dest)
    }

    pub fn prepare_checkout(
        &self,
        project_id: &str,
        repo_path: &str,
        agent_id: &str,
        branch: &str,
        base_branch: &str,
    ) -> Result<Value, WorkspaceError> {
        if !valid_branch(branch) {
            return Err(WorkspaceError(format!("branch invalida: {branch}")));
        }
        let dest = self.worktree_path(project_id, agent_id)?;
        let source = PathBuf::from(repo_path);
        if !source.is_dir() {
            return Err(WorkspaceError(format!(
                "repo_path nao existe: {}",
                source.display()
            )));
        }
        if dest.exists() {
            fs::remove_dir_all(&dest)
                .map_err(|e| WorkspaceError(format!("nao consegui limpar checkout antigo: {e}")))?;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                WorkspaceError(format!("nao consegui criar diretorio do checkout: {e}"))
            })?;
        }
        let mut cmd = base_git(&self.root);
        cmd.arg("clone")
            .arg("--no-hardlinks")
            .arg("--branch")
            .arg(base_branch)
            .arg(&source)
            .arg(&dest);
        let out = cmd
            .output()
            .map_err(|e| WorkspaceError(format!("falha ao executar git clone: {e}")))?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&dest);
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(WorkspaceError(format!(
                "falha ao clonar checkout {project_id}/{agent_id}: {}",
                err.trim().chars().take(1000).collect::<String>()
            )));
        }
        // Clone autocontido: .git e diretorio proprio, sem gitdir apontando para fora.
        if !dest.join(".git").is_dir() {
            let _ = fs::remove_dir_all(&dest);
            return Err(WorkspaceError(
                "checkout nao ficou autocontido (gitdir externo detectado)".into(),
            ));
        }
        let (ok, _, stderr) = git_output(&dest, &["checkout", "-B", branch], &dest)?;
        if !ok {
            let _ = fs::remove_dir_all(&dest);
            return Err(WorkspaceError(format!(
                "falha ao criar branch {branch}: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        Ok(json!({
            "project_id": project_id,
            "agent_id": agent_id,
            "path": dest.to_string_lossy(),
            "branch": branch,
            "base_branch": base_branch,
            "self_contained": true,
        }))
    }

    pub fn commit_all(&self, path: &str, message: &str) -> Result<String, WorkspaceError> {
        let repo = PathBuf::from(path);
        let (ok, _, stderr) = git_output(&repo, &["add", "-A"], &repo)?;
        if !ok {
            return Err(WorkspaceError(format!(
                "git add falhou: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        let (ok, _, stderr) = git_output(
            &repo,
            &[
                "-c",
                "user.name=OpenCode Orchestrator",
                "-c",
                "user.email=orchestrator@localhost",
                "commit",
                "--allow-empty",
                "-m",
                message,
            ],
            &repo,
        )?;
        if !ok {
            return Err(WorkspaceError(format!(
                "commit falhou: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        let (ok, sha, stderr) = git_output(&repo, &["rev-parse", "HEAD"], &repo)?;
        if !ok {
            return Err(WorkspaceError(format!("nao consegui obter HEAD: {stderr}")));
        }
        Ok(sha)
    }

    pub fn diff(&self, path: &str, base: &str, head: &str) -> Result<String, WorkspaceError> {
        let repo = PathBuf::from(path);
        let (ok, stdout, stderr) =
            git_output(&repo, &["diff", &format!("{base}...{head}")], &repo)?;
        if !ok {
            return Err(WorkspaceError(format!(
                "diff falhou: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        Ok(stdout)
    }

    pub fn head_sha(&self, path: &str) -> Result<String, WorkspaceError> {
        let repo = PathBuf::from(path);
        let (ok, stdout, stderr) = git_output(&repo, &["rev-parse", "HEAD"], &repo)?;
        if !ok {
            return Err(WorkspaceError(format!("HEAD indisponivel: {stderr}")));
        }
        Ok(stdout)
    }

    /// Sincroniza o cache git do projeto a partir do repo de origem
    /// (tipicamente o clone GitHub gerenciado pela infra). Cria o cache no
    /// primeiro pull.
    pub fn sync_repo_pull(
        &self,
        project_id: &str,
        source_repo: &str,
        base_branch: &str,
    ) -> Result<Value, WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("project_id invalido: {project_id}")));
        }
        if !safe_ref(base_branch) {
            return Err(WorkspaceError(format!(
                "base_branch invalida: {base_branch}"
            )));
        }
        let source = PathBuf::from(source_repo);
        if !source.is_dir() {
            return Err(WorkspaceError(format!(
                "repo de origem nao existe: {}",
                source.display()
            )));
        }
        if !(source.join(".git").exists() || source.join("HEAD").exists()) {
            return Err(WorkspaceError(format!(
                "repo de origem nao e git: {}",
                source.display()
            )));
        }
        let dest = self.repo_cache_path(project_id)?;
        let source_str = source.to_string_lossy().to_string();
        let mut cloned = false;
        if !dest.join(".git").is_dir() {
            if dest.exists() {
                fs::remove_dir_all(&dest).map_err(|e| {
                    WorkspaceError(format!("nao consegui limpar cache antigo: {e}"))
                })?;
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    WorkspaceError(format!("nao consegui criar diretorio do cache: {e}"))
                })?;
            }
            let mut cmd = base_git(&self.root);
            cmd.arg("clone")
                .arg("--no-hardlinks")
                .arg("--branch")
                .arg(base_branch)
                .arg(&source)
                .arg(&dest);
            let out = cmd
                .output()
                .map_err(|e| WorkspaceError(format!("falha ao clonar cache: {e}")))?;
            if !out.status.success() {
                let _ = fs::remove_dir_all(&dest);
                let err = String::from_utf8_lossy(&out.stderr);
                return Err(WorkspaceError(format!(
                    "falha ao importar cache {project_id}: {}",
                    err.trim().chars().take(1000).collect::<String>()
                )));
            }
            if !dest.join(".git").is_dir() {
                let _ = fs::remove_dir_all(&dest);
                return Err(WorkspaceError(
                    "cache nao ficou autocontido (gitdir externo detectado)".into(),
                ));
            }
            cloned = true;
        } else {
            let refspec = format!("+refs/heads/{base_branch}:refs/remotes/origin/{base_branch}");
            let (ok, _, stderr) =
                git_output(&dest, &["fetch", "--no-tags", &source_str, &refspec], &dest)?;
            if !ok {
                return Err(WorkspaceError(format!(
                    "falha ao atualizar cache {project_id}: {}",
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
                    "falha ao resetar {base_branch} do cache {project_id}: {}",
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
                "head do cache indisponivel: {}",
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

    /// Leva a branch base do cache de volta ao repo de origem
    /// (fast-forward apenas), para publicar o merge no repo canonico.
    pub fn sync_repo_push(
        &self,
        project_id: &str,
        origin_repo: &str,
        base_branch: &str,
    ) -> Result<Value, WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("project_id invalido: {project_id}")));
        }
        if !safe_ref(base_branch) {
            return Err(WorkspaceError(format!(
                "base_branch invalida: {base_branch}"
            )));
        }
        let dest = self.repo_cache_path(project_id)?;
        if !dest.join(".git").is_dir() {
            return Err(WorkspaceError(format!(
                "cache do projeto {project_id} nao existe"
            )));
        }
        let origin = PathBuf::from(origin_repo);
        if !origin.is_dir() {
            return Err(WorkspaceError(format!(
                "repo de origem nao existe: {}",
                origin.display()
            )));
        }
        let is_worktree = origin.join(".git").is_dir();
        if !is_worktree && !origin.join("HEAD").exists() {
            return Err(WorkspaceError(format!(
                "repo de origem nao e git: {}",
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
                "branch {base_branch} ausente no cache: {}",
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
                "falha ao buscar cache na origem: {}",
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
                        "origem {base_branch} nao e ancestral do merge (non-fast-forward): {}",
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
                    "falha ao avancar {base_branch} na origem: {}",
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
                    "falha ao atualizar {base_branch} na origem: {}",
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

    /// Atualiza a branch base (ex.: main) dentro de um checkout ja existente,
    /// para o worker conseguir rebasear/conflitar localmente sem acessar o
    /// repositorio canonico (/projects nao e montado no sandbox).
    pub fn sync_base_branch(
        &self,
        project_id: &str,
        agent_id: &str,
        repo_path: &str,
        base_branch: &str,
    ) -> Result<String, WorkspaceError> {
        if !safe_id(base_branch) {
            return Err(WorkspaceError(format!(
                "base_branch invalida: {base_branch}"
            )));
        }
        let dest = self.worktree_path(project_id, agent_id)?;
        if !dest.join(".git").is_dir() {
            return Err(WorkspaceError("checkout nao existe".into()));
        }
        if !Path::new(repo_path).is_dir() {
            return Err(WorkspaceError(format!("repo_path nao existe: {repo_path}")));
        }
        let refspec_local = format!("+refs/heads/{base_branch}:refs/heads/{base_branch}");
        let refspec_remote = format!("+refs/heads/{base_branch}:refs/remotes/origin/{base_branch}");
        let (ok, _stdout, stderr) = git_output(
            &dest,
            &[
                "fetch",
                "--no-tags",
                repo_path,
                &refspec_local,
                &refspec_remote,
            ],
            &dest,
        )?;
        if !ok {
            return Err(WorkspaceError(format!(
                "falha ao sincronizar {base_branch}: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        let (ok, sha, stderr) = git_output(
            &dest,
            &["rev-parse", &format!("refs/heads/{base_branch}")],
            &dest,
        )?;
        if !ok {
            return Err(WorkspaceError(format!(
                "base {base_branch} indisponivel apos sync: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        Ok(sha)
    }

    pub fn remove_checkout(&self, project_id: &str, agent_id: &str) -> Result<(), WorkspaceError> {
        let dest = self.worktree_path(project_id, agent_id)?;
        if dest.exists() {
            fs::remove_dir_all(&dest)
                .map_err(|e| WorkspaceError(format!("nao consegui remover checkout: {e}")))?;
        }
        Ok(())
    }
}
