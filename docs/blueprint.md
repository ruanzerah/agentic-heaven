# Agentic Heaven — roteiro de implementação

## Objetivo

Infra de agentes com 1 worker e fila de tickets, 1 reviewer e 1 PM/Brainstormer,
harness Pi-Bolt, orquestrador MCP e perfil inicial `exodus`,
validacao deterministica, model-proxy e continuidade duravel para tickets longos.
O cliente web proprio (nome interno `openbot`) evolui para Agentic Heaven Workspace,
sem dependencia do app Android de terceiros. As fases R–AO descrevem a evolucao
planejada; a fase Q documenta o runtime entregue.

## Decisao do dono — 2026-12-21 (simplificacao do worker)

- **Um unico worker** com **fila de tickets** no orquestrador (FIFO/prioridade),
  análoga às filas de validação, review e merge. Nao ha segundo worker.
- O worker e **um agente com o harness Pi-Bolt completo**: todas as ferramentas
  de codigo, Code Mode, `tool_search`, MCP, comandos, hooks, contexto, skills,
  sessoes, modelos e niveis de raciocinio.
- **Pi Durable** e a camada de continuidade desse mesmo agente (sessao,
  checkpoints, retomada da mesma tentativa sem repetir efeitos), nao outro
  executor.
- **Pacotes/extensoes do harness** (skills, plugins, ferramentas, perfis,
  templates e temas) entram pelo catalogo aprovado/marketplace: quarentena +
  ClamAV, origem/assinatura/hash, compatibilidade, versao fixada, permissao
  minima, ativacao por papel/projeto, auditoria, atualizacao testada e
  rollback; o agente solicita, o Rust autoriza/instala/ativa.
- **Somente Linux**: o alvo e exclusivamente Linux; sem suporte, testes ou
  requisitos de Windows/PowerShell.
- O supervisor Rust e minimo: token MCP escopado, lease, mediacao de acoes
  externas, coleta de bundle e finalizacao; nao limita as ferramentas do harness.
- O runner validado da fase Q permanece apenas como fallback temporario ate a
  retomada duravel do Bolt estar provada; depois deixa de ser caminho paralelo.
- Arquitetura alvo detalhada em [`arquitetura-desejada.md`](arquitetura-desejada.md).
- Referencias historicas a dois workers e a dois executores nas secoes das
  fases A–S registram o runtime validado ate aqui; o alvo atual e o descrito
  nesta secao.

## Repositorios

- `ruanzerah/exodus` — produto: codigo, `AGENTS.md`, `docs/tickets/`, testes do
  Exodus (incluindo cenarios/assercoes de validacao visual).
- `ruanzerah/agentic-heaven` (este projeto) — orquestrador, workers,
  reviewer, validator, model-proxy, prompts, compose/Dockerfiles, testes da infra
  e runner de validacao.

## Papeis

| Papel | Onde vive | Pode |
|---|---|---|
| PM / Brainstormer | OpenBot (chat) | criar/editar tickets, ler repo (read-only), acompanhar status; nao implementa nem revisa |
| Worker (unico) | container proprio | puxa o proximo ticket `ready` da fila; ve checkout do Exodus, banco e servidor de dev; implementa, commita, abre PR |
| Reviewer | contexto limpo proprio | revisar PR de outro agente; nunca o proprio trabalho |
| Validator | runner deterministico | build, testes Lua, server-side, visual (Xvfb+XFCE+scrot), smoke; gera artefatos |
| Operador | OpenBot/CLI | aprovar/rejeitar PRs; gate humano de ready quando modo manual |

Workers nao acessam segredos da infra, chave do GitHub App, chaves de provider
ou credenciais de outros containers.

## Control plane

- Rust (`orchestrator/`) + SQLite WAL + MCP HTTP/JSON-RPC.
- Sem socket Docker no orquestrador; containers conectam via MCP.
- Tabelas de dominio escopadas por `project_id`; apenas `exodus` registrado em
  producao, mas o desenho continua agnostico de projeto.
- **Leases + runs duraveis** no orquestrador: `claim_ticket`, `renew_lease`,
  `release_lease`, `agent_runs`, `attempts`, `durable_task_id`.
- **Fila de tickets**: tickets `ready` sao reivindicados em FIFO/prioridade
  pelo worker unico via `claim_ticket` atomico/idempotente; `release_lease`
  com falha devolve para `ready`, enquanto crash ou lease expirado abandona o
  run e remove o lease, mantendo o ticket `in_progress` reivindicavel por
  `claim_ticket`.
- **Aprovacoes**: vinculadas a `pr_id + head_sha`; novo push -> `stale`. Fila
  nao bloqueia despacho de outros tickets. `decide_approval` aceita lote.
  `human_approval_required` (padrao `true`; desligavel por projeto) faz o merge
  gate exigir aprovacao valida.
- **Ready modes**: `auto` (PM cria/promove ready) ou `manual` (operador promove).
- **Fila de revisao + merge queue** (Fase F): `review_tasks` com claim
  atomico/resume/lease, contexto limpo e decisao de modelo registrada; push
  invalida tarefas pendentes/reivindicadas; `merge_queue` sequencial que
  revalida PR/head/gate e aplica somente o `head_sha` aprovado, com
  rebase/re-review obrigatorios em conflito. `auto_merge` e opt-in por projeto
  (default `false`); aprovacao humana continua controlada pelo usuario.
- **Smoke falho** cria ticket de hotfix e mensagem `EMERGENCY MEETING` no chat.
- **CI sandbox** (`orchestrator/src/ci.rs` + `orchestrator/src/cgroup.rs`):
  copia descartavel em tmpfs de um checkout root-owned exportado do cache para
  o `head_sha` observado (o checkout entra read-only em `/ci-src` e e copiado
  para `/workspace`), ambiente sanitizado, bubblewrap sem rede/rootfs
  read-only/sem `/proc`, rlimits (`AS`/`CPU`/`NPROC`/`FSIZE`/`NOFILE`/`CORE`)
  + **cgroup v2 dedicado por execucao** (`memory.max`, `memory.swap.max=0`,
  `memory.oom.group=1`, `pids.max`, `cpu.max` 1 CPU + orcamento de CPU por
  `cpu.stat`) + tmpfs com quota de bytes/inodes (`max_disk_mb`,
  `max_disk_files`) para `/`, `/dev`, `/workspace`, `/ci-home` e `/tmp` +
  timeout que mata o cgroup e o grupo inteiro; falha fechado se `bwrap` ou o
  cgroup delegado nao funcionar. `deploy/setup-ci-cgroup.sh` prepara o cgroup
  no host/CI; `deploy/seccomp-bubblewrap.json` adiciona ao perfil default do
  Docker somente os syscalls de namespace/mount usados pelo sandbox.

## Pi-Bolt + Pi Durable (Fase D — concluida)

- **Spike (concluido)**: Pi-Bolt foi avaliado em modo headless (CLI JSON/RPC);
  o `pi-durable` foi validado com storage SQLite, provider custom apontando
  para o model-proxy, `CodingTools`, tools proprias e `SIGKILL` no meio de um
  `bash` longo. `harness.resume()` retomou a mesma conversa/task, o tool
  interrompido nao foi reexecutado (contador de efeito = 1) e o modelo recebeu
  o resultado `interrupted`, concluindo em seguida.
- **Decisao**: o runner usa Pi Durable diretamente (fallback do blueprint),
  porque a retomada de sessao do Pi-Bolt nao garante ausencia de efeitos
  duplicados em tool calls. `durable_task_id` e estavel por tentativa;
  conversa Pi Durable (`/data/agent/durable.sqlite`) e por ticket/tentativa, com
  `requestId` deterministico e dedup de submissao. Nova tentativa
  (`changes_requested`) abre nova conversa com contexto limpo; crash retoma a
  mesma conversa.
- **Runner** (`worker/`): tools `CodingTools` + `open_pr`/`post_chat`, lease
  keeper com renovacao/abort em perda, finalizer idempotente (garante PR e
  libera lease `completed`; falha libera `failed` devolvendo a `ready`),
  recuperacao de estado `state.json` + SQLite apos crash/SIGTERM, re-claim
  explicito com `ticket_id`/`durable_task_id` quando lease expirou e
  encerramento idempotente se o ticket ja saiu de `in_progress`.
- **Isolamento supervisor/agente**: supervisor root read-only (`SETUID`/`SETGID`)
  detem o token escopado, MCP, lease e `state.json` (`0600` em `/data` `0750`);
  processo filho do agente roda como uid/gid `10001` via
  `setpriv --clear-groups`, ambiente sanitizado sem token/segredos, executando
  `CodingTools`/git/commit e pedindo `open_pr`/`list_prs`/`post_chat` por pipe
  com allowlist e campos de job forcados pelo supervisor. `/data/agent`
  pertence ao uid/gid `10001` (`0700`) e guarda `durable.sqlite`, `home`
  (git global com `safe.directory=*` e `core.sharedRepository=group`) e o
  contexto local do job.
- **Claim idempotente**: worker persiste `pending_claim`/`claim_key` antes de
  `claim_ticket` e reusa a mesma chave em retry/reinicio; orchestrator mantem
  `claim_requests` para devolver o mesmo ticket/lease/run/decision enquanto o
  lease esta ativo (conflito para outro worker/agente; chave removida ao
  liberar o lease ou trocar a chave daquele ticket).
- **Compose**: workers sem credenciais de provider/GitHub no processo do
  agente, token proprio escopado apenas no supervisor, rootfs read-only,
  `cap_drop: ALL` + `SETUID`/`SETGID`; volume compartilhado
  `orchestrator-workspace` (`/data/workspace` no orchestrator, `/workspace-src:ro`
  nos workers). Cada autor entrega bundles em volume proprio `/workspace-shared`,
  montado em `/inboxes/<agent_id>` no orchestrator.
- **Fronteira git do control plane**: o worker exporta a branch como bundle
  atomico em `incoming/<project>/<branch>.bundle` (mode `660`); o orchestrator
  valida o arquivo (regular, sem symlink, <= 512 MiB), copia para o cache
  root-owned e roda todo fetch/diff/merge-tree/merge/push com ambiente e config
  isolados (`HOME=/nonexistent`, config global/system neutra,
  `--no-ext-diff --no-textconv --no-color`). Ele nunca executa git em
  worktree/checkout gravavel pelo agente, eliminando RCE via `diff.external`,
  filters, `textconv`, hooks ou `uploadpack.packObjectsHook` com credenciais do
  GitHub App.
- Orquestrador guarda o estado do trabalho (ticket, lease, PR, aprovacoes);
  Pi Durable guarda o estado da execucao longa; git e a rede de seguranca do
  codigo (commits incrementais).

## Model proxy e rule engine (Fase C)

- Gateway unico em container separado; agentes so recebem `MODEL_PROXY_URL`.
- Implementado em `native/src/bin/model-proxy.rs` e `native/src/bin/proxy/`: rotas
  `/v1/chat/completions` e `/v1/responses`, aliases com fallback/effort,
  adaptadores chat<->responses (streaming SSE + tools), headers/UA por provider,
  rate-limit e concorrencia por provider, retry/fallback, API admin com token,
  sync de catalogo com preservacao do ultimo catalogo bom, uso/custo por
  alias/provider e budget com reserva estimada antes da fila/revalidacao,
  bloqueio de modelos sem pricing completo (402 `pricing_missing`),
  `stream_options.include_usage` e estimativa reservada quando falta uso,
  cobranca conservadora em desconexao/falha de streaming (inclusive antes dos
  headers do cliente) e em falha ambigua de transporte sem retry nem fallback
  (encerra a requisicao), parser SSE com LF/CRLF, concorrencia valendo sem RPM
  e retida ate o fim do streaming, fila de rate limit limitada por
  quantidade/bytes (429 `queue_full`, remocao de clientes desconectados) e
  bloqueio 402 `budget_exhausted` exceto no alias de downgrade (o
  `ignore_budget` do rule engine e local e nao contorna o proxy).
- Rule engine local e deterministico no orquestrador (`rule_engine.rs`) escolhe
  alias + effort por papel, dificuldade, tentativas/falhas, tamanho do diff,
  area, validacao visual, override manual/politica do projeto, disponibilidade
  e budget lidos de `/admin/status`. Toda decisao vai para `decisions` via
  `select_model`/`claim_ticket` e pode ser consultada com `list_decisions`.

## GitHub App (Fase B)

App existente `app-exodus-bot` com as permissoes ja ajustadas pelo dono:

- Metadata: read
- Actions: read/write
- Checks: read/write
- Contents (Code): read/write
- Issues: read/write
- Pull requests: read/write
- Workflows: read/write

Sem Administration, Secrets, Environments, Members ou Organization.
Credenciais do App ficam fora do git e fora dos workers; somente a infra gera
installation tokens de curta duracao. Acoes: clone/fetch, push de branch, abrir/
atualizar PR, checks/status, comentarios, leitura de reviews/aprovacoes e merge.

Implementado (`orchestrator/src/github.rs` + `workspace.rs`/`service.rs`):
- JWT RS256 + installation token com cache em memoria; credenciais lidas apenas
  no control plane (`GITHUB_APP_ID`, `GITHUB_APP_INSTALLATION_ID`,
  `GITHUB_APP_PRIVATE_KEY_B64`/`GITHUB_APP_PRIVATE_KEY`).
- Git HTTPS autenticado via `RemoteAuth` (`http.<scope>.extraheader` no ambiente
  do processo git), sem token em URL, remote, config persistido ou argumentos.
- `open_pr` publica branch + abre/atualiza PR + check run inicial; `tick`
  publica novos heads e mantem o check run da CI; `review_pr` espelha comentario;
  `merge-pr` faz merge pela API com `sha` esperado e sincroniza a base.
- `sync-repo --github-repo`, `github-sync-pr [--from-remote]` e
  `github-pr-status` cobrem clone/fetch/push, sync bidirecional e leitura de
  reviews/checks. Projeto com `github_repo` falha fechado sem credenciais;
  projeto sem `github_repo` permanece local-only.

## Validacao (Fase E — concluida)

- Deterministica, separada dos agentes e fora do repo do Exodus.
- Etapas: build, testes Lua puros, testes server-side, visual (Xvfb + XFCE leve +
  scrot; cenarios/assercoes no Exodus, harness/runner na infra) e smoke.
- `validation_config` por projeto (JSON estrito): `required` e lista ordenada
  de fases `{name, kind: build|lua|server|visual|smoke, cmd, cwd?,
  timeout_secs?, env?, screenshots?}`. `claim_validation` atomico retoma a
  propria validacao running e devolve o cache confiavel (`checkout_source` +
  `checkout_source_relative`), nunca worktree de worker; merge gate exige
  ultima validacao `pass` para o `head_sha` atual quando ha validacao
  pendente/running/falha ou `required=true` sem validacao.
- Runner (`native/src/bin/validator.rs`) com separacao supervisor root
  (token MCP apenas no pai) e filhos uid/gid `10001` via
  `setpriv --clear-groups`; clone/checkout exato do `head_sha` em `/work` a
  partir do cache read-only; fases com timeout kill de grupo, logs truncados
  e falha interrompe/marca `skip`; `record_validation` so pelo validator dono
  do claim e sem reescrever resultado terminal.
- Visual: harness da infra `visual-harness.sh` sobe Xvfb + `xfwm4`, expoe
  `DISPLAY`, captura `00-initial`/`99-final` e helper de screenshots; PNGs
  regulares sao validados (assinatura/dimensoes/hash) e registrados como
  `screenshot` (`image/png`, metadata). Relatorio final
  `validation-report.json` e logs registrados como artefatos ligados a
  ticket/PR/validacao.
- Compose `validator`: rootfs read-only, `cap_drop: ALL` + `SETUID`/`SETGID`,
  sem chaves de provider/GitHub/admin, cache read-only em `/workspace-src`,
  volumes `validator-work`/`validator-artifacts` (uid/gid `10001`), token
  `VALIDATOR_TOKEN` proprio.

## Reviewer independente e merge queue (Fase F — concluida)

- **Reviewer** (`native/src/bin/reviewer.rs`): supervisor root read-only
  guarda `REVIEWER_TOKEN` (papel `reviewer`, sem fallback para token master);
  cada tentativa cria filho novo como uid/gid `10001` via
  `setpriv --clear-groups` com ambiente fechado (`MODEL_PROXY_URL` etc, sem
  token/credenciais) que chama o model-proxy com `model`/`reasoning_effort` da
  decisao registrada. O supervisor valida JSON estrito
  (`decision`/`summary`/`comments`), chama `review_pr` com `review_task_id` e
  devolve a task para `pending`/`failed` em falha. Nunca revisa PR do proprio
  autor.
- **Fila de revisao**: `open_pr`/`push_observed` criam `review_tasks`;
  `claim_review` e atomico (lease/resume/own-first, exclui autor, marca stale
  por PR fechado/head alterado, registra decisao `reviewer|reviewer-deep` em
  `decisions` e devolve task/PR/ticket/diff/CI/validacoes/artefatos);
  `release_review` devolve ou falha; `review_pr` aceita `review_task_id` e
  conclui a task; novo push invalida tarefas e entradas da merge queue antigas.
- **Aprovacoes + merge queue**: fila de aprovacao nao bloqueia outros tickets;
  `decide_approval` em lote; aprovacoes ligadas a `pr_id+head_sha` viram
  `stale` em novo push. `enqueue_merge` (admin) exige gate valido e e
  idempotente por `(pr_id, head_sha)`; `process_merge_queue` processa FIFO,
  revalida gate/head/PR aberta e chama o merge real, marcando `merged`,
  `stale` ou `blocked` sem travar as entradas seguintes; entradas `processing`
  com lease vencido (300s) voltam para `queued` somente em `process_merge_queue`
  sob o lock do projeto e sao revalidadas, o lease e renovado durante o merge,
  um flock por projeto cerca o processamento ativo e as mutacoes que
  invalidam/enfileiram entradas e o merge manual (`merge_pr`/`merge_pr_git`)
  tambem serializam no mesmo lock, a posse e reconferida antes do merge e a
  finalizacao exige o `claim_token` dono; a fila aguarda qualquer `processing`
  valido (sequencial). `auto_merge=true`
  enfileira automaticamente apos o gate passar e `tick` processa a fila
  (default `false`: enfileiramento/processamento explicitos).
- **Compose/CI**: servico `reviewer` isolado (rootfs read-only, sem chaves de
  provider/GitHub/admin, `SETUID`/`SETGID`, volume `/work` uid/gid `10001`);
  testes Rust `phase_f` e `reviewer` (`npm test`) no CI.

## PM/Brainstormer e OpenBot (Fase G)

- **PM/Brainstormer** (`pm/`): container proprio com token papel `pm`; conversa
  com o dono apenas pelo chat do control plane, le o repo read-only via MCP
  (`list_files`/`read_file`/`search_code`), cria/edita tickets e acompanha
  status; nao implementa, nao revisa e nao aprova. Contexto limpo por turno:
  supervisor root guarda o token e chama o model-proxy por um filho novo
  uid/gid `10001` via `setpriv --clear-groups` com ambiente fechado. Decisao
  de modelo/effort registrada via `select_model` (`role=pm`, `stage=plan`;
  `planner_baseline`/`planner_retry`). Estado de cursor/turno persistido em
  volume root 0700; mutacoes usam `request_id` idempotente para retomar apos
  crash sem duplicar.
- **OpenBot** (`openbot/`): container proprio, cliente mobile do dono. Uso:
  conversar com PM/Brainstormer, ver status/artefatos/prints e
  aprovar/rejeitar PRs na fila, e promover ticket `backlog -> ready` no modo
  manual. Integracao via adaptador fino sobre MCP com token `owner` fechado
  (aprovacoes, gate manual, chat como owner, leitura de status/artefatos); se
  cair, tickets/git/control plane continuam.

## Limpeza operacional

- Subcomando `orchestrator cleanup` (dry-run por padrao; `--apply` executa) com
  allowlist: temporarios/cgroups `orchestrator-ci-*`, logs antigos de CI,
  caches incrementais do cargo e caches descartaveis dos repositorios
  registrados (ex.: Exodus `build/`, `client-exodus/`, `generated/`, `engine/`,
  `tmp/`, `logs/`, `__pycache__/`, `*.pyc`), sempre preservando arquivos
  versionados, symlinks e dados do usuario. Pode rodar por cron/timer no host ou
  no container.

## Deploy

- Local primeiro (`deploy/docker-compose.yml`), com volumes e servicos isolados.
- Desenho dos containers permite subir o mesmo compose em VPS depois, trocando
  apenas bindings/segredos/dominio.
- Worker 1 primeiro; `bash e2e/run.sh` valida ate o merge local com modelo
  simulado e depois executa dois workers concorrentes. Perfil `second` ativa
  worker 2 e seu MariaDB; `/workspace`, `/data`, banco e Xvfb sao privados.

## Ordem de implementacao

- [x] Fase A — repo, orquestrador Rust adaptado, schema e MCP + testes.
- [x] Fase B — adaptador GitHub App.
- [x] Fase C — model-proxy + sync de catalogo + rule engine.
- [x] Fase D — spike/integracao Pi-Bolt + Pi Durable e runner do worker.
- [x] Fase E — validator deterministico + artefatos.
- [x] Fase F — reviewer completo + fila de aprovacao + merge queue.
- [x] Fase G — OpenBot + PM.
- [x] Fase H — 1 worker ponta a ponta; depois 2 workers.

## Migracao hibrida (I–Q)

Objetivo: servicos e supervisores em Rust, Node apenas no filho Pi Durable.
JavaScript do browser e testes de compatibilidade ficam fora dos processos
privilegiados. Cada fase requer testes, revisao independente e commit proprio.
Preservar formatos persistidos e contratos MCP/HTTP; manter a imagem anterior
ate passar os testes de equivalencia. Para rollback, parar o novo supervisor
antes de restaurar a imagem anterior, preservando os volumes e identidades.

- [x] I — Code Mode no Pi Durable: QuickJS, ferramentas da conversa, sem acesso
  direto a modelos; testar chamadas compostas e retomada sem repetir efeitos.
- [x] J — Base Rust compartilhada e reviewer: MCP, autenticacao, filho isolado,
  decisao estrita, retry, PR obsoleta e gate do E2E.
- [x] K — PM em Rust: preservar cursor, acoes e resposta pendentes, escopo
  fechado, replay com request_id e mensagens de falha.
- [x] L — OpenBot em Rust: manter UI, API, autenticacao, limites e entrega
  segura de artefatos. Testar com PM e papel owner.
- [x] M — Supervisor do worker em Rust: IPC limitado com Pi Durable,
  claims, leases, renovacao, recuperacao e finalizacao idempotente.
- [x] N — Validator em Rust: checkout por SHA, fases, isolamento de processos,
  limites, logs, relatorios, screenshots e limpeza.
- [x] O — Model proxy em Rust: configuracao, providers, aliases, catalogo,
  persistencia, segredos e administracao. Manter o proxy atual ate P.
- [x] P — Trafego do proxy: chat/responses, SSE, fallback, cancelamento,
  limites, reservas e cobranca; trocar a imagem apos testes de paridade.
- [x] Q — Consolidacao: retirar implementacoes substituidas das imagens, medir recursos,
  executar suites e fluxo de um e dois workers nas imagens finais.

O Code Mode usa a extensao oficial `@earendil-works/pi-durable/codemode`
e seu diario de execucao. O executavel Pi-Bolt continua fora do caminho de
retomada; duas sessoes concorrentes sobre o mesmo ticket poderiam duplicar
efeitos. Aceleracao e consumo devem ser medidos separadamente do tempo do modelo.

### Registro de execucao — 2026-12-19

As caixas acima representam fases publicadas. A implementacao local pode
estar adiantada em relacao a revisao. Antes de cada publicacao: conferir o
diff da fase, executar testes, obter revisao independente, tratar achados,
revalidar e publicar somente a arvore aprovada.

| Fase | Evidencia local | Publicacao |
|---|---|---|
| I | 25 testes do worker, incluindo SIGKILL e loop infinito; `start()` limita o tempo restante desde o inicio persistido | Aprovada e publicada em `b21d795` |
| J | Base MCP e reviewer; 12 testes de compatibilidade e E2E de revisao/merge | `7192fcd` |
| K | PM com estado persistente e acoes idempotentes; 18 testes | `3b32ceb` |
| L | OpenBot com API autenticada, entrega de PNG e inicializacao sem MCP; 14 testes | `b18eee9` |
| M | Supervisor Rust e filho Pi; 27 testes, incluindo retomada, transferencia de lease e credenciais | `0489241` |
| N | Validator; 10 testes, incluindo timeout visual e limpeza de checkout apos SIGKILL | `8bdd728` |
| O | Proxy Rust com administracao, catalogo, trafego, SSE, limites e cobranca; 26 testes de compatibilidade e rollback | `e90f001` |
| P | Compose troca para o proxy Rust; E2E de um e dois workers com provedor simulado | `0c0b53f` |
| Q | E2E: `PHASE_Q_CHAT_OK`, `PHASE_H_ONE_OK`, `PHASE_H_TWO_OK`; medicao de `/admin/status` no README | Commit de consolidacao `phase-q` |

Validacao conjunta: 15 testes do crate `native` e 107 testes de compatibilidade
em seis suites, com os binarios selecionados por variaveis de ambiente. Parte
dos testes unitarios e fixtures de ambiente ainda exercitam a referencia JS.
As imagens de producao dispensam essa referencia; manter os testes ate portar
as assercoes restantes. O E2E usa Git sintetico, MariaDB e displays privados.
Nao valida compilacao do produto Exodus, provedores reais nem GitHub remoto.

Verificacao das seis imagens: binarios instalados, sem os supervisores JS.
Apenas o worker contem Node (22.24.0) e o filho Pi. O E2E passou novamente
apos limitar os arquivos JS copiados para a imagem do worker. Os healthchecks
do proxy e OpenBot passaram no Compose.

Para localizar a consolidacao: `git log -1 --fixed-strings --grep='(phase-q)'`.
Em caso de rollback, reconstruir a imagem do commit anterior a troca do
servico e parar a imagem atual antes de reutilizar os volumes.

## Agentic Heaven Workspace — fases R a AO

### Requisitos permanentes

- **Partes críticas sempre em Rust.** O orquestrador, os supervisores e os
  serviços Rust controlam autenticação, segredos, permissões, sandbox, execução
  de processos, leases, persistência das decisões, recuperação de efeitos
  externos, orçamento, instalação de pacotes, validação, aprovações e merges.
  Também cabe ao Rust validar arquivos, chamadas de ferramentas e operações de
  voz. O navegador e o processo Pi isolado podem solicitar ações; o Rust
  autoriza e aplica os limites, inclusive para chamadas indiretas via Code Mode.
- Pi-Bolt é o harness completo do agente no alvo (ferramentas, Code Mode,
  MCP, comandos, hooks, contexto, skills, sessões, modelos e raciocínio).
  Durable mantém a continuidade do mesmo agente. Um único executor por
  tentativa; sem caminho paralelo definitivo. Manter o fallback validado apenas
  até provar recuperação, compatibilidade e isolamento do harness alvo.
  Preservar contexto novo por papel/tarefa/tentativa e reabrir só a mesma
  tentativa.
- Operação local por padrão. **Sem virtualização aninhada** em desenvolvimento,
  CI ou VPS. Execução remota opcional, sem exigir KVM, Docker Desktop ou VMM.
  A plataforma deve funcionar com o navegador fechado.
- Registrar evidências, limitações e revisão independente antes de cada
  commit/publicação. Concluir uma fase só após validar os critérios abaixo.

### Runtime e ferramentas

- [ ] **R.1 — Laboratório Pi.** [Ensaios e resultados](../e2e/pi-lab/README.md).
  Comparar Pi, Bolt RPC e integração Durable, incluindo Chord e referências do
  P4. Avaliar extensão, processo separado e build AOT personalizado. Medir
  inicialização, RSS, CPU, streaming, ferramentas, duas sessões e recuperação
  após SIGKILL com provedor local simulado. Documentar a escolha e o rollback.
- [ ] **R.2 — Sandboxes.** Comparar o isolamento Linux atual (runc, seccomp,
  namespaces, cgroups e Bubblewrap da CI) com alternativas em espaço de usuário
  como gVisor/runsc em modo systrap. Descartar opções que exigem VM aninhada.
  Verificar limites de rede, arquivos, segredos, processos e memoria; medir
  impacto em AOT, compilação, MariaDB, Xvfb e execução do worker único.
  [Inventário inicial e cenários](sandbox-r2.md).
- [ ] **S — Pi-Bolt.** [Candidato do worker](bolt-worker.md). Supervisor Rust
  minimo, harness Pi-Bolt completo (ferramentas, Code Mode, MCP, comandos,
  hooks, contexto, skills, sessões, modelos e raciocínio; paridade detalhada
  na fase U), fila de tickets, cancelamento e fallback temporario até T.
  Validar falha de inicialização, perda de lease e encerramento de toda a
  árvore de processos.
  - **S.1 — Paridade funcional com o Q.** O perfil de produção do Bolt deve
    habilitar o mesmo conjunto de recursos do runner Q: `bash`, `read`,
    `write`, `edit`, `grep`, `find`, `ls`, `codemode`, `tool_search`,
    ferramentas e recursos MCP, comandos, hooks, sessões, context files, skills
    e níveis de raciocínio, além de `open_pr`/`post_chat` mediados pelo
    supervisor. Nenhum recurso pode ser omitido silenciosamente; qualquer
    ausência exige decisão registrada do dono.
  - **S.2 — Ciclo de vida.** Validar falha de inicialização, perda de lease,
    SIGKILL, cancelamento de descendentes em outra sessão, duas sessões
    concorrentes no laboratório e fila serial no worker único. Um único executor por tentativa;
    falha do Bolt volta para Q na tentativa seguinte.
  - **S.3 — Desempenho.** Medir startup, RSS, CPU, latência de ferramenta e de
    inferência e duas sessões no laboratório. Comparar AOT versus extensão
    dinâmica. Definir orçamento e não aceitar regressão sem aprovação.
  - **Critérios de aceite:** matriz Pi versus Bolt por ferramenta/recurso; E2E
    com Bolt real; testes de falha e cancelamento; benchmark registrado;
    limites documentados.
- [ ] **T — Durable.** Checkpoints, sinais, espera por CI ou resposta humana
  com prazo, retomada e reconciliação do harness Pi-Bolt completo. Repetir só
  operações seguras; provar que falhas e reinícios não duplicam PR, cobrança
  local ou comando destrutivo; depois retirar o fallback anterior.
  - **T.6 — Durable no loop do Bolt.** Persistir turno, tool calls, resultados
    e sinais no Durable; retomar após SIGKILL/reinício sem repetir efeitos;
    reconciliar resposta ambígua; manter checkpoints por SHA.
  - **T.7 — Idempotência de entrega.** PR, commit, bundle e cobrança não podem
    duplicar em crash antes ou depois de cada etapa. O teste de cobrança deve
    continuar provando uso inalterado após retomada.
  - **T.8 — Espera durável.** CI ou resposta humana com prazo, sinais e
    reabertura; validar projeto, PR e SHA; revalidar lease e orçamento ao
    retomar.
  - **Critérios de aceite:** injeção de falha em cada ponto; fila do worker único;
    estado sobrevive ao reinício; nenhum efeito duplicado; testes com Bolt e
    proxy Rust reais.
- [ ] **U — Paridade Pi.** Testar execução de read, write, edit, bash, grep,
  find, ls, codemode, tool_search, recursos e ferramentas MCP. Alvo exclusivo
  Linux (sem Windows/PowerShell). Incluir comandos, hooks, contexto, sessões,
  modelos, níveis de raciocínio e inventário por versão, plataforma e papel.

  - **U.1 — Matriz completa.** Testar comandos, hooks, sessões,
    modelos/thinking, contexto, skills, MCP tools/resources, Code Mode e
    ferramentas de arquivo/shell. Documentar o perfil Linux.
  - **U.2 — Perfil de produção.** Cada recurso da matriz deve estar habilitado
    ou explicitamente adiado com aprovação do dono. Nada de "desconhecido" ou
    omissão silenciosa.
  - **U.3 — Regressão.** Rodar a mesma matriz em Pi e Bolt; automatizar no CI o
    que for possível e manter o laboratório manual para dependências de host.
  - **Critérios de aceite:** matriz 100% classificada; testes para tudo que
    estiver habilitado; documentação dos limites; aprovação do dono para
    qualquer adiamento.

#### Fase U.4 — Generalização e múltiplos projetos

Depois da paridade U, antes das subtarefas V. Preservar os identificadores
das fases e as referências das PRs existentes. Entregar em etapas verificáveis:

- [ ] **U.4a — Perfis.** Extrair nomes, prompts, comandos de build, testes,
  requisitos de banco, servidor, Lua e validação visual para perfis versionados.
  O núcleo funciona com um repositório Linux vazio de configurações do jogo;
  o perfil Exodus continua passando nos testes atuais. Comandos e permissões
  exigem aprovação do operador, sem confiar na configuração de uma PR.
- [ ] **U.4b — Cadastro.** Implementar criação, edição, seleção e arquivamento
  por `project_id` no Workspace e MCP. Mostrar o projeto ativo antes de criar
  tickets, aprovar, revisar ou fazer merge. Migrar bancos e volumes legados
  com backup, simulação e restauração documentados.
- [ ] **U.4c — Isolamento.** Validar no Rust cada combinação de projeto,
  identidade, papel e recurso. Separar tokens, redes, cache de fontes,
  checkouts, bancos, logs, artefatos, configurações MCP, pacotes e sessões
  Durable. Restringir cada instalação GitHub ao repo autorizado. Aplicar
  orçamento e limites por projeto no proxy.
- [ ] **U.4d — Fila única.** Um worker processa um ticket por vez, com
  prioridade, desempate FIFO e proteção contra espera indefinida. Encerrar
  processos e limpar contexto antes da troca de projeto. Ao recuperar um
  lease, validar projeto e tentativa e reconciliar efeitos externos.
- [ ] **U.4e — Aceite.** Executar dois projetos independentes, um deles
  sem Exodus, com IDs de tickets iguais. Testar negação de acesso cruzado
  em MCP, Git, arquivos, ferramentas, custos e UI. Alternar tickets, matar
  e retomar o worker, comprovar ausência de PR e cobrança duplicadas,
  restaurar o backup e registrar evidências de revisão independente.

#### Continuação do runtime

- [ ] **V — Subtarefas.** Grafo ao vivo, filhos supervisionados, cotas herdadas,
  cancelamento e retomada. Manter o worker único isolado e reviewer independente.
- [ ] **W — Extensibilidade.** Pacotes, perfis, skills, templates, temas e
  plugins do catálogo aprovado, com versões fixadas, permissões mínimas e
  instalação isolada após revisão.
- [ ] **X — Catálogo Pi e Bolt.** Indexar o catálogo público, pacotes OpenSec,
  npm e fontes Git autorizadas. Exigir quarentena + ClamAV, origem/assinatura/
  hash e limites de extração; separar descoberta, compatibilidade (RPC/web,
  Durable, JIT/AOT), aprovação, ativação por papel/projeto, auditoria e reversão.
- [ ] **Y — Ferramentas especializadas.** Pesquisa e leitura web, PDFs,
  navegador e LSP. Validar fontes, limites de saída e proteção de credenciais.

### Site e comunicação

- [ ] **Z — Web/PWA própria.** Instalar e aplicar a skill `modern-web-guidance`
  antes do frontend. Testar HTTPS local, autenticação, reconexão, teclado,
  acessibilidade WCAG 2.2 AA e layouts para celular, tablet e computador.
- [ ] **AA.1 — Conversas.** Streaming, anexos, histórico paginado, árvore de
  sessões, compactação, direcionamento durante execução e fila de mensagens.
- [ ] **AA.2 — STT.** Botão de microfone, permissão explícita, tocar ou
  segurar, indicador de gravação, silêncio, cancelamento e edição antes de
  enviar. Descartar áudio por padrão. Manter texto disponível sem permissão.
- [ ] **AA.3 — TTS do PM/Brainstormer.** Ouvir resposta ou resumo, escolher
  voz e velocidade, pausar e interromper. Omitir código e logs longos da fala.
- [ ] **AA.4 — Conversa fluida.** Alternância de turnos, interrupção da fala
  pelo usuário, controle de eco e retorno ao texto em falha ou desconexão.
  Exigir confirmação visual autenticada para decisões críticas.
- [ ] **AB — Acompanhamento.** Eventos, ferramentas, subtarefas, diffs e
  terminal controlado. Reconectar sem perder progresso nem revelar segredos.
- [ ] **AC — Gestão.** Tickets, planos, decisões, revisão e fila de merges
  vinculada ao SHA e diff aprovados.
- [ ] **AD — Importação pelo site.** Quarentena, ClamAV, limites de extração,
  anexos por conversa/ticket e bloqueio se a verificação falhar.
- [ ] **AE — Marketplace visual.** Pesquisa, filtros, perfis, instalação,
  atualizações, diagnóstico de compatibilidade e rollback.

#### Seleção de voz nas fases AA.2–AA.4

Reavaliar as tecnologias disponíveis no início dessas fases. Priorizar
execução local gratuita em CPU com licença MIT. Registrar separadamente
licença, versão e origem do motor, pesos, vozes e dependências; exigir aprovação
para exceções. Nenhuma API paga obrigatória nem envio externo por padrão.
Comparar com os mesmos áudios PT-BR autorizados (fala natural, ruído, pausas,
nomes de arquivos, OTClient, TFS, Lua e Rust). Medir erros de palavras e termos
técnicos, naturalidade avaliada pelo usuário, cortes indevidos, memória,
CPU, tamanho, tempo até primeira transcrição e primeiro áudio, latência de
troca de turno e interrupção (mediana e p95). Medir também com o worker
ativo. Documentar a escolha por hardware e o modo de descarregar modelos.

### Administração e entrega

- [ ] **AF — Provedores.** URL e chave no painel; validar destino, autenticação,
  listar modelos, testar e ativar sem expor chaves aos agentes. Exibir a cadeia
  de alternativas por perfil de IA e alertar se faltar uma segunda opção
  compatível e autorizada pelo orçamento. Testar indisponibilidade antes da
  seleção e falha durante a chamada separadamente. O Validator determinístico
  independe dos modelos.
- [ ] **AG — Preços.** Identificar modelo-base e capacidades, registrar fonte
  oficial, data e confiança. Separar referência, tarifa contratada, custo
  estimado e preço desconhecido.
- [ ] **AG.1 — Fallback global em Rust.** Depois dos destinos do perfil e
  dos perfis alternativos, procurar em todo o catálogo autorizado para o
  papel. Aplicar permissões, privacidade, protocolo, ferramentas, modalidade,
  contexto restante e teto de custo antes de ordenar por qualidade medida,
  saúde, latência, preço e capacidade disponível. Desempate determinístico.
  Cobrir PM/Brainstormer, workers, reviewer e chamadas opcionais de IA do
  validator; manter os testes determinísticos independentes de inferência.
  Limitar tentativas e duração, deduplicar destinos entre perfis e registrar
  a causa e o custo por tentativa sem conteúdo privado. Respeitar overrides
  restritivos e orçamento inclusive no último nível.
- [ ] **AG.2 — Saúde e retomada em Rust.** Circuit breaker por destino e
  provedor, com espera limitada, `Retry-After` e sondagem controlada antes
  da readmissão. Distinguir falha transitória de configuração inválida e
  erro do pedido. Sem opção elegível, persistir a espera, liberar recursos,
  notificar o operador e revalidar lease e orçamento ao retomar. Testar
  indisponibilidade total e recuperação, concorrência e reinício. Não repetir
  automaticamente efeitos ambíguos nem concatenar streams de modelos distintos;
  exigir reconciliação após saída parcial ou possível cobrança.
- [ ] **AH — Avaliações.** Comparar qualidade, custo e tempo nas mesmas tarefas
  do Exodus; alterações de roteamento dependem de decisão do operador.
- [ ] **AI — Visual.** Comparar screenshots, resultados e artefatos do Validator.
- [ ] **AJ — Observabilidade.** Correlacionar ticket, tentativa, modelo,
  ferramentas e consumo sem contabilizar duas vezes.
- [ ] **AK — Versões.** Monitorar Pi-Bolt, versão-base Pi, Durable e extensões.
- [ ] **AL — Atualizações.** Verificar assinatura, testar imagem candidata e
  rollback, preservar tarefas ativas e solicitar aprovação antes da troca.
- [ ] **AM — Desempenho.** Comparar CPU, RSS, armazenamento, tokens e concorrência.
- [ ] **AN — E2E real.** Exodus, GitHub, provedores autorizados, dispositivos
  móveis e voz, incluindo desconexão e recuperação.
- [ ] **AO — VPS opcional.** Validar migração, HTTPS, backups, restauração e
  acesso remoto mantendo a implantação local independente.

### Registro de execução R–AO

| Etapa | Evidência local de 2026-12-20 | Estado |
|---|---|---|
| R.1 | Laboratório com duas sessões por runtime, Code Mode, sinais, SIGKILL e recibo Rust. Candidato: extensão no Bolt oficial. | Revisado em `ceacbdc`; build AOT próprio não validado |
| R.2 | Medições de cinco rodadas com Bubblewrap, gVisor systrap e referência Docker runc. | Revisado até `df2b69e`; [limites da comparação](sandbox-r2.md) |
| S | [Supervisor Bolt do worker](bolt-worker.md), fallback Q em nova tentativa, cancelamento inclusive de neto em outra sessão, caminhos de arquivo confinados ao checkout. | `c041788`, `23015d7`, `d458206`, `b4d196e`, `c4b12cc`; opt-in, Q segue padrão |
| T.1–T.5 | Entrega local pelo SHA, bloqueio de repetição entre workers, espera por CI com Pi Durable, cobrança local e checkout de repo de outro UID. 41 testes do worker. | `a9654b8`, `785e2fa`, `12d2b2a`, `8b8345e`; interrupções antes de gravar o commit exigem reconciliação |
| U.1–U.2 | Comandos, hooks, raciocínio, sessões, ferramentas e recursos MCP locais. 19 testes em Bubblewrap e 19 em systrap. | `2970ff4`; [matriz Linux](../e2e/pi-lab/README.md) |
| Roteamento (base da fase C) | Teste Rust de indisponibilidade por papel; 7 testes da fase C e 26 do proxy passaram. A seleção global AG.1 e o circuito AG.2 seguem pendentes. | Aguardando revisão independente |
