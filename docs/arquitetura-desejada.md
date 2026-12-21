# Arquitetura desejada — Agentic Heaven

> Decisão do dono (21/12/2026): simplificar o worker para **um único
> agente com harness completo** e uma **fila de tickets**. Este documento
> descreve o alvo; o histórico de migração continua em
> [`blueprint.md`](blueprint.md).

## 1. Ideia central

Pense no worker como **uma pessoa com um harness completo à disposição**:

- um único worker;
- ele puxa tickets de uma fila, um de cada vez;
- dentro dele roda o harness Pi-Bolt completo, com todas as ferramentas e
  recursos disponíveis — como um agente em OpenCode, Pi ou outro harness;
- **Pi Durable** é a camada de continuidade desse mesmo agente: mantém sessão,
  checkpoints e recuperação após crash, SIGKILL ou perda de lease, sem repetir
  efeitos;
- **Code Mode** continua habilitado porque mantém o contexto limpo e deixa a
  execução mais rápida em chamadas compostas.

Não existem dois workers nem dois executores competindo por tentativa. Existe
**um agente, um harness, uma sessão por tentativa** e, por trás dele, um
supervisor Rust mínimo que cuida apenas de identidade, lease, segurança e
entrega.

## 2. O que o agente tem à disposição

O harness Pi-Bolt roda completo dentro do worker:

- ferramentas de código: `read`, `write`, `edit`, `bash`, `grep`, `find`, `ls`;
- **Code Mode** e `tool_search`;
- ferramentas e recursos MCP do projeto;
- comandos, hooks, arquivos de contexto (`AGENTS.md` etc.) e skills;
- sessões, modelos, seleção de `reasoning_effort` e níveis de raciocínio;
- subagentes/recursos do próprio harness quando habilitados pela fase V/W;
- **pacotes/extensões do harness**: skills, plugins, ferramentas, perfis,
  templates e temas, instalados a partir do catálogo aprovado.

### 2.1 Pacotes, plugins e marketplace do harness

O worker não fica preso só ao que vem embutido na imagem: ele pode usar
pacotes do ecossistema do harness — a mesma ideia de um OpenCode/Pi com
plugins, skills e ferramentas extras — desde que passem pelo controle do
orquestrador.

- **Catálogo**: indexa Pi/Bolt, pacotes OpenSec, npm e fontes Git autorizadas,
  separando catálogo público de catálogo aprovado para o projeto.
- **Tipos**: skills, plugins, ferramentas (tools), perfis, templates e temas.
- **Descoberta x ativação**: encontrar um pacote não significa que ele pode
  rodar. O operador/política aprova; a ativação é por papel, projeto e
  tentativa.
- **Segurança**: todo pacote entra em quarentena, passa por ClamAV, verificação
  de origem/assinatura/hash, limites de extração e revisão de permissões.
- **Compatibilidade**: antes de ativar, valida versão do Pi-Bolt/harness,
  protocolo RPC/web, suporte a Durable, JIT/AOT, ferramentas disponíveis e
  plataforma Linux).
- **Instalação isolada**: versão fixada, diretório/volume próprio, permissões
  mínimas e sem acesso a segredos; o agente usa o pacote, mas não recebe
  tokens do control plane nem chaves de provider.
- **Rust manda**: o agente pode pedir/descobrir um pacote; quem autoriza,
  instala, ativa e registra auditoria é o lado Rust (orquestrador/supervisor).
- **Ciclo de vida**: atualização testada em imagem candidata, aprovação antes
  da troca, preservação de tarefas ativas e rollback para a versão anterior.
- **Marketplace visual**: evolução no Exodus Workspace (fase AE) com pesquisa,
  filtros, perfis, instalação, atualizações, diagnóstico de compatibilidade e
  rollback.

O supervisor Rust **não é um segundo agente** e não recorta as ferramentas do
harness. Ele apenas:

- guarda o token MCP escopado do worker (o agente nunca vê segredos);
- renova o lease e encerra a árvore de processos se perder o lease;
- media ações externas (`open_pr`, `post_chat`, `list_prs`) com allowlist;
- coleta o bundle atômico e executa a finalização idempotente.

O agente filho roda como UID/GID `10001`, com ambiente sanitizado, sem chaves
de provider, sem credenciais do GitHub App e sem token MCP no processo.

## 3. Papéis

| Papel | Onde vive | Responsabilidade |
|---|---|---|
| Operador | OpenBot/CLI | conversar, acompanhar, aprovar/rejeitar PRs e promover tickets no modo manual |
| PM/Brainstormer | Container próprio + OpenBot | ler repo read-only, criar/editar tickets, acompanhar status; conversar com o dono |
| **Worker (único)** | Container próprio | puxar o próximo ticket da fila, implementar com o harness completo, commitar e entregar PR |
| Validator | Runner determinístico | build, Lua, server-side, visual (Xvfb + XFCE + scrot) e smoke; gerar artefatos |
| Reviewer | Contexto limpo próprio | revisar PR de outro agente; nunca revisar o próprio trabalho |
| Orquestrador | Control plane Rust | filas, tickets, leases, decisões, aprovações, merge queue e auditoria |
| Model-proxy | Serviço Rust separado | inferência com aliases, fallback, budget, rate limit e catálogo |

## 4. Fluxo em filas

O sistema é um pipeline de filas; cada etapa reivindica um item, trabalha com
lease e entrega o próximo passo.

### 4.1 Fila de tickets

- Tickets ficam em `backlog` ou `ready` no orquestrador.
- No modo automático o PM promove `backlog → ready`; no modo manual o operador
  promove.
- O **único worker** faz `claim_ticket` atômico/idempotente e pega o próximo
  ticket `ready` (FIFO, com prioridade opcional definida pelo projeto).
- Enquanto ele trabalha em um ticket, os demais ficam esperando na fila — não
  há segundo worker concorrendo.
- Em falha definitiva (`release_lease` com falha), o ticket volta para
  `ready`; em crash ou lease expirado, o run antigo é abandonado e o lease
  removido, mantendo o ticket `in_progress` reivindicável por `claim_ticket`.

### 4.2 Execução no worker

1. `claim_ticket` devolve `{ticket, lease, run, model_decision}`; `attempt`
   fica aninhado em `run`/`lease`, enquanto `ticket.attempts` guarda o
   contador de tentativas, e o `executor` é configuração local do worker
   persistida junto do claim pendente.
2. O agente Pi-Bolt inicia uma sessão durável para a tentativa
   (`durable_task_id` estável).
3. O agente usa o harness completo: ferramentas de código, Code Mode, MCP,
   comandos, hooks, contexto, skills, modelo/effort escolhidos.
4. Inferência sempre pelo model-proxy, sem chave no agente.
5. Em crash/SIGKILL/perda de lease, o Durable retoma a **mesma tentativa** com
   checkpoints e sem repetir efeitos já confirmados.
6. Nova tentativa (`changes_requested`) abre sessão nova com contexto limpo.
7. Ao concluir, o agente pede `open_pr`; o supervisor exporta bundle atômico e
   publica via orquestrador.

### 4.3 Fila de validação/CI

- `open_pr` cria/atualiza PR, check e tarefa de validação.
- O Validator faz `claim_validation` atômico e roda o `head_sha` exato em
  checkout read-only.
- O CI sandbox roda o mesmo `head_sha` em cópia descartável sem rede.
- Resultados e artefatos ficam registrados contra ticket, PR e SHA.

### 4.4 Fila de review

- `review_tasks` recebe uma tarefa por PR/head.
- O Reviewer reivindica com `claim_review`, sempre excluindo o autor do PR.
- Recebe diff, CI, validação, artefatos e decisão de modelo; responde JSON
  estrito (`approve` ou `request_changes`).
- Novo push invalida review/aprovação antigos.

### 4.5 Aprovação e fila de merge

- Aprovação humana é vinculada a `pr_id + head_sha`; novo push a torna `stale`.
- A `merge_queue` é sequencial: revalida PR aberta, head, gate, validação e CI
  antes de aplicar o merge exatamente no `head_sha` aprovado.
- Conflito ou mudança de head → `stale`/`blocked`, exigindo rebase e novo
  review.
- Smoke falho no head integrado cria ticket de hotfix e mensagem
  `EMERGENCY MEETING` no chat.

## 5. Pi-Bolt + Pi Durable, sem confusão

| Peça | O que é | O que não é |
|---|---|---|
| **Pi-Bolt** | o harness completo do agente: ferramentas, Code Mode, MCP, comandos, hooks, contexto, skills, sessões, modelo/effort | não é um segundo agente nem um supervisor de segurança |
| **Pi Durable** | camada de persistência/continuidade: journal/checkpoints, `durable_task_id`, retomada da mesma tentativa, deduplicação de efeitos | não é outro executor nem outro harness |
| **Supervisor Rust** | portaria do worker: token escopado, lease, mediação externa, bundle, finalização | não é o cérebro do agente nem limita as ferramentas do harness |

O alvo é **um único runtime de agente**: Pi-Bolt como harness e Durable como
continuidade. Durante a transição, o runner já validado pode permanecer como
fallback interno até a retomada durável do Bolt estar provada; depois deixa de
existir como caminho paralelo.

## 6. Limites que continuam valendo

- Segredos somente no control plane e no model-proxy; nunca no agente.
- O agente fala apenas com o model-proxy e o MCP autorizado.
- Git do control plane nunca executa em worktree gravável pelo agente; todo
  fetch/diff/merge/push usa ambiente e config neutros.
- Bundles são arquivos inertes validados (regular, sem symlink, ≤ 512 MiB).
- Ações externas têm `request_id`/recibo e reconciliação para não duplicar PR,
  cobrança ou comando.
- CI roda sem rede, com cgroup v2, rlimits, tmpfs com quota e kill do grupo.
- Containers com rootfs read-only, `cap_drop: ALL` e capabilities mínimas.
- Tudo escopado por `project_id` e papel; operação cross-project é rejeitada.
- Operação local-first, sem virtualização aninhada; VPS é opcional.

## 7. O que muda em relação ao desenho anterior

- **Sai** o segundo worker; **entra** fila de tickets explícita para um único
  worker.
- **Sai** a ideia de dois executores/“modos” competindo; **entra** um harness
  completo Pi-Bolt com Durable como continuidade.
- **Sai** a exposição de detalhes internos do supervisor como se fossem o
  agente; **fica** um supervisor Rust mínimo e invisível para segurança/lease.
- **Mantém** Code Mode como recurso importante de contexto e desempenho.
- **Inclui** pacotes/extensões e marketplace de harness (skills, plugins,
  ferramentas, perfis, templates e temas) com versão fixada, quarentena,
  aprovação, ativação por papel e rollback.
- **Mantém** filas separadas para validação/CI, review e merge, agora somadas à
  fila de tickets.

## 8. Fases e evolução

- **Atual/próximo**: fechar a fase S e a fase T para consolidar o worker único
  com Pi-Bolt completo + Durable (retomada sem duplicar efeitos).
- **U**: inventariar e testar a paridade completa do harness Pi (ferramentas,
  comandos, hooks, contexto, sessões, modelos e raciocínio) — alvo exclusivo
  Linux.
- **U.4**: generalização e múltiplos projetos. Perfis configuráveis, seleção
  explícita, isolamento de dados e uma fila compartilhada com um worker.
  [Critérios de aceite](blueprint.md#fase-u4--generalização-e-múltiplos-projetos).
- **V**: subtarefas dentro do mesmo worker, com cotas herdadas e cancelamento.
- **W/X**: extensibilidade e catálogo Pi/Bolt com versões fixadas, permissões
  mínimas e rollback.
- **Y**: ferramentas especializadas (web, PDF, navegador, LSP).
- **Z–AE**: Exodus Workspace Web/PWA, conversas com streaming/anexos, voz local
  STT/TTS, acompanhamento, gestão, importação em quarentena e marketplace.
- **AF–AN**: administração de provedores, preços, fallback global, circuit
  breaker, avaliações, observabilidade, versões, updates, desempenho e E2E real.
- **AO**: VPS opcional com HTTPS, backup e restauração, mantendo a operação
  local independente.
