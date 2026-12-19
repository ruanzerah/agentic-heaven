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

/// Ajusta o grupo dos diretorios compartilhados para `infra` (10001) quando
/// o processo roda como root no container. Root sem CAP_CHOWN ainda pode
/// trocar o grupo para um gid suplementar (o compose adiciona 10001).
fn set_group_infra(path: &Path) -> Result<(), WorkspaceError> {
    if !is_root() {
        return Ok(());
    }
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let raw = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| WorkspaceError(format!("caminho invalido: {}", path.display())))?;
    let rc = unsafe { libc::chown(raw.as_ptr(), u32::MAX, INFRA_GID as libc::gid_t) };
    if rc != 0 {
        return Err(WorkspaceError(format!(
            "falha ao ajustar grupo de {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

// Somente o ultimo diretorio (projeto) aceita escrita do grupo. Os pais
// pertencem ao supervisor e impedem rename/unlink pelo uid do worker.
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
            "diretorio de entrega inseguro: {}",
            path.display()
        ))),
    }
}

fn ensure_secure_dir(path: &Path, mode: u32, group_infra: bool) -> Result<(), WorkspaceError> {
    fs::create_dir_all(path)
        .map_err(|e| WorkspaceError(format!("nao consegui criar {}: {e}", path.display())))?;
    if group_infra {
        set_group_infra(path)?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| {
        WorkspaceError(format!(
            "nao consegui ajustar permissoes de {}: {e}",
            path.display()
        ))
    })
}

/// Codifica a branch em um unico componente de nome de arquivo, sem `/` nem
/// `..` (o bundle do worker fica em `incoming/<project>/<branch>.bundle`).
/// `%` nao e permitido em branches validas, entao a codificacao e injetiva.
fn branch_file_component(branch: &str) -> Result<String, WorkspaceError> {
    if !valid_branch(branch) {
        return Err(WorkspaceError(format!("branch invalida: {branch}")));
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

/// Autorizacao temporaria de rede para um comando git (ex.: installation token
/// do GitHub App). O header entra apenas no ambiente do processo via
/// `http.<scope>.extraheader`; nunca vai para URL/remote/config persistido.
#[derive(Debug, Clone)]
pub struct RemoteAuth {
    pub scope: String,
    pub header: String,
}

impl RemoteAuth {
    pub fn for_url(url: &str, header: impl Into<String>) -> Option<Self> {
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))?;
        let host = rest.split('/').next()?;
        if host.is_empty() {
            return None;
        }
        let scheme = if url.starts_with("https://") {
            "https"
        } else {
            "http"
        };
        Some(Self {
            scope: format!("{scheme}://{host}/"),
            header: header.into(),
        })
    }
}

fn base_git_auth(_home: &Path, auth: Option<&RemoteAuth>) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear();
    cmd.env(
        "PATH",
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
    );
    // Nunca leia config global/system de um HOME que possa ser gravavel pelo
    // worker (ex.: /data/workspace). Toda config vem apenas do ambiente
    // controlado abaixo (safe.directory e, quando preciso, o header HTTP).
    cmd.env("HOME", "/nonexistent");
    cmd.env("XDG_CONFIG_HOME", "/nonexistent");
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd.env("GIT_CONFIG_SYSTEM", "/dev/null");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    // O container roda como root sobre o volume /data (uid 10001); aceitar o
    // repositorio gerenciado evita o erro de "dubious ownership" do git.
    cmd.env("GIT_CONFIG_COUNT", "1");
    cmd.env("GIT_CONFIG_KEY_0", "safe.directory");
    cmd.env("GIT_CONFIG_VALUE_0", "*");
    if let Some(auth) = auth {
        cmd.env("GIT_CONFIG_COUNT", "2");
        cmd.env(
            "GIT_CONFIG_KEY_1",
            format!("http.{}.extraheader", auth.scope),
        );
        cmd.env("GIT_CONFIG_VALUE_1", &auth.header);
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
        .map_err(|e| WorkspaceError(format!("falha ao executar git: {e}")))?;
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
            .map_err(|e| WorkspaceError(format!("nao consegui criar workspace: {e}")))?;
        // A raiz do workspace e somente leitura para o uid/gid do agente
        // (grupo infra 0750): o worker so escreve em worktrees/<project> e
        // incoming/<project>, preparados pelo orchestrator com 2770. Assim o
        // agente nao consegue trocar o cache repos/<project> nem criar links
        // nos diretorios controlados pelo control plane.
        set_group_infra(&base)?;
        fs::set_permissions(&base, fs::Permissions::from_mode(0o750)).map_err(|e| {
            WorkspaceError(format!(
                "nao consegui ajustar permissoes de {}: {e}",
                base.display()
            ))
        })?;
        for sub in ["repos", "ci-logs"] {
            ensure_secure_dir(&base.join(sub), 0o750, true)
                .map_err(|e| WorkspaceError(format!("nao consegui criar {sub}: {}", e.0)))?;
        }
        ensure_secure_dir(&workers_base.join("worktrees"), 0o750, true)
            .map_err(|e| WorkspaceError(format!("nao consegui criar worktrees: {}", e.0)))?;
        ensure_secure_dir(&base.join("incoming"), 0o750, true)
            .map_err(|e| WorkspaceError(format!("nao consegui criar incoming: {}", e.0)))?;
        let root = fs::canonicalize(&base)
            .map_err(|e| WorkspaceError(format!("nao consegui resolver {base:?}: {e}")))?;
        let workers_root = fs::canonicalize(&workers_base).map_err(|e| {
            WorkspaceError(format!(
                "nao consegui resolver workers root {}: {e}",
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
            return Err(WorkspaceError("agente ou raiz de entregas invalida".into()));
        }
        inbox_dir(&base.join(agent), false)
    }

    pub fn with_inbox(mut self, base: &Path, agent: &str) -> Result<Self, WorkspaceError> {
        if !Self::has_inbox(base, agent)? {
            return Err(WorkspaceError("volume de entrega ausente".into()));
        }
        self.incoming = base.join(agent).join("incoming");
        // Volume novo: Ok(false) indica ausencia. Erros (inclusive symlinks)
        // interrompem a preparacao antes de qualquer chmod/chown.
        if !inbox_dir(&self.incoming, false)? {
            fs::create_dir_all(&self.incoming)
                .map_err(|e| WorkspaceError(format!("falha ao inicializar incoming: {e}")))?;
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

    /// Prepara os unicos diretorios gravaveis pelo agente do worker para o
    /// projeto: `worktrees/<project>` (checkouts) e `incoming/<project>`
    /// (bundles exportados pelo worker). Ambos ficam root:infra 2770; o cache
    /// `repos/<project>` e a raiz continuam somente leitura para o grupo.
    pub fn ensure_worker_dirs(&self, project_id: &str) -> Result<(), WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("project_id invalido: {project_id}")));
        }
        let worktrees = self.workers_root.join("worktrees").join(project_id);
        ensure_secure_dir(&worktrees, 0o2770, true)?;
        let incoming = self.incoming.join(project_id);
        inbox_dir(&self.incoming, false)?;
        inbox_dir(&incoming, true)?;
        ensure_secure_dir(&incoming, 0o2770, true)?;
        Ok(())
    }

    /// Caminho do bundle exportado pelo worker (`incoming/<project>/<branch>.bundle`)
    /// em um unico componente de arquivo (sem subdiretorios controlados pelo agente).
    pub fn incoming_bundle_path(
        &self,
        project_id: &str,
        branch: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("project_id invalido: {project_id}")));
        }
        let component = branch_file_component(branch)?;
        Ok(self
            .incoming
            .join(project_id)
            .join(format!("{component}.bundle")))
    }

    /// Importa o bundle do worker para o cache confiavel do control plane.
    /// O bundle e apenas um arquivo regular de dados: validamos tipo/tamanho,
    /// lemos via O_NOFOLLOW/O_NONBLOCK e copiamos para um arquivo root-owned no
    /// cache antes de rodar `git fetch` com config isolada (sem credenciais)
    /// contra o cache, nunca contra o checkout gravavel do agente. Se o bundle
    /// nao existir retorna Ok(false).
    pub fn import_worker_bundle(
        &self,
        project_id: &str,
        branch: &str,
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
                    "nao consegui inspecionar bundle {}: {err}",
                    bundle.display()
                )))
            }
        };
        if meta.file_type().is_symlink() {
            return Err(WorkspaceError(format!(
                "bundle do worker recusado (symlink): {}",
                bundle.display()
            )));
        }
        if !meta.is_file() {
            return Err(WorkspaceError(format!(
                "bundle do worker nao e arquivo regular: {}",
                bundle.display()
            )));
        }
        if meta.len() > MAX_WORKER_BUNDLE_BYTES {
            return Err(WorkspaceError(format!(
                "bundle do worker excede o limite de {MAX_WORKER_BUNDLE_BYTES} bytes"
            )));
        }
        let cache = self.repo_cache_path(project_id)?;
        if !cache.join(".git").is_dir() {
            return Err(WorkspaceError(format!(
                "cache do projeto {project_id} nao existe para importar bundle"
            )));
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&bundle)
            .map_err(|e| {
                WorkspaceError(format!(
                    "falha ao abrir bundle {} com seguranca: {e}",
                    bundle.display()
                ))
            })?;
        let opened_meta = file
            .metadata()
            .map_err(|e| WorkspaceError(format!("falha ao ler metadados do bundle: {e}")))?;
        if !opened_meta.is_file() || opened_meta.len() > MAX_WORKER_BUNDLE_BYTES {
            return Err(WorkspaceError(
                "bundle do worker invalido apos open (tipo/tamanho)".into(),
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
            .map_err(|e| WorkspaceError(format!("falha ao criar bundle temporario: {e}")))?;
        let mut limited = file.take(MAX_WORKER_BUNDLE_BYTES + 1);
        let copied = std::io::copy(&mut limited, &mut out)
            .map_err(|e| WorkspaceError(format!("falha ao copiar bundle do worker: {e}")))?;
        drop(out);
        if copied == 0 || copied > MAX_WORKER_BUNDLE_BYTES {
            let _ = fs::remove_file(&tmp_path);
            return Err(WorkspaceError(
                "bundle do worker vazio ou acima do limite".into(),
            ));
        }
        let tmp_str = tmp_path.to_string_lossy().to_string();
        let refspec = format!("+refs/heads/{branch}:refs/heads/{branch}");
        let result = git_output(
            &cache,
            &["fetch", "--no-tags", &tmp_str, &refspec],
            &self.root,
        );
        let _ = fs::remove_file(&tmp_path);
        let (ok, _, stderr) = result?;
        if !ok {
            return Err(WorkspaceError(format!(
                "falha ao importar bundle do worker para {branch}: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        // O bundle em incoming/ nao e removido aqui para evitar corrida com
        // um re-export atomico do worker; ele e apenas dados inertes e a
        // importacao e idempotente (o worker reescreve o arquivo via rename).
        Ok(true)
    }

    /// Materializa um checkout root-owned da branch/head confiavel do cache
    /// para a CI. O clone e feito a partir do cache do control plane (nunca de
    /// um worktree gravavel pelo agente), com config/env isolados; o HEAD do
    /// clone precisa ser exatamente o `head_sha` observado. O chamador remove
    /// o diretorio ao final.
    pub fn export_branch_checkout(
        &self,
        project_id: &str,
        branch: &str,
        head_sha: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        if !safe_id(project_id) {
            return Err(WorkspaceError(format!("project_id invalido: {project_id}")));
        }
        if !valid_branch(branch) {
            return Err(WorkspaceError(format!("branch invalida: {branch}")));
        }
        if !(40..=64).contains(&head_sha.len()) || !head_sha.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err(WorkspaceError(format!("head_sha invalido: {head_sha}")));
        }
        let cache = self.repo_cache_path(project_id)?;
        if !cache.join(".git").is_dir() {
            return Err(WorkspaceError(format!(
                "cache do projeto {project_id} nao existe para checkout de CI"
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
                "checkout de CI ja existe: {}",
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
            .map_err(|e| WorkspaceError(format!("falha ao executar git clone da CI: {e}")))?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&dest);
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(WorkspaceError(format!(
                "falha ao exportar checkout de CI de {branch}: {}",
                err.trim().chars().take(1000).collect::<String>()
            )));
        }
        set_group_infra(&dest)?;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o750)).map_err(|e| {
            WorkspaceError(format!(
                "nao consegui ajustar permissoes do checkout de CI {}: {e}",
                dest.display()
            ))
        })?;
        let (ok, sha, stderr) = git_output(&dest, &["rev-parse", "HEAD"], &self.root)?;
        if !ok || sha != head_sha {
            let _ = fs::remove_dir_all(&dest);
            return Err(WorkspaceError(format!(
                "checkout de CI de {branch} nao corresponde ao head observado ({head_sha}): {}",
                if ok { sha } else { stderr }
            )));
        }
        Ok(dest)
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

    /// Recusa fontes/origens de git que estejam dentro de worktrees gravaveis
    /// pelo agente: o control plane nunca deve executar git ali.
    fn reject_worker_writable_source(
        &self,
        path: &Path,
        label: &str,
    ) -> Result<(), WorkspaceError> {
        let worktrees = self.workers_root.join("worktrees");
        if let (Ok(candidate), Ok(wt)) = (fs::canonicalize(path), fs::canonicalize(&worktrees)) {
            if candidate.starts_with(&wt) {
                return Err(WorkspaceError(format!(
                    "{label} dentro de worktree gravavel pelo worker recusado: {}",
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
                "repo_path nao existe: {}",
                source.display()
            )));
        }
        self.reject_worker_writable_source(&source, "repo de origem")?;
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

    /// Sincroniza o cache git do projeto a partir do repo de origem
    /// (tipicamente o clone GitHub gerenciado pela infra). Cria o cache no
    /// primeiro pull.
    pub fn sync_repo_pull(
        &self,
        project_id: &str,
        source_repo: &str,
        base_branch: &str,
    ) -> Result<Value, WorkspaceError> {
        self.sync_pull_source(project_id, source_repo, base_branch, None, false)
    }

    /// Sincroniza o cache git diretamente de um remote HTTPS (GitHub App),
    /// autenticando com header temporario via `RemoteAuth`.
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
            return Err(WorkspaceError(format!("project_id invalido: {project_id}")));
        }
        if !safe_ref(base_branch) {
            return Err(WorkspaceError(format!(
                "base_branch invalida: {base_branch}"
            )));
        }
        if remote {
            if !(source_repo.starts_with("https://") || source_repo.starts_with("http://")) {
                return Err(WorkspaceError(format!(
                    "remote invalido (use https://): {source_repo}"
                )));
            }
        } else {
            let source = PathBuf::from(source_repo);
            if !source.is_dir() {
                return Err(WorkspaceError(format!(
                    "repo de origem nao existe: {}",
                    source.display()
                )));
            }
            self.reject_worker_writable_source(&source, "repo de origem")?;
            if !(source.join(".git").exists() || source.join("HEAD").exists()) {
                return Err(WorkspaceError(format!(
                    "repo de origem nao e git: {}",
                    source.display()
                )));
            }
        }
        let dest = self.repo_cache_path(project_id)?;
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
            let mut cmd = base_git_auth(&self.root, auth);
            cmd.arg("clone")
                .arg("--no-hardlinks")
                .arg("--branch")
                .arg(base_branch)
                .arg(source_repo)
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
            if remote {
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

    /// Publica uma branch de feature do cache no remote HTTPS (GitHub App)
    /// usando header temporario de autorizacao.
    pub fn push_branch_to_remote(
        &self,
        project_id: &str,
        branch: &str,
        remote_url: &str,
        auth: Option<&RemoteAuth>,
    ) -> Result<Value, WorkspaceError> {
        if !valid_branch(branch) {
            return Err(WorkspaceError(format!("branch invalida: {branch}")));
        }
        self.push_ref_to_remote(project_id, branch, remote_url, auth)
    }

    /// Publica a branch base (ex.: main) do cache no remote HTTPS; usada
    /// quando o merge acontece no repo canonico local e precisa refletir no
    /// GitHub, ou em sincronizacao administrativa.
    pub fn push_base_branch_to_remote(
        &self,
        project_id: &str,
        branch: &str,
        remote_url: &str,
        auth: Option<&RemoteAuth>,
    ) -> Result<Value, WorkspaceError> {
        if !safe_ref(branch) {
            return Err(WorkspaceError(format!("branch base invalida: {branch}")));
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
        if !(remote_url.starts_with("https://") || remote_url.starts_with("http://")) {
            return Err(WorkspaceError(format!(
                "remote invalido (use https://): {remote_url}"
            )));
        }
        let dest = self.repo_cache_path(project_id)?;
        if !dest.join(".git").is_dir() {
            return Err(WorkspaceError(format!(
                "cache do projeto {project_id} nao existe"
            )));
        }
        let (ok, sha, stderr) = git_output(
            &dest,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
            &dest,
        )?;
        if !ok {
            return Err(WorkspaceError(format!(
                "branch {branch} ausente no cache: {}",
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
                "git push de {branch} falhou (rebase/atualize a branch): {}",
                stderr.chars().take(1200).collect::<String>()
            )));
        }
        Ok(json!({
            "project_id": project_id,
            "branch": branch,
            "head_sha": sha,
            "remote": remote_url,
            "detail": out.chars().take(2000).collect::<String>(),
        }))
    }

    /// Atualiza o cache com a branch remota de uma PR (GitHub) e devolve o SHA.
    pub fn fetch_remote_branch(
        &self,
        project_id: &str,
        branch: &str,
        remote_url: &str,
        auth: Option<&RemoteAuth>,
    ) -> Result<String, WorkspaceError> {
        if !valid_branch(branch) {
            return Err(WorkspaceError(format!("branch invalida: {branch}")));
        }
        if !(remote_url.starts_with("https://") || remote_url.starts_with("http://")) {
            return Err(WorkspaceError(format!(
                "remote invalido (use https://): {remote_url}"
            )));
        }
        let dest = self.repo_cache_path(project_id)?;
        if !dest.join(".git").is_dir() {
            return Err(WorkspaceError(format!(
                "cache do projeto {project_id} nao existe"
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
                "falha ao buscar branch remota {branch}: {}",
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
                "branch remota {branch} sem SHA: {}",
                stderr.chars().take(1000).collect::<String>()
            )));
        }
        Ok(sha)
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
        self.reject_worker_writable_source(&origin, "repo de origem")?;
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
        assert_eq!(auth.scope, "https://github.com/");
        let cmd = base_git_auth(Path::new("/tmp"), Some(&auth));
        let env = env_map(&cmd);
        assert_eq!(env.get("GIT_CONFIG_COUNT").unwrap(), "2");
        assert_eq!(
            env.get("GIT_CONFIG_KEY_1").unwrap(),
            "http.https://github.com/.extraheader"
        );
        assert_eq!(
            env.get("GIT_CONFIG_VALUE_1").unwrap(),
            "Authorization: Basic c2VjcmV0"
        );
        // O token/chave nao aparece nos argumentos do processo.
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert!(args.is_empty());
        // Sem auth, apenas safe.directory e configurado; config global/system
        // e HOME nao apontam para diretorios que o worker possa gravar.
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
        assert!(err.0.contains("branch invalida"), "{err}");
        let err = wm
            .push_base_branch_to_remote("proj", "main;rm -rf", "https://github.com/o/r.git", None)
            .unwrap_err();
        assert!(err.0.contains("branch base invalida"), "{err}");
        let err = wm
            .push_base_branch_to_remote("proj", "main", "https://github.com/o/r.git", None)
            .unwrap_err();
        assert!(err.0.contains("cache do projeto proj nao existe"), "{err}");
        let _ = fs::remove_dir_all(&tmp);
    }
}
