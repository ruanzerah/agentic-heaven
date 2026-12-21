# Agentic Heaven

Plataforma local para organizar tickets, executar agentes de desenvolvimento,
validar alterações e revisar PRs. O orquestrador Rust mantém o estado em
SQLite e expõe ferramentas via MCP. O primeiro perfil é o Exodus; a
generalização e o suporte a múltiplos projetos estão planejados na
[fase U.4](docs/blueprint.md#fase-u4--generalização-e-múltiplos-projetos).

[Arquitetura](docs/arquitetura-desejada.md) · [Roteiro](docs/blueprint.md) ·
[CI](docs/ci.md) · [Segurança](SECURITY.md) · [Licença MIT](LICENSE)

O ponto de partida desta `main` é a fase R com correções de segurança.
As fases S (Pi-Bolt), T (recuperação) e U (paridade) têm branches próprias.
Os exemplos com `exodus` e o segundo worker descrevem o perfil legado.
A meta é um worker com fila, Pi-Bolt e Pi Durable, exclusivamente em Linux.

Para o Compose, copie `deploy/.env.example` para `deploy/.env` se ainda não
existir, aplique `chmod 600 deploy/.env` e defina `WORKER1_DB_PASSWORD`,
`WORKER2_DB_PASSWORD` e `OPENBOT_ACCESS_TOKEN` com valores distintos
(`openssl rand -hex 32` para cada um). Ambos os perfis são interpolados.
Em volumes existentes, atualize também a senha no MariaDB.

> Arquitetura hibrida (fases I a Q): control plane Rust + SQLite +
> MCP + schema de leases, aprovacoes, validacoes, artefatos e decisoes;
> adaptador GitHub App com clone/fetch/push via installation token, PR, checks,
> comentarios/reviews, sync e merge; model-proxy em container separado com
> aliases/fallback/rate-limit/budget/catalogo e rule engine deterministico de
> modelo/effort registrado em `decisions`; runner duravel do worker com Pi
> Durable, checkpoint/retomada apos crash sem repetir efeitos laterais e
> finalizacao idempotente de PR/lease; validator deterministico separado com
> fases build/Lua/server-side/visual/smoke, harness Xvfb+XFCE+scrot e
> artefatos ligados a ticket/PR/validacao; fila de revisao com reviewer
> independente, contexto limpo, decisao de modelo registrada, invalidacao por
> push e merge queue sequencial aplicando somente o `head_sha` aprovado.
> Aprovacao humana de PR e o padrao; `--no-human-approval-required` desliga so
> para dev/testes. PM, OpenBot e os dois workers estao descritos em
> [`docs/blueprint.md`](docs/blueprint.md).

## Estrutura

Use `docker compose -f deploy/docker-compose.yml build` na raiz do repo.
O build usa contextos adicionais para a UI do OpenBot e os supervisores.
Em producao apenas a imagem do worker precisa de Node. O JavaScript do
navegador continua em `openbot/public/`. Os testes de compatibilidade usam
Node 22 e mantem as implementacoes anteriores como referencia fora das
imagens. `npm test` sozinho exercita essa referencia. Para testar os binarios
Rust, use as variaveis `REVIEWER_BIN`, `PM_BIN`, `OPENBOT_BIN`, `WORKER_BIN`,
`VALIDATOR_BIN` e `PROXY_BIN` conforme o job `native` do CI.

O teste `bash e2e/run.sh` usa as imagens de producao e um provedor HTTP
simulado em container separado. `PHASE_Q_CHAT_OK` confirma a resposta do PM
via OpenBot. O teste para o OpenBot antes de seguir com CI, validacao,
revisao, aprovacao humana e merge local. Os testes de um e dois workers
continuam usando um repositorio sintetico.

Medicao local do proxy (`e2e/proxy-benchmark.mjs`): tres rodadas de 300
GETs sequenciais a `/admin/status` depois de 30 chamadas de aquecimento,
um provider e seis aliases, em container sem rede externa. Medianas:

| Processo | RSS final (KiB) | Tempo para 300 chamadas (ms) | CPU (ticks) |
|---|---:|---:|---:|
| Referencia Node 22 | 88.948 | 157 | 9 |
| Rust release | 5.844 | 104 | 1 |

O tempo inclui o cliente HTTP local. Os ticks de CPU tem baixa resolucao
neste teste curto. A medicao cobre apenas a consulta de status, sem inferencia,
streaming ou trabalho de agentes.

```text
orchestrator/        crate Rust (MCP HTTP/JSON-RPC + SQLite + CLI administrativo)
  src/               lib, servidor MCP, servico, schema SQL, workspace git, CI sanitizada
  tests/             testes de dominio, MCP, CLI, workspace/CI e Fases A/B/C
native/              binarios Rust: model-proxy, worker, validator, reviewer, pm e openbot
model-proxy/         configuracao inicial de providers/modelos e testes HTTP
worker/              filho Node (Pi Durable + Code Mode, ferramentas e checkout), imagem e testes
validator/           imagem, harness visual e testes de validacao
reviewer/            testes de compatibilidade do reviewer
pm/                  testes de compatibilidade do PM/Brainstormer
openbot/             cliente container/UI mobile do operador (chat, status, artefatos/prints, aprovacoes, ready manual)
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
- **Validacoes e artefatos**: `request_validation`, `claim_validation`,
  `record_validation`, `list_validations`, `register_artifact`, `list_artifacts`
  (prints, logs, relatorios ligados a ticket/PR/validacao). `validation_config`
  no projeto define fases ordenadas (`build|lua|server|visual|smoke`), `cwd`,
  timeout, env e screenshots; o claim devolve o cache confiavel
  (`checkout_source`/`checkout_source_relative`), nunca worktree de worker, e
  o merge gate bloqueia validacao pendente/running/falha ou obrigatoria
  ausente para o `head_sha` atual.
- **Decisoes de modelo**: `select_model` executa o rule engine deterministico
  (alias, effort, regra aplicada, politica de contexto, fallback e detalhes) e
  persiste em `decisions`; `record_decision`, `list_decisions` continuam
  disponiveis para decisoes manuais/auditoria. `claim_ticket` seleciona e
  registra automaticamente a decisao do worker na mesma transacao do claim.
  `model_policy` no projeto permite overrides persistentes por papel
  (`overrides.<role> = {alias, effort?, ignore_budget?}`).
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
- **`open_pr`**: o worker exporta a branch do checkout como git bundle atomico
  em `incoming/<project>/<branch>.bundle`; o control plane valida o arquivo
  (regular, sem symlink, limite de 512 MiB), importa para o cache root-owned e
  publica a branch no GitHub, abre/atualiza a PR (idempotente por branch) e cria
  o check run `orchestrator/ci` `in_progress`; a PR local guarda
  `github_pr_number`/`github_pr_url`.
- **`tick`**: ao observar novo `head_sha` de PR vinculada, importa o bundle do
  worker no cache, publica a branch no GitHub antes de aplicar `push_observed`
  (que invalida reviews/aprovacoes antigas e agenda CI do novo head). A CI roda
  numa copia root-owned exportada do cache para o `head_sha` observado, nunca
  no worktree do agente; `complete_ci` espelha o resultado no check run
  `orchestrator/ci` (best-effort, com auditoria em falha).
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

### Fase C: model-proxy e rule engine

**Model-proxy** (`native/src/bin/model-proxy.rs`, container Rust separado):

- Os agentes conhecem apenas `MODEL_PROXY_URL` (ex.: `http://model-proxy:4000/v1`);
  chaves de provider e token admin ficam somente no container do proxy.
- Rotas OpenAI-compatible `/v1/chat/completions` e `/v1/responses`, `/v1/models`
  e `/health`. Providers configurados por `wire` (`chat`, `responses`, `auto`)
  sao adaptados nos dois sentidos (incluindo streaming SSE e tools); providers
  `responses-only` recebem traducao automatica.
- Aliases (`planner`, `worker-fast`, `worker-standard`, `worker-deep`, `reviewer`,
  `reviewer-deep`, `validator`, `budget`, ou adicionados pelo operador) apontam
  para uma lista ordenada de targets com fallback, injetam `effort`
  (`reasoning_effort`/`reasoning.effort`) e suportam override de headers/UA.
- Rate limit por provider (RPM + concorrencia, fila FIFO limitada por
  quantidade (`MODEL_PROXY_MAX_QUEUE`, default 32) e bytes
  (`MODEL_PROXY_MAX_QUEUE_BYTES`, default 64 MiB): `max_concurrent` (inteiro
  >= 1) vale mesmo sem RPM e o slot fica retido ate o fim do consumo da
  resposta/streaming;
  excesso recebe HTTP 429 `queue_full` e requisicoes de clientes desconectados
  saem da fila; retry no mesmo target para 429/502/503/504 e fallback para o
  proximo target em erros elegiveis.
- API admin em `/admin/*` protegida por `MODEL_PROXY_ADMIN_TOKEN`
  (`/admin/status`, CRUD de providers/aliases, `/admin/sync-catalog`,
  `/admin/catalog`, `/admin/usage`); providers/aliases persistem no volume em
  JSON `0600`, chaves nunca aparecem no status.
- Catalogo sincronizado dos endpoints `/models` dos providers (startup, a cada
  `MODEL_PROXY_CATALOG_SYNC_SECS` e sob demanda), normalizando contexto,
  esforcos de reasoning e pricing; falha preserva o ultimo catalogo bom.
- Uso/custo por alias/provider; com `MODEL_PROXY_BUDGET_USD` ativo, cada
  chamada reserva o custo estimado antes de entrar na fila do rate limiter e
  revalida o budget ao sair da fila (estimativa usa `max_tokens`/
  `max_output_tokens` do request ou `MODEL_PROXY_BUDGET_DEFAULT_OUTPUT_TOKENS`,
  default 1024). Models sem preco sao bloqueados com HTTP 402
  `pricing_missing` e ficam indisponiveis no `/admin/status`; configure preco
  via `target.pricing` (por modelo no alias), `provider.pricing` (fallback) ou
  pricing do catalogo sincronizado (precos parciais sem entrada e saida sao
  rejeitados/ignorados). Falhas ambiguas de transporte apos o envio da
  requisicao sao cobradas pela estimativa reservada e encerram a requisicao
  sem retry nem fallback (evita duplicidade); falhas pre-conexao (ex.:
  `ECONNREFUSED`) nao sao cobradas e podem tentar o proximo target. Eventos
  SSE aceitam terminadores LF e CRLF. Com budget ativo, streaming de chat pede
  `stream_options.include_usage` ao provider; se o uso vier ausente, ou em
  desconexao/falha de stream antes ou depois dos headers do cliente, o proxy
  contabiliza o uso parcial disponivel ou a estimativa conservadora da reserva.
  Esgotado o budget, aliases caros recebem HTTP 402 `budget_exhausted` e apenas
  o alias `MODEL_PROXY_BUDGET_ALIAS` (default `budget`) continua liberado.
- Configuracao de seed em `model-proxy/config.example.json`; o compose sobe o
  servico `model-proxy` com volume proprio e injeta `MODEL_PROXY_ADMIN_URL`/
  `MODEL_PROXY_ADMIN_TOKEN` apenas no `orchestrator`.

**Rule engine deterministico** (`orchestrator/src/rule_engine.rs`):

- Precedencia: regras base por papel/fatos -> override manual (argumento admin
  `manual_override` `alias[:effort]` ou politica `model_policy.overrides.<role>`)
  -> budget esgotado no proxy (downgrade para o alias budget + effort `low`,
  salvo override com `ignore_budget`, que evita somente esse downgrade local;
  o proxy continua autoritativo e responde HTTP 402 `budget_exhausted` para
  qualquer alias diferente do alias budget enquanto o gasto estiver esgotado,
  ou seja `ignore_budget` nao contorna o bloqueio do proxy) -> disponibilidade
  no proxy (cadeia de fallback; falha fechado `model_unavailable` HTTP 503 se
  nenhum alias estiver disponivel).
- Worker pontua dificuldade (`easy=1`, `normal=2`, `hard=3`) + tentativas/falhas
  + tamanho do diff (linhas/arquivos) + areas de risco (`server`, `protocol`,
  `database`, `auth`, `client`, `ci`, ...) + validacao visual: `<=2` ->
  `worker-fast/low`, `3..4` -> `worker-standard/medium`, `>=5` ->
  `worker-deep/high`; `attempts>=3` ou `failures>=2` forca
  `worker-deep/high` (`worker_retry_escalation`).
- Reviewer parte de `reviewer/high`, sobe para `reviewer-deep/high` em diff
  complexo/visual/retry/area de risco; validator usa effort `low` (ou `medium`
  com validacao visual); PM usa `planner/high`; papel desconhecido cai em
  `worker-standard/medium`.
- O snapshot de disponibilidade/budget vem de `/admin/status` do proxy usando
  `MODEL_PROXY_ADMIN_URL`/`MODEL_PROXY_ADMIN_TOKEN` (ou derivado de
  `MODEL_PROXY_URL`); sem proxy configurado/alcançavel a checagem e registrada
  como nao verificada e as regras deterministicas seguem. Com proxy
  configurado, alias ausente/falso e indisponivel.
- Cada decisao e gravada em `decisions` com regra aplicada, contexto limpo,
  fallback e metadados do proxy; `select_model` so aceita papel igual ao token
  (ou admin) e `manual_override` exige token admin.

### Fase D: worker duravel (Pi Durable)

**Spike obrigatorio (concluido)**: Pi-Bolt foi avaliado em modo headless
(JSON/RPC/CLI) e o `pi-durable` foi exercitado com storage SQLite, provider
custom apontando para o model-proxy, `CodingTools`, tools proprias e retomada
apos `SIGKILL` no meio de um `bash` longo. O `harness.resume()` retomou a mesma
conversa/task e o tool interrompido nao foi reexecutado (contador de efeito
ficou em 1); o modelo recebeu o resultado `interrupted` e concluiu. **Decisao**:
o runner do worker usa Pi Durable diretamente (nao Pi-Bolt) porque a
retomada de sessao do Pi-Bolt nao garante ausencia de efeitos duplicados em
tool calls; a alternativa prevista no blueprint (`pi-agent-core`/`pi-durable`)
foi adotada.

A fase S adiciona um candidato opt-in do Pi-Bolt na primeira tentativa
(`WORKER_EXECUTOR=bolt`), mantendo Q como padrão e como fallback nas
tentativas seguintes. O Bolt ainda não usa retomada de sessão; o histórico
fica por tentativa e a entrega é mediada pelo supervisor Rust. Alvo aprovado
em 21/12/2026: um único worker com Pi-Bolt completo + Pi Durable e fila de
tickets; o fallback/Q permanece só até a fase T. Detalhes, paridade e limites
em [docs/bolt-worker.md](docs/bolt-worker.md) e
[docs/arquitetura-desejada.md](docs/arquitetura-desejada.md).

**Runner** (`native/src/bin/worker.rs`, filho Node >= 22.19 em `worker/`):

- O supervisor Rust guarda o token MCP e o estado do claim. Inicia o filho
  via `setpriv`, com ambiente fechado e IPC JSON por linha (4 MiB por mensagem
  recebida). O supervisor vincula os argumentos de `open_pr` ao ticket e branch
  do claim e fixa a identidade de `post_chat`.
- Code Mode combina ferramentas da conversa em QuickJS/WASM. O worker fixa
  `pi-durable` e `pi-codemode` em 1.10.0. Limite de 64 MiB na VM e prazo de
  60 s contado desde `startedAt`, inclusive em retomadas. `models` desativado.
  O diario ajuda na retomada; confira o estado externo apos interrupcoes.

- Ambiente: `PROJECT_ID`, `WORKER_ID`, `AGENT_ID`, `ORCHESTRATOR_TOKEN`
  (token de worker escopado ao projeto), `ORCHESTRATOR_MCP_URL` (default
  `http://orchestrator:8765/mcp`), `MODEL_PROXY_URL` (default
  `http://model-proxy:4000/v1`), `WORKER_WORKSPACE_ROOT` (default
  `/workspace`), `WORKER_SHARED_ROOT` (default `WORKER_WORKSPACE_ROOT`),
  `WORKER_DATA_DIR` (default `/data`), opcionais
  `WORKER_SOURCE_REPO`, `WORKER_ONCE=1`, `WORKER_TICKET_ID`,
  `WORKER_LEASE_SECONDS`, `WORKER_RENEW_INTERVAL_MS`, `WORKER_IDLE_POLL_MS`,
  `WORKER_MCP_TIMEOUT_MS`, `WORKER_MAX_TURNS`,
  `WORKER_MODEL_CONTEXT_WINDOW`, `WORKER_MODEL_MAX_TOKENS`,
  `WORKER_EXECUTOR` (`q` padrão ou `bolt` na primeira tentativa; ver
  [docs/bolt-worker.md](docs/bolt-worker.md)), `WORKER_LOG_LEVEL`.
- `claim_ticket` cria `state.json` atomico (`0600`: ticket, branch, attempt,
  `durable_task_id`, lease, run, `model_decision`, `request_id` deterministico
  `worker:<durable_task_id>:initial`). Cada ticket/tentativa usa uma conversa
  Pi Durable propria (`<data>/agent/durable.sqlite`); crash no meio da conversa
  reabre a mesma conversa e reenvia a submissao com o mesmo `requestId`
  (dedup), sem criar task nova. `changes_requested`/nova tentativa = nova
  conversa limpa.
- Modelo/effort vem do rule engine no claim: alias vira modelo custom do
  provider `model-proxy` (pi-ai `openai-completions`, `reasoning:true`) e
  `effort` (`low|medium|high`) vira `thinkingLevel`, enviando
  `reasoning_effort` ao proxy; o worker nunca recebe chaves de provider.
- Tools: `CodingTools` (read/write/edit/bash) + `open_pr` (commit `git add -A`
  + `commit --allow-empty` e `open_pr` idempotente por branch/PR aberta) e
  `post_chat` (sender = agente do worker). Ao finalizar `done`, o finalizer
  garante a PR aberta (se o modelo nao chamou `open_pr`), libera lease
  `completed` e limpa o estado; falha definitiva libera `failed` (ticket volta
  a `ready`) e limpa o estado.
- Lease: o supervisor renova periodicamente e aborta a conversa em perda de
  posse (`forbidden`/`lease_expired`/`not_found`/timeout local). Na retomada,
  lease ainda valido e renovado; lease expirado/ausente faz re-claim explicito
  com `ticket_id` + `durable_task_id` preservando branch/conversa quando o
  ticket esta `ready`/`in_progress`; se o ticket ja saiu para
  `in_review`/`done`/`changes_requested`/`blocked`, o estado local e encerrado
  de forma idempotente sem claim. `SIGTERM` aborta, preserva estado e sai 0.
- Checkout: `<workspace>/worktrees/<project>/agent-<agent_id>` clonado de
  repo visivel (`WORKER_SOURCE_REPO`, cache `<shared>/repos/<project>` ou
  `repo_path` registrado com remap `/data/workspace/` -> `<shared>/`);
  branch `feat/<slug>-attempt-<n>`. Worker grava com
  `core.sharedRepository=group` e umask `007` (gid `10001`) e, ao abrir a PR,
  exporta a branch como bundle atomico em
  `<shared>/incoming/<project>/<branch>.bundle` (mode `660`). O
  orchestrator importa esse arquivo inerte para o cache root-owned; ele nunca
  executa git no checkout gravavel pelo agente (sem `diff.external`, filters,
  `textconv` ou hooks do worktree).
- Testes (`worker/test/`): unitarios + e2e com MCP HTTP mock, modelo SSE mock
  e repo git temporario, incluindo `SIGKILL`/retomada sem duplicar `bash`,
  lease expirado/re-claim, lease perdido, estado obsoleto pos-release,
  `turn_limit`, `SIGTERM`, `open_pr` explicito/automatico, retry de claim com
  `claim_key` apos resposta perdida, ausencia de token/segredos no ambiente
  dos comandos do modelo e validacao de config.

### Fase E: validator deterministico

**Runner** (`native/src/bin/validator.rs`, harness em `validator/bin/`):

- Ambiente: `ORCHESTRATOR_MCP_URL`, `ORCHESTRATOR_TOKEN` (token papel
  `validator`), `VALIDATOR_PROJECT_ID`, `VALIDATOR_AGENT_ID`,
  `VALIDATOR_SOURCE_ROOT` (default `/workspace` no container/`/workspace-src`
  na imagem), `VALIDATOR_WORK_DIR` (`/work`), `VALIDATOR_ARTIFACTS_DIR`
  (`/artifacts`), `VALIDATOR_VISUAL_SCREEN` (default `1280x800x24`),
  `VALIDATOR_PHASE_PATH`, `VALIDATOR_CHILD_UID`/`VALIDATOR_CHILD_GID`
  (`10001`), `VALIDATOR_ONCE`, `VALIDATOR_POLL_MS`, timeouts, `VALIDATOR_LOG_LEVEL`.
- Supervisor/isolamento: o processo pai roda como root read-only no container
  (apenas `SETUID`/`SETGID`) e guarda o token MCP; clone git, fases, helpers
  de arquivo e harness visual rodam como uid/gid `10001` via
  `setpriv --reuid/--regid/--clear-groups`, com ambiente explicito sanitizado
  (nunca herda `ORCHESTRATOR_TOKEN`/credenciais). `bash -c`/argv das fases
  recebem apenas env declarado + paths de trabalho; timeouts e o fim de cada
  fase matam o grupo de processos inteiro (inclusive descendentes deixados em
  background). Configuracao invalida falha fechado sem executar nada.
- Claim/resume: `claim_validation` e atomico (`BEGIN IMMEDIATE`): retoma a
  propria validacao `running` antes de pegar outra pendente, senao pega a
  proxima `pending`; conflito/estado invalido e rejeitado. Ao finalizar, o
  validator so registra resultado/artefatos de validacao reivindicada por ele
  e nao reescreve resultado terminal.
- Checkout confiavel: clona o cache root-owned do control plane
  (`repos/<project>`, montado read-only em `/workspace-src`) para
  `/work/<project>/<validation_id>/checkout` com git isolado
  (`HOME`/config proprios, `safe.directory=*`, sem remote persistido), faz
  checkout detached exato do `head_sha` e confere `HEAD == head_sha`; remove o
  checkout ao final. Nunca executa git em worktree gravavel pelo worker.
- Fases: executadas na ordem de `validation_config.phases`; cada uma grava
  `phase.log` (stdout/stderr/exit/sinal/tempo/truncamento) registrado como
  artefato `log`; falha/timeout para a execucao e marca as seguintes `skip`;
  progresso e registrado via `record_validation` (`running` -> `pass|fail`).
  `cwd` relativo e validado contra traversal e symlink para fora do checkout.
- Visual: `kind=visual` roda o cenario do Exodus dentro do harness da infra
  (`validator/bin/visual-harness.sh`), que sobe Xvfb, WM XFCE leve (`xfwm4`),
  exporta `DISPLAY`, captura `00-initial`/`99-final` via scrot e oferece
  `$VALIDATOR_SCREENSHOT_HELPER <nome>` para Prints extras. Cada PNG regular e
  validado (assinatura/dimensoes/hash) e registrado como artefato `screenshot`
  (`mime=image/png`, metadata `phase/filename/width/height/bytes/sha256`).
  Cenario sem print valido falha a fase.
- Relatorio/artefatos: ao final grava `validation-report.json` na pasta da
  validacao em `validator-artifacts` e registra como artefato `report`; todos
  os artefatos ficam ligados a `project_id`, `ticket_id`, `pr_id` e
  `validation_id`.
- Testes (`validator/test/`): unitarios/e2e com MCP HTTP mock e repos git
  temporarios cobrindo checkout exato, ordem/falha/skip/timeout de fases,
  isolamento de env/token, config invalida/traversal, artefatos e harness
  visual (fake Xvfb/scrot + smoke real no container com Xvfb/xfwm4/scrot).
- Compose `validator`: imagem `exodus-infra/validator:local` (Rust +
  build-essential/cmake/lua5.1/git/util-linux + Xvfb/xfwm4/scrot/xdotool),
  rootfs read-only, `cap_drop: ALL` + `SETUID`/`SETGID`, sem chaves de
  provider/GitHub/admin, `orchestrator-workspace` em `/workspace-src:ro`,
  volumes `validator-work` (`/work`) e `validator-artifacts` (`/artifacts`)
  pertencentes ao uid/gid `10001`, `VALIDATOR_TOKEN` proprio.

### Fase F: reviewer independente, fila de revisao e merge queue

**Control plane** (`orchestrator/src/{schema.sql,db.rs,service.rs,schemas.rs,main.rs}`):

- Tabelas novas `review_tasks` e `merge_queue`; projeto ganha `auto_merge`
  (default `false`, migracao automatica em bancos existentes).
- `open_pr` (quando ja ha `head_sha` valido) e `push_observed` criam uma
  `review_task` pendente para o head atual; novo push marca tarefas
  pendentes/reivindicadas anteriores como `stale`, abandona o `agent_run` da
  tarefa e marca entradas ativas da merge queue daquele PR/head como `stale`.
- `claim_review` e atomico: expira leases vencidos devolvendo a `pending`,
  marca `stale` tarefas cujo PR fechou ou cujo head mudou, retoma primeiro a
  propria tarefa reivindicada (idempotente), nunca entrega PR do proprio autor
  e registra a decisao do rule engine (`reviewer`/`reviewer-deep`) em
  `decisions` + `review_tasks.model_decision_json`. O claim devolve contexto
  completo: tarefa, PR, ticket, `head_sha`, diff, ultima CI (logs truncados),
  validacoes, artefatos e `model_decision`.
- `review_pr` aceita `review_task_id`: exige posse da task, mesmo PR/head e
  task nao stale/concluida; completa a task com `completed_review_id`, encerra
  o `agent_run` como `completed`, invalida outras tarefas do mesmo PR/head e,
  em `request_changes`, cancela entradas da merge queue. `release_review`
  devolve a task reivindicada para `pending` ou encerra como `failed`.
- **Fila de aprovacao**: `request_approval`/`list_approvals`/`decide_approval`
  (em lote) continuam nao bloqueantes (outros tickets seguem em paralelo);
  aprovacoes sao vinculadas a `pr_id + head_sha` e viram `stale` em novo push.
- **Merge queue** (`enqueue_merge`, `list_merge_queue`, `process_merge_queue`):
  sequencial FIFO, revalida PR aberta/`head_sha`/gate antes de cada merge e
  chama o merge real (`merge_pr_git`), registrando `merged`, `stale` ou
  `blocked` (uma entrada bloqueada nao impede as seguintes). Entradas em
  `processing` com lease vencido (300s; ex.: crash no meio do merge) voltam
  para `queued` somente em `process_merge_queue`/`tick` sob o lock do projeto
  e sao revalidadas antes do merge; o lease e renovado em background enquanto o
  merge roda, um flock exclusivo por projeto cerca todo o processamento e as
  mutacoes que invalidam/enfileiram entradas (`push_observed`, `enqueue_merge`,
  `request_changes`) e o merge manual (`merge_pr`/`merge_pr_git`) tambem
  serializam nesse lock; a posse e reconferida antes do
  merge e a finalizacao exige o `claim_token` dono (sem sobrescrever execucao
  mais nova). Enquanto houver entrada valida em `processing`, as seguintes
  aguardam (fila estritamente sequencial). Conflito exige
  rebase e novo push/re-review. `enqueue_merge` manual (admin) exige merge gate
  valido e e idempotente para o mesmo `(pr_id, head_sha)`; com
  `auto_merge=true` o projeto enfileira automaticamente quando o gate passa
  (apos `review_pr` approve, `decide_approval` approve, `record_validation`
  pass ou CI pass) e `tick` processa a fila. Com `auto_merge=false` (default)
  a fila so roda por `enqueue_merge`/`process_merge_queue` explicitos.

**Runner** (`native/src/bin/reviewer.rs`):

- Ambiente: `ORCHESTRATOR_MCP_URL`, `REVIEWER_TOKEN` (obrigatorio, token papel
  `reviewer`; nao aceita fallback para `ORCHESTRATOR_TOKEN`),
  `REVIEWER_PROJECT_ID`, `REVIEWER_AGENT_ID`, `MODEL_PROXY_URL`,
  `REVIEWER_WORK_DIR` (`/work`), `REVIEWER_CHILD_UID`/`REVIEWER_CHILD_GID`
  (`10001`), `REVIEWER_ONCE`, `REVIEWER_POLL_MS`, timeouts,
  `REVIEWER_MAX_TOKENS`, `REVIEWER_MAX_DIFF_CHARS`, `REVIEWER_MAX_CONTEXT_CHARS`,
  `REVIEWER_MAX_COMMENTS`, `REVIEWER_MAX_COMMENT_ISSUE_CHARS`,
  `REVIEWER_MAX_ATTEMPTS`, `REVIEWER_LOG_LEVEL`.
- **Contexto limpo e isolamento**: o processo supervisor guarda o token MCP e
  fala apenas `claim_review`/`review_pr`/`release_review`; para cada tentativa
  cria um filho novo (sem historico) via `reviewer infer` rebaixado para
  uid/gid `10001` com `setpriv --clear-groups` e ambiente explicito fechado
  (`PATH`, `HOME`, `TMPDIR`, `LANG`, `LC_ALL`, `NODE_ENV`, `MODEL_PROXY_URL`),
  sem herdar token/credenciais. O filho recebe contexto/diff por stdin (com
  truncamento configuravel), monta o prompt de revisao e chama
  `/v1/chat/completions` no model-proxy com `model`/`reasoning_effort` vindos
  de `model_decision`; token/segredos nunca entram no ambiente, log ou payload
  do filho.
- **Saida estrita**: o supervisor faz parse de JSON unico do modelo (objeto
  com apenas `decision`, `summary`, `comments`; `approve|request_changes`;
  `request_changes` exige >=1 comment `{file,line,issue}` com limites e sem
  caracteres de controle; campos desconhecidos/linha invalida sao rejeitados),
  chama `review_pr` com `review_task_id`, e em falha de modelo/parse/execucao
  chama `release_review` `pending` (ou `failed` ao atingir
  `REVIEWER_MAX_ATTEMPTS`, o que escala a proxima tentativa para
  `reviewer-deep`). Resposta `stale`/`not_found`/`invalid_state` do
  `review_pr` e ignorada sem falhar; erro de autenticacao e fatal.
- **Testes** (`reviewer/test/`): unitarios + e2e com MCP HTTP mock e model-proxy
  mock cobrindo approve/request_changes, contexto completo (diff/ticket/CI/
  validacoes/artefatos), JSON invalido -> release pending, max attempts ->
  failed, erro HTTP do proxy, ambiente sanitizado do filho (lista fechada sem
  tokens/segredos), `review_pr` stale, sem tarefa pendente e token invalido.
- **Compose** `reviewer`: imagem `exodus-infra/reviewer:local` (Rust +
  util-linux), rootfs read-only, `cap_drop: ALL` + `SETUID`/`SETGID`,
  `init: true`, sem chaves de provider/GitHub/admin, volume `reviewer-work`
  (`/work`, uid/gid `10001`), `REVIEWER_TOKEN` proprio.

### Fase G: PM/Brainstormer e OpenBot

**Control plane** (`orchestrator/src/{schema.sql,db.rs,service.rs,schemas.rs,main.rs}`):

- Novo papel escopado `owner` (emitido com `issue-worker-token --role owner`) para
  o operador/OpenBot: decide aprovacoes (`decide_approval`), promove ticket
  `backlog -> ready` (`update_ticket_status`; no modo manual o `owner` e o
  operador que destrava o gate), conversa no chat como `sender=owner`
  (`post_chat` forca `owner`; outros papeis nao-admin nao podem forjar `owner`),
  le status/artefatos (`read_artifact`). A allowlist de tools e fechada no
  servidor por papel (`role_allows_tool`) e validada antes do schema; owner/PM
  nao criam/reivindicam tickets como worker, nao abrem PR, nao revisam, nao
  enfileiram merge e nao administram projeto.
- `update_ticket` (admin/PM): edita conteudo de tickets ainda nao iniciados
  (`backlog|ready|blocked`) com validacao de `depends_on` (existencia e sem
  auto-dependencia); mudancas de status continuam em `update_ticket_status`.
- `read_artifact` (admin/PM/owner): le artefato registrado dentro de
  `ORCHESTRATOR_ARTIFACTS_ROOT`, bloqueando path traversal/symlink/escape do
  root canonico, com limite de 8 MiB; texto UTF-8 <=2 MiB devolve `utf8`, caso
  contrario `base64` (prints PNG do validator).
- **Idempotencia de mutacoes**: `create_ticket`, `update_ticket`,
  `update_ticket_status` e `post_chat` aceitam `request_id` deterministico
  opcional (tabela `mutation_requests`, PK `project_id + request_id`, resposta
  original gravada na mesma transacao). Reenvio identico (mesma tool e mesmos
  argumentos, via hash) apos crash/restart devolve a mesma resposta sem
  duplicar ticket/mensagem; reusar o mesmo `request_id` com outra tool ou
  argumentos diferentes devolve `conflict` (409).
- `post_chat` do PM publica como `sender=pm`; inscritos leem via `read_chat`
  com `since_id`.
- `orchestrator/tests/phase_g.rs`: superficie fechada de PM/owner, edicao de
  ticket, aprovacoes/gate manual, leitura de artefato texto/binario e bloqueio
  de escapes, idempotencia por `request_id`.

**Runner PM** (`native/src/bin/pm.rs`):

- Ambiente: `ORCHESTRATOR_MCP_URL`, `PM_TOKEN` (obrigatorio, papel `pm`; sem
  fallback para `ORCHESTRATOR_TOKEN`), `PM_PROJECT_ID`, `PM_AGENT_ID`,
  `MODEL_PROXY_URL`, `PM_WORK_DIR` (`/work`), `PM_STATE_DIR` (`/state`),
  `PM_CHILD_UID`/`PM_CHILD_GID` (`10001`), `PM_ONCE`, `PM_POLL_MS`, timeouts,
  `PM_MAX_TOKENS`, `PM_MAX_CONTEXT_CHARS`, `PM_MAX_TOOL_RESULT_CHARS`,
  `PM_MAX_TOOL_ROUNDS`, `PM_MAX_ACTIONS_PER_ROUND`, `PM_MAX_REPLY_CHARS`,
  `PM_MAX_ATTEMPTS`, `PM_CHAT_HISTORY_LIMIT`, `PM_LOG_LEVEL`.
- **Superficie fechada**: supervisor root guarda o token MCP e so chama tools do
  papel `pm` (tickets, repo read-only `list_files`/`read_file`/`search_code`,
  chat, status, artefatos, `select_model`). Cada rodada de modelo cria um filho
  novo via `setpriv --clear-groups` uid/gid `10001` com ambiente fechado
  (`PATH`, `HOME`, `TMPDIR`, `LANG`, `LC_ALL`, `NODE_ENV`, `MODEL_PROXY_URL`),
  sem token/credenciais; o filho so chama `/chat/completions` no model-proxy.
- **Turnos e contexto limpo**: `read_chat` desde o cursor persistido em
  `/state/pm-state.json` (root 0600, escrita atomica); mensagem do dono
  (`sender=owner`) inicia um turno novo com contexto (mensagem + historico
  limitado + snapshot de tickets/PRs/aprovacoes/validacoes/reviews/merge queue).
  Decisao de modelo via `select_model` (`role=pm`, `stage=plan`; baseline
  `planner_baseline` e retry `planner_retry` apos falhas); resposta do modelo e
  JSON estrito `{"reply":"...","actions":[{"tool":"...","arguments":{...}}]}`
  com allowlist de tools e injecao de `project_id`. Ate `PM_MAX_TOOL_ROUNDS`
  rodadas com resultados das actions devolvidos ao modelo; ao final publica
  `reply` como `pm`. Actions de mutacao usam `request_id` deterministico
  (`pm:<message_id>:act-<seq>`), replies/falhas usam `pm:<message_id>:reply`/
  `:failure`. A decisao de modelo e as actions/reply retornadas sao persistidas
  em `/state/pm-state.json` antes de executar qualquer efeito; apos crash a
  retomada reexecuta as mesmas actions (argumentos e `request_id` originais)
  ou publica a mesma reply sem rechamar o modelo, e nao reprocessa a mensagem
  antiga. Falha de modelo/parse/execucao esgota `PM_MAX_ATTEMPTS` e publica
  aviso de falha; erro de autenticacao/autorizacao (HTTP 401, JSON-RPC
  `-32001`/`unauthorized` ou tool `forbidden`/`cross_project`) e fatal, mas
  rejeicoes de regra de negocio (`invalid_state`/`validation_error`) voltam ao
  modelo como resultado da action.
- **Testes** (`pm/test/`): config/token, ambiente fechado do filho, parse
  estrito, turno completo com `read_file` e reply, criacao de ticket com
  `request_id`, erro de tool devolvido ao modelo, esgotamento de tentativas com
  retry de modelo, retomada de turno pendente (inclusive actions/reply
  persistidas sem rechamar o modelo), avanco de cursor, vazamento de segredos
  e token invalido.

**OpenBot** (`native/src/bin/openbot.rs`, frontend em `openbot/public/`):

- Container proprio, apenas UI/adaptador mobile do operador; se cair,
  tickets/git/control plane continuam funcionando. Env: `ORCHESTRATOR_MCP_URL`,
  `OWNER_TOKEN` (obrigatorio, papel `owner`), `OPENBOT_PROJECT_ID`,
  `OPENBOT_ACCESS_TOKEN` obrigatório fora de loopback (por padrão `127.0.0.1`).
  A UI mantém o token em memória até recarregar a página ou sair (somente header `Authorization: Bearer` ou
  `x-openbot-token`; nunca em query string), `OPENBOT_BIND`, `OPENBOT_PORT` (default `8080`), `OPENBOT_LOG_LEVEL`.
- O backend Rust valida entradas, restringe as ferramentas do token owner
  e expoe UI mobile (`public/index.html`) e API:
  `GET /health`, `GET /api/status` (contadores + tickets/PRs),
  `GET/POST /api/chat` (como `owner`, com `request_id`), `GET /api/approvals`,
  `POST /api/approvals/decide` (lote approve/reject + nota),
  `POST /api/tickets/:id/ready`, `GET /api/tickets`, `GET /api/prs`,
  `GET /api/prs/:id/diff`, `GET /api/artifacts` e
  `GET /api/artifacts/:id[/content]` (prints PNG servidos com mime seguro,
  base64 decodificado, `X-Content-Type-Options: nosniff` e CSP sandbox; mimes
  fora de imagens seguras caem para texto/octeto). Erros do control plane viram
  401/403/404/409/400/502 (JSON-RPC `-32001` do orchestrator vira 401; tool
  `forbidden` vira 403) sem derrubar o OpenBot; control plane fora no boot nao
  impede `/health`/UI.
- **Testes** (`openbot/test/`): config/token, superficie MCP fechada,
  validacao de decide, auth HTTP, chat incremental como owner, aprovacoes em
  lote e estados invalidos, promocao manual de ticket, artefatos texto/PNG,
  control plane indisponivel (502) e token invalido (401 sem vazamento).

### Superficie MCP (39 tools + 3 read-only do PM)

Globais: `register_project`, `list_projects`, `update_project`, `create_ticket`,
`get_tickets`, `update_ticket`, `update_ticket_status`, `read_chat`,
`post_chat`, `open_pr`, `list_prs`, `get_pr_diff`, `wait_for_ci`, `review_pr`,
`log_private_note`, `claim_ticket`, `renew_lease`, `release_lease`,
`list_agent_runs`, `request_approval`, `list_approvals`, `decide_approval`,
`request_validation`, `claim_validation`, `record_validation`,
`list_validations`, `register_artifact`, `list_artifacts`, `read_artifact`,
`record_decision`, `list_decisions`, `select_model`, `request_review`,
`claim_review`, `release_review`, `list_review_tasks`, `enqueue_merge`,
`list_merge_queue`, `process_merge_queue`.

Somente papel `pm`: `list_files`, `read_file`, `search_code` (read-only, restritos
ao `repo_path` do projeto).

Papeis fechados no servidor: `pm` (tickets, repo read-only, chat, status,
artefatos, `select_model`), `owner` (OpenBot: aprovacoes, gate manual `ready`,
chat como `owner`, status/artefatos), `worker`, `reviewer`, `validator` e
`admin`. `update_ticket` e admin/PM; `read_artifact` e admin/PM/owner. Mutacoes
de PM/operador (`create_ticket`, `update_ticket`, `update_ticket_status`,
`post_chat`) aceitam `request_id` idempotente.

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
# Operador/OpenBot (Fase G)
$BIN --db "$DB" issue-worker-token --project-id exodus --worker-id owner --agent-id owner --role owner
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

### Fase H: validar e ativar o segundo worker

Em Linux com Docker Compose >= 2.24.4, namespaces de usuario e cgroup v2
delegado (secao 5), rode `bash e2e/run.sh` na raiz. O teste usa um projeto
Compose temporario sem portas publicadas, ignora `deploy/.env` e remove seus
volumes e sub-cgroup ao sair. As imagens fornecem Git, Node, compilador, Lua,
MariaDB, Xvfb, XFCE e scrot. O teste usa um repo Git sintetico e respostas
de modelo locais. Nao acessa GitHub nem compila o produto Exodus.

`PHASE_H_ONE_OK` confirma claim, commit, PR, CI com bubblewrap, cinco fases
do validator, leitura de PNG, reviewer, aprovacao pelo papel owner e merge
local. Depois `PHASE_H_TWO_OK` confirma dois autores com tickets, branches
e commits distintos. Os comandos do agente testam o banco e display e gravam
marcadores no mesmo caminho em cada volume privado.

Para exercitar o [candidato Bolt](docs/bolt-worker.md) depois das duas
rodadas Q, defina `BOLT_ARCHIVE` com o caminho do
`pi-bolt-linux-x64-jit.tar.xz` da [versao verificada](e2e/pi-lab/README.md)
e `BOLT_VARIANT=jit` (ou `default` com o `.tar.xz` padrão correspondente).
O teste confere o SHA-256 e monta o pacote somente para leitura nos workers
temporários; os dois workers Bolt precisam sobrepor as sessões. O chat e as
PRs locais são independentes por worker, e `PHASE_S_BOLT_OK` confirma a
entrega. A imagem de produção continua com Q.

Em runners Ubuntu com AppArmor, `docker-default` pode recusar a propagacao
de mounts do Bubblewrap. O job `phase-h` carrega um perfil exclusivo do
E2E no runner descartavel e verifica uma montagem antes da build completa.
O perfil nao e aplicado no deploy. Mantenha os testes de isolamento ativos;
se a montagem for recusada, a CI deve falhar.

No deploy, comece sem perfil. Para atualizar um ambiente anterior, finalize
os tickets ativos antes da troca de volumes: os checkouts e bundles antigos
permanecem no volume original. Preserve os IDs dos autores de PRs abertas.
Depois de validar o worker 1, emita outro token:

```bash
docker compose -f deploy/docker-compose.yml exec orchestrator \
  orchestrator issue-worker-token --project-id exodus \
  --worker-id worker-2 --agent-id worker-2 --role worker
# Salve o token em WORKER2_TOKEN no deploy/.env.
docker compose -f deploy/docker-compose.yml --profile second up -d
```

Cada worker tem `/workspace`, `/data`, Xvfb (`:91` ou `:92`, sem TCP)
e MariaDB em rede interna e volume exclusivos, sem porta publicada.
O agente recebe `DISPLAY` e `WORKER_DB_HOST`, `WORKER_DB_PORT`,
`WORKER_DB_NAME`, `WORKER_DB_USER`, `WORKER_DB_PASSWORD`. As senhas de
desenvolvimento `WORKER1_DB_PASSWORD` e `WORKER2_DB_PASSWORD` sao aplicadas
ao inicializar volumes novos. O banco `exodus` inicia vazio; importe o schema
do produto no checkout antes de rodar o servidor de desenvolvimento.
O volume `/workspace-shared` de cada autor e montado no orchestrator em
`/inboxes/<agent_id>`; o claim usa o agente autenticado e a PR guarda o
autor para as importacoes seguintes. Fora do Compose, sem
`ORCHESTRATOR_INBOXES`, vale o layout anterior.

### 5. Docker Compose (baseline local)

O sandbox de CI exige um cgroup v2 delegado no host. Crie-o uma vez (e de novo
apos reboot, ou via systemd unit) antes de subir o compose:

```bash
sudo env CI_CGROUP_OWNER=0:0 bash deploy/setup-ci-cgroup.sh /sys/fs/cgroup/exodus-infra-ci
docker compose -f deploy/docker-compose.yml up --build -d
docker compose -f deploy/docker-compose.yml logs -f orchestrator
```

O script habilita `cpu`, `memory` e `pids` em `cgroup.subtree_control` e entrega
o diretorio ao root do container; o compose o monta em `/ci-cgroup` (ajuste
`CI_CGROUP_ROOT` se usar outro caminho) e o orchestrator cria um sub-cgroup por
execucao de CI. Sem cgroup delegado, a CI falha fechada (o servidor MCP sobe,
mas `run-ci`/`wait_for_ci` retornam erro explicando como configurar).

O compose guarda o SQLite em `orchestrator-data`, o cache Git em `orchestrator-workspace`
(montado em `/data/workspace` no orchestrator e `/workspace-src:ro` nos workers), o estado do
model-proxy em `model-proxy-data` e o estado duravel do worker-1 em
`worker-1-data`. O `orchestrator` escuta apenas em `127.0.0.1:8765` e o
`model-proxy` em `127.0.0.1:4000` (rede interna do compose na porta 4000).
Copie `deploy/.env.example` para `deploy/.env` e defina
`MODEL_PROXY_ADMIN_TOKEN` (compartilhado entre os servicos), budget opcional,
as chaves dos providers e `WORKER1_TOKEN` (emitido com
`orchestrator issue-worker-token` para `--project-id exodus --worker-id
worker-1 --agent-id worker-1 --role worker`). O `worker-1` roda read-only,
`cap_drop: ALL` com apenas `SETUID`/`SETGID` para o supervisor root iniciar o
processo do agente como uid/gid `10001` (`infra`), sem portas e sem
credenciais de GitHub/provider no processo do agente; o `orchestrator` recebe
`group_add: ["10001"]` para ler/importar o bundle sem DAC_OVERRIDE. O repo cache do projeto
precisa existir em `/data/workspace/repos/<project>`
(use `sync-repo --direction pull` ou `github-sync-pr`/primeiro `open_pr`); para
projeto local-only, `WORKER_SOURCE_REPO` pode apontar um caminho visivel aos
dois containers. Depois de subir o compose, o worker aguarda tickets `ready`
em loop (use `WORKER_ONCE=1` para uma unica rodada).

Fase G adiciona `pm` e `openbot` ao compose: o `pm` usa `PM_TOKEN` (papel
`pm`), estado em `pm-state` (`/state`, root 0700) e volume `pm-work`; o
`openbot` usa `OWNER_TOKEN` (papel `owner`), escuta em `127.0.0.1:8089:8080`
(ajuste `OPENBOT_HOST_PORT`), exige `OPENBOT_ACCESS_TOKEN` no Compose e e
apenas UI/adaptador (nao guarda estado; pode parar sem afetar o control
plane). O compose monta `validator-artifacts` read-only em `/artifacts` no
`orchestrator` e define `ORCHESTRATOR_ARTIFACTS_ROOT=/artifacts` para
`read_artifact`/prints no OpenBot/PM; o PM le o repo exclusivamente via MCP (`list_files`/`read_file`/
`search_code`), sem montar o workspace.

### 6. Model-proxy (API admin e providers)

O seed padrao e `model-proxy/config.example.json` (providers de exemplo com
`api_key_env`); providers/aliases reais podem ser adicionados ou trocados via
API admin sem reiniciar (persistidos em `model-proxy-data`):

```bash
ADMIN_TOKEN=$MODEL_PROXY_ADMIN_TOKEN
curl -s -H "Authorization: Bearer $ADMIN_TOKEN" http://127.0.0.1:4000/admin/status
curl -s -X POST -H "Authorization: Bearer $ADMIN_TOKEN" -H 'content-type: application/json' \
  http://127.0.0.1:4000/admin/providers \
  -d '{"id":"meu-provider","base_url":"https://api.exemplo.com/v1","wire":"chat","api_key_env":"MEU_PROVIDER_API_KEY"}'
curl -s -X PUT -H "Authorization: Bearer $ADMIN_TOKEN" -H 'content-type: application/json' \
  http://127.0.0.1:4000/admin/aliases/worker-fast \
  -d '{"targets":[{"provider":"meu-provider","model":"modelo-barato","effort":"low"}]}'
curl -s -X POST -H "Authorization: Bearer $ADMIN_TOKEN" http://127.0.0.1:4000/admin/sync-catalog
```

Para consultar o modelo/effort escolhido antes de trabalhar, o agente chama
`select_model` via MCP (ou simplesmente `claim_ticket`, que ja retorna
`model_decision`); o operador pode sobrescrever por papel via `update_project`
(`model_policy`) ou `select_model` com token admin (`manual_override`).

## CLI administrativo

Comandos de bootstrap/operacao: `init`, `issue-admin-token`, `issue-worker-token`,
`register-project`, `serve`, `call-tool`, `tick`, `merge-pr`, `standup`,
`next-ready`, `sync-repo`, `run-ci`, `run-smoke`, `cleanup`,
`github-sync-pr`, `github-pr-status`,
`request-review`, `claim-review`, `release-review`, `list-review-tasks`,
`enqueue-merge`, `list-merge-queue`, `process-merge-queue`, `list-audit`,
`list-reviews`, entre outros (rode sem argumentos para ver a lista).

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
15 4 * * * cd /caminho/para/infra && ./orchestrator/target/release/orchestrator --db .runtime/orchestrator.db cleanup --apply --workspace-root .runtime --repo-root /caminho/para/exodus >> .runtime/cleanup.log 2>&1
```

## Fluxo operacional resumido

1. PM/Brainstormer cria tickets (backlog ou ja ready em modo auto).
2. Worker faz `claim_ticket`, recebe `lease` + `run` + `durable_task_id`, trabalha
   no checkout, renova lease e abre PR (`open_pr`).
3. Orquestrador observa novos commits, invalida reviews/aprovacoes antigas, roda
   CI e registra validacoes/artefatos.
4. Reviewer independente (`claim_review`) recebe contexto limpo, decide com
   modelo/effort registrado e chama `review_pr` (approve ou request_changes).
5. Gates tecnicos passam; pedido de aprovacao humana e enfileirado sem
   bloquear os workers nos proximos tickets.
6. Operador aprova/rejeita (inclusive em lote); merge queue aplica em sequencia
   somente para o `head_sha` aprovado (com `auto_merge=true` o enfileiramento e
   automatico quando o gate passa; default e manual).
7. Workers seguem nos proximos tickets enquanto aprovacoes aguardam.

## Proximas fases

- **G**: concluida — PM/Brainstormer e OpenBot como container integrados ao
  control plane via MCP.
- **H**: rollout de 1 -> 2 workers ponta a ponta.

Detalhes em [`docs/blueprint.md`](docs/blueprint.md).
