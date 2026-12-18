# infra-exodus

Infraestrutura local-first de agentes para o projeto **Exodus** (MMORPG 2D, protocolo 772).
Este repositorio e separado do repo do produto (`ruanzerah/exodus`): aqui vivem
orquestrador, runners, validacao, prompts, model-proxy, deploy e testes da infra.
O repo do Exodus continua limpo, com codigo, `AGENTS.md`, tickets e testes do produto.

> Status: **Fases A e B concluidas** (control plane Rust + SQLite + MCP + schema de
> leases, aprovacoes, validacoes, artefatos e decisoes; adaptador GitHub App com
> clone/fetch/push via installation token, PR, checks, comentarios/reviews, sync e
> merge). Aprovacao humana de PR e o padrao; `--no-human-approval-required` desliga
> so para dev/testes. As proximas fases estao em [`docs/blueprint.md`](docs/blueprint.md).

## Estrutura

```text
orchestrator/        crate Rust (MCP HTTP/JSON-RPC + SQLite + CLI administrativo)
  src/               lib, servidor MCP, servico, schema SQL, workspace git, CI sanitizada
  tests/             testes de dominio, MCP, CLI, workspace/CI e Fase A
docs/                blueprint e decisoes de arquitetura
deploy/              compose local, seccomp do sandbox e configuracao de containers
.github/workflows/   CI do proprio repo de infra
.runtime/            (gitignored) banco, logs, checkouts e artefatos locais
```

## Principios

- **MCP e o plano de controle.** Agentes (PM, workers, reviewer, validator) e o
  OpenBot falam com o orquestrador via MCP HTTP. Shell/CLI serve so para bootstrap
  e operacao administrativa.
- **SQLite e a fonte da verdade operacional**: tickets, leases, runs duraveis,
  PRs, reviews, CI, aprovacoes, validacoes, artefatos, decisoes e auditoria.
- **Git e a fonte da verdade do codigo.** Branches/PRs e merge continuam no repo
  do Exodus; o orquestrador coordena e registra.
- **Contexto limpo por papel/tentativa.** Worker/reviewer/PM recebem tokens proprios
  e escopados ao projeto; o reviewer nunca revisa o proprio PR.
- **Sem credenciais nos agentes.** Workers nao recebem chaves de provider nem token
  do GitHub App. O model-proxy (Fase C) e o adaptador GitHub (Fase B) ficam fora
  do alcance deles.
- **Aprovacao humana nao bloqueia execucao.** A fila de PRs aguardando o operador
  nao impede os workers de seguir nos proximos tickets; merge e sequencial.

## Fase A: o que ja existe

### Schema e servico

- Projetos com `ticket_ready_mode` (`manual` | `auto`), `human_approval_required`
  (padrao `true`; use `false` explicitamente em dev/testes), `github_repo`, CI e
  smoke config.
- Tickets com `difficulty`, `priority`, `attempts`, dependencias e transicoes
  validadas. Em modo `auto`, o PM pode criar/promover tickets para `ready`; em
  modo `manual`, `backlog -> ready` exige o operador/admin.
- **Leases e runs duraveis**: `claim_ticket` atomico, `renew_lease`,
  `release_lease`, `list_agent_runs`. Lease expirado e recuperado no proximo claim
  (run antigo vira `abandoned`, `attempts` incrementa, `durable_task_id` e
  preservado/atualizado).
- **Fila de aprovacao**: `request_approval`, `list_approvals`, `decide_approval`
  (em lote). Aprovacoes sao vinculadas ao `head_sha` da PR; novo push marca
  pendentes/aprovadas como `stale`. Com `human_approval_required=true` (padrao), o merge
  exige aprovacao valida para o head atual.
- **Validacoes e artefatos**: `request_validation`, `record_validation`,
  `list_validations`, `register_artifact`, `list_artifacts` (prints, logs,
  relatorios ligados a ticket/PR/validacao).
- **Decisoes de modelo**: `record_decision`, `list_decisions` (alias, effort,
  regra aplicada, politica de contexto, fallback e detalhes).
- **Review/CI/merge**: revisao independente, invalidacao por push, conflito via
  `git merge-tree`, CI em copia descartavel com ambiente sanitizado e sandbox
  bubblewrap (sem rede, rootfs read-only, sem `/proc`, `/data`, `/home`, `/root`,
  `/run` nem `/sys`; falha fechado se o sandbox nao estiver disponivel e o proprio
  teste de isolamento falha se `bwrap` nao conseguir criar namespaces), smoke com
  hotfix automatico e auditoria. Limites rigidos por execucao via `ci_config`
  (defaults: `memory_mb=2048`, `cpu_secs=300`, `max_processes=256`,
  `max_file_mb=256`, `max_files=1024`, `max_disk_mb=1024`,
  `max_disk_files=32768`): cada CI bubblewrap roda num **cgroup v2 dedicado**
  com `memory.max`, `memory.swap.max=0`, `memory.oom.group=1`, `pids.max`,
  `cpu.max` (1 CPU agregada) e orcamento de CPU conferido por `cpu.stat`;
  `RLIMIT_AS`/`CPU`/`NPROC`/`FSIZE`/`NOFILE`/`CORE` por processo; e tmpfs com
  quota de bytes e inodes para `/`, `/dev`, `/workspace`, `/ci-home` e `/tmp`
  (o checkout e copiado do `/ci-src` read-only para o tmpfs, nada e gravado no
  host). O timeout mata o cgroup e o grupo de processos inteiro; sem cgroup v2
  delegado a CI falha fechada. O compose usa `deploy/seccomp-bubblewrap.json`
  (perfil default do Docker + somente os syscalls de namespace/mount que o
  bubblewrap precisa), `no-new-privileges`, `cap_drop: ALL` +
  `SETUID/SETGID` (o processo da CI e rebaixado para uid 10001), rootfs
  read-only e `cgroup: host`; o runtime precisa permitir user namespaces nao
  privilegiados. `merge_pr_git` so marca PR/ticket como merged/done depois do
  `git merge` real, revertendo o merge se a finalizacao falhar.

### Fase B: GitHub App

O adaptador (`orchestrator/src/github.rs` + integracao em `service.rs`/`workspace.rs`)
usa o App `app-exodus-bot` para falar com o GitHub em nome da instalacao:

- **Credenciais somente no control plane**: `GITHUB_APP_ID`,
  `GITHUB_APP_INSTALLATION_ID` (opcional; resolve por repo se ausente) e
  `GITHUB_APP_PRIVATE_KEY_B64` (recomendado) ou `GITHUB_APP_PRIVATE_KEY`.
  O orquestrador assina um JWT RS256 curto e troca por **installation token**
  de curta duracao (cache em memoria, escopado ao repo quando possivel). Workers
  nunca recebem chave nem token.
- **Git autenticado sem segredo persistido**: clone/fetch/push usam HTTPS com
  `http.<https://host/>.extraheader` passado apenas no ambiente do processo git
  filho (`RemoteAuth`); o token nunca entra em URL, `remote`, config persistido,
  logs ou argumentos de processo.
- **Projeto local-only vs GitHub**: projeto sem `github_repo` continua 100%
  local (o `open_pr` retorna `github_sync: local_only`). Projeto com
  `github_repo` usa o App e **falha fechado** (`github_not_configured`, HTTP
  503) se as credenciais estiverem ausentes/invalidas, sem gravar PR orfa.
- **`open_pr`**: importa a branch do checkout do worker para o cache do control
  plane, publica a branch no GitHub, abre/atualiza a PR (idempotente por branch)
  e cria o check run `orchestrator/ci` `in_progress`; a PR local guarda
  `github_pr_number`/`github_pr_url`.
- **`tick`**: ao observar novo `head_sha` de PR vinculada, publica a branch no
  GitHub antes de aplicar `push_observed` (que invalida reviews/aprovacoes
  antigas e agenda CI do novo head); `complete_ci` espelha o resultado no check
  run `orchestrator/ci` (best-effort, com auditoria em falha).
- **`review_pr`**: a revisao local e o gate; o resultado tambem e espelhado como
  comentario na PR do GitHub (best-effort, auditado se falhar).
- **`merge-pr`**: com `github_repo`, exige PR vinculada e `head_sha` remoto igual
  ao head revisado, faz o merge pela API com `sha` esperado e depois atualiza o
  cache da branch base a partir do remoto. `merge_pr_git` tambem recusa
  (`head_mismatch`) se a branch tiver avancado sem `push_observed`/re-review.
  Sem `github_repo`, mantem o merge git local com rollback em falha.
- **Comandos administrativos**:
  - `sync-repo --workspace-root DIR --project-id ID --github-repo owner/repo --direction pull|push`
    (ou `--source DIR` para remotes locais);
  - `github-sync-pr --token ADMIN --project-id ID --pr-id PR`: publica branch,
    abre/atualiza PR e aplica `push_observed` se o head mudou;
  - `github-sync-pr ... --from-remote`: le o head remoto, traz a branch para o
    cache e aplica `push_observed` (invalida reviews/aprovacoes/CI antigos);
  - `github-pr-status --token ADMIN --project-id ID --pr-id PR`: le PR, reviews
    e check-runs remotos.
- **Configuracao local**: copie `deploy/.env.example` para `deploy/.env`
  (ignorado pelo git), preencha os IDs e a chave em base64
  (`base64 -w0 app-exodus-bot.private-key.pem`), e suba o compose. O compose
  passa essas variaveis somente ao servico `orchestrator`. Migracoes adicionam
  as colunas novas (`prs.title/description/github_pr_number/github_pr_url`,
  `ci_runs.github_check_run_id`) automaticamente em bancos existentes.

### Superficie MCP (28 tools + 3 read-only do PM)

Globais: `register_project`, `list_projects`, `update_project`, `create_ticket`,
`get_tickets`, `update_ticket_status`, `read_chat`, `post_chat`, `open_pr`,
`list_prs`, `get_pr_diff`, `wait_for_ci`, `review_pr`, `log_private_note`,
`claim_ticket`, `renew_lease`, `release_lease`, `list_agent_runs`,
`request_approval`, `list_approvals`, `decide_approval`, `request_validation`,
`record_validation`, `list_validations`, `register_artifact`, `list_artifacts`,
`record_decision`, `list_decisions`.

Somente papel `pm`: `list_files`, `read_file`, `search_code` (read-only, restritos
ao `repo_path` do projeto).

Os schemas de entrada sao estritos (`additionalProperties: false`). Ferramentas
administrativas exigem token admin; cada papel so enxerga o proprio `project_id`.

## Como rodar localmente

### 1. Compilar e testar

```bash
cd orchestrator
cargo test
cargo build --release
```

### 2. Bootstrap do banco e tokens

```bash
DB=.runtime/orchestrator.db
mkdir -p .runtime
BIN=orchestrator/target/release/orchestrator

$BIN --db "$DB" init
ADMIN=$($BIN --db "$DB" issue-admin-token | jq -r .token)

# Tokens de papel (worker/reviewer/pm/validator)
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id pm-1 --agent-id pm-exodus --role pm
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id w-1 --agent-id worker-1 --role worker
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id r-1 --agent-id reviewer-1 --role reviewer
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id val-1 --agent-id validator-1 --role validator
```

### 3. Registrar o projeto Exodus

`--repo-path` aponta para o clone/cache git que o control plane usa (na Fase B
sera o clone gerenciado pelo adaptador GitHub; nos testes locais pode ser um repo
local).

```bash
$BIN --db "$DB" register-project \
  --token "$ADMIN" \
  --project-id exodus \
  --repo-path /caminho/para/exodus \
  --ci-cmd "true" \
  --smoke-test-cmd "true" \
  --ticket-ready-mode auto \
  --human-approval-required \
  --github-repo ruanzerah/exodus
```

### 4. Subir o MCP

```bash
$BIN --db "$DB" serve --host 127.0.0.1 --port 8765
curl -s http://127.0.0.1:8765/health
```

Clientes MCP usam `POST http://127.0.0.1:8765/mcp` com `Authorization: Bearer <token>`.

### 5. Docker Compose (baseline local)

O sandbox de CI exige um cgroup v2 delegado no host. Crie-o uma vez (e de novo
apos reboot, ou via systemd unit) antes de subir o compose:

```bash
sudo deploy/setup-ci-cgroup.sh /sys/fs/cgroup/exodus-infra-ci
docker compose -f deploy/docker-compose.yml up --build -d
docker compose -f deploy/docker-compose.yml logs -f orchestrator
```

O script habilita `cpu`, `memory` e `pids` em `cgroup.subtree_control` e entrega
o diretorio ao usuario do host; o compose o monta em `/ci-cgroup` (ajuste
`CI_CGROUP_ROOT` se usar outro caminho) e o orchestrator cria um sub-cgroup por
execucao de CI. Sem cgroup delegado, a CI falha fechada (o servidor MCP sobe,
mas `run-ci`/`wait_for_ci` retornam erro explicando como configurar).

O compose guarda o SQLite e o workspace em volume nomeado `orchestrator-data`.
O servico escuta apenas em `127.0.0.1:8765`.

## CLI administrativo

Comandos de bootstrap/operacao: `init`, `issue-admin-token`, `issue-worker-token`,
`register-project`, `serve`, `call-tool`, `tick`, `merge-pr`, `standup`,
`next-ready`, `sync-repo`, `prepare-checkout`/`remove-checkout`, `run-ci`,
`run-smoke`, `cleanup`, `sync-repo`, `github-sync-pr`, `github-pr-status`,
`list-audit`, `list-reviews`, entre outros (rode sem argumentos para ver a lista).

`call-tool` permite chamar qualquer tool MCP com um token:

```bash
$BIN --db "$DB" call-tool --token "$ADMIN" --name decide_approval \
  --args-json '{"project_id":"exodus","approval_ids":["AP-0001"],"decision":"approve"}'
```

### Rotina de limpeza (caches, temporarios e sobras)

O subcomando `cleanup` faz uma varredura **por allowlist**, sem tocar em
arquivos versionados no git, symlinks ou dados do usuario (`world/`, `content/`,
`incoming/`, `backups/`, banco, checkouts/worktrees ativos). Por padrao apenas
relata o que faria; `--apply` remove de verdade.

```bash
# relatorio (dry-run): nao apaga nada
$BIN --db "$DB" cleanup --workspace-root /data/workspace \
  --exodus-root /data/workspace/repos/exodus

# aplica a limpeza (temporarios com >1h, logs de CI com >7 dias)
$BIN --db "$DB" cleanup --apply --workspace-root /data/workspace \
  --exodus-root /data/workspace/repos/exodus

# remove tambem o target/ do cargo do orchestrator (opcional, mais agressivo)
$BIN --db "$DB" cleanup --apply --include-infra-target
```

O que entra na allowlist:

- `orchestrator-ci-*` antigos no temp dir do sistema e cgroups
  `orchestrator-ci-*` esquecidos no cgroup delegado; cgroups vazios sao
  removidos, mas cgroup com processos e sempre preservado (pode ser uma CI
  ativa) e reportado como `skipped`;
- logs antigos em `<workspace>/ci-logs` (`--log-max-age-secs`, default 7 dias);
- caches do `orchestrator/target` (`tmp/`, `debug/incremental`,
  `release/incremental`; `target/` inteiro so com `--include-infra-target`);
- nos repositorios registrados no banco (e nos caches `workspace/repos/<id>`),
  ou passados via `--repo-root`/`--exodus-root`: diretorios de cache na raiz
  (`build/`, `client-exodus/`, `client-local/`, `generated/`, `engine/`, `tmp/`,
  `logs/`, `.cache/`, `node_modules/`, `__pycache__/`), arquivos
  `compile_commands.json`/`CMakeCache.txt`, `__pycache__/` aninhados, `*.pyc`/
  `*.pyo` e builds CMake aninhados (`build/` com `CMakeCache.txt`/`CMakeFiles/`).
  Diretorios com qualquer arquivo versionado no git sao pulados.

Opcoes: `--temp-dir`, `--cgroup-root`, `--workspace-root`, `--infra-root`,
`--min-age-secs` (default 3600), `--log-max-age-secs` (default 604800),
`--repo-root` (repetivel), `--exodus-root`, `--dry-run` e `--apply`. O comando
nao cria o banco se ele nao existir e pode rodar por cron/timer no host ou no
container (montando o volume e o cgroup delegado). Exemplo de cron diario no
host:

```cron
15 4 * * * cd /home/ruanzerah/infra-exodus && ./orchestrator/target/release/orchestrator --db .runtime/orchestrator.db cleanup --apply --workspace-root .runtime --repo-root /caminho/para/exodus >> .runtime/cleanup.log 2>&1
```

## Fluxo operacional resumido

1. PM/Brainstormer cria tickets (backlog ou ja ready em modo auto).
2. Worker faz `claim_ticket`, recebe `lease` + `run` + `durable_task_id`, trabalha
   no checkout, renova lease e abre PR (`open_pr`).
3. Orquestrador observa novos commits, invalida reviews/aprovacoes antigas, roda
   CI e registra validacoes/artefatos.
4. Reviewer independente aprova ou pede mudancas.
5. Gates tecnicos passam; pedido de aprovacao humana e enfileirado.
6. Operador aprova/rejeita (inclusive em lote); merge queue aplica em sequencia
   somente para o `head_sha` aprovado.
7. Workers seguem nos proximos tickets enquanto aprovacoes aguardam.

## Proximas fases

- **C**: `model-proxy` (gateway + adaptadores) e rule engine local de
  modelo/effort com log de decisoes.
- **D**: spike Pi-Bolt + Pi Durable no worker (crash/retomada) e runner completo.
- **E**: validator deterministico (build, testes Lua, server-side, visual
  Xvfb/XFCE/scrot, smoke) com artefatos.
- **F/G/H**: reviewer, merge queue, OpenBot/PM e rollout de 1 -> 2 workers.

Detalhes em [`docs/blueprint.md`](docs/blueprint.md).
