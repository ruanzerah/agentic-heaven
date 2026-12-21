# Fase S — candidato experimental do worker Linux

> **Alvo atual do dono (21/12/2026):** um único worker com o harness Pi-Bolt
> completo + Pi Durable e fila de tickets; alvo exclusivo Linux. O par
> `WORKER_EXECUTOR=q`/`bolt`, o perfil `worker-2` e o fallback descritos
> abaixo são o runtime validado/temporário até a fase T. Ver
> [`arquitetura-desejada.md`](arquitetura-desejada.md).

O supervisor lê `WORKER_EXECUTOR=q` (padrão) ou `bolt` apenas no papel
worker. PM, reviewer e validator continuam no fluxo Q. O worker grava a
escolha no claim pendente e no job. Somente a tentativa 1 pode usar Bolt.
Se a inicialização falhar, o worker encerra a tentativa como `failed`;
o próximo claim do ticket usa Q. Jobs antigos sem executor usam Q.
Para rollback, configure `q` antes de novos claims.

O binário Bolt não faz parte da imagem. Para o teste local com usuário
sem privilégios, use o diretório do binário verificado no laboratório R.1:

```sh
cargo build --locked --manifest-path native/Cargo.toml --bin worker --bin model-proxy
WORKER_BIN="$PWD/native/target/debug/worker" WORKER_NODE="$(command -v node)" \
  PROXY_BIN="$PWD/native/target/debug/model-proxy" \
  BOLT_DIR=/caminho/pi-bolt-linux-x64-jit node --test worker/test/*.test.js
```

A CI testa a variante oficial JIT de Bolt 1.5.0 para Linux x64. Para repetir
no Compose, passe `BOLT_VARIANT=jit` e `BOLT_ARCHIVE` com o `.tar.xz`
correspondente a `bash e2e/run.sh`. A variante `default` mantém o binário
sem JIT para comparação. Cada variante exige seu próprio SHA-256 fixado.
Veja [latência e custo de memória](../e2e/pi-lab/README.md).

O teste pressupõe as dependências de `worker` instaladas. Como root o
supervisor aceita apenas `/opt/pi-bolt/pi`, com o diretório da distribuição
montado somente para leitura. O Compose continua com Q. Execute o candidato
apenas em ambiente descartável com repositório e provedor simulados.
O isolamento de arquivos depende do container. Além disso, a extensão
`worker/bolt/worker.js` filtra `read`, `write` e `edit` pelo caminho real do
checkout: bloqueia caminhos absolutos externos, `..`, `~`, NUL e symlinks
(inclusive pendentes) que saiam do checkout, e entrega à ferramenta o caminho
canônico já validado. O filtro falha fechado e é coberto por teste unitário e
E2E com o Bolt real; o container segue como segunda camada, especialmente
contra o que não passe por essas ferramentas. O shell e processos MCP podem
criar symlinks e escrever em paralelo. A validação de caminhos não garante
isolamento contra trocas concorrentes entre a validação e a abertura.

O helper Git prepara o checkout antes do RPC. O Bolt recebe um HOME novo,
sem token MCP. O helper grava nesse HOME um `.gitconfig` protegido (0600) com
`safe.directory` apontando apenas para o caminho resolvido do repositório
fonte do job (inclusive quando o Compose o monta em outro caminho, como
`/workspace-src/repos/...`) e para o `.git` desse repositório, mais
`core.sharedRepository = group`: o repositório fonte pertence ao orquestrador
(outro UID) e o `git-upload-pack` do clone local valida o gitdir e só aceita
`safe.directory` vindo de configuração protegida, não de `GIT_CONFIG_*`. Sem
esses dois caminhos o Compose falha com "detected dubious ownership".
O supervisor entra no checkout com `env -C` após o `setpriv`.
Cada tentativa começa uma sessão vazia. `--session-dir` fixa o histórico
JSONL em `$HOME/sessions` no HOME exclusivo da tentativa, fora do checkout,
mesmo se `.pi/settings.json` indicar outro diretório. O histórico pode conter
dados do ticket, código e saídas de ferramentas. Permanece no volume até
limpeza pelo operador e é acessível a processos com o mesmo UID do agente.
Serve para diagnóstico; o supervisor não o usa como recibo de entrega nem
reabre a conversa automaticamente após falha.
A extensão oferece `list_prs` e `post_chat` pelo supervisor. Para o chat,
o Rust fixa remetente e projeto, renova o lease e identifica cada envio
pelo run e número sequencial. O orquestrador confere `expected_run_id` e
lease na transação da mensagem. Um reenvio com o mesmo `request_id` e
conteúdo recupera o recibo. Uma nova chamada do modelo é um novo envio.
O perfil inclui `read`, `write`, `edit`, `bash`, `ls`, `find`, `grep`,
`codemode` e `tool_search`. O filtro valida também a raiz de cada busca (por
padrão, o checkout), inclusive nas chamadas aninhadas do Code Mode, que
herdam o bloqueio de edição após `open_pr`. Context files (`AGENTS.md`) e skills entram no system prompt somente quando
pertencem ao checkout; o hook remove instruções lidas de diretórios
ancestrais ou globais antes do envio. O projeto é confiado explicitamente
(`--approve`) para carregar `.pi/skills` e `.pi/mcp.json`; `--no-extensions`
continua fechando extensões de terceiros. Servidores MCP do projeto rodam como
o UID do agente, sem `ORCHESTRATOR_TOKEN`; ferramentas e recursos MCP ficam
disponíveis na conversa, além do perfil fixo de `--tools`; `tool_search`
descobre e declara ferramentas MCP com exposição `deferred` para a chamada
seguinte. `.pi/mcp.json` é
código do projeto e seus comandos são executados automaticamente na
inicialização da tentativa, portanto o repositório precisa ser confiável. `.pi/SYSTEM.md` e
`.pi/APPEND_SYSTEM.md` do projeto são neutralizados no hook, e `.pi/settings.json`
vale no container. Antes do primeiro prompt o Rust exige que `get_state`
confirme o provedor `exodus`, o alias, o nível de raciocínio do claim e
zero mensagens. Uma divergência encerra a tentativa como falha de inicialização.
Os testes com Bolt verificam `reasoning_effort` no proxy para `low`, `medium`
e `high`. O Code Mode recebe `// @options: {"timeout_ms":
60000}` forçado (preservando `max_output_tokens`); o Q usa 64 MiB de memória
no sandbox, o built-in do Bolt usa 256 MiB — divergência de limite registrada.
A imagem traz
`fd-find` e `ripgrep` para o agente pesquisar sem baixar executáveis. O shell
roda no checkout com `TERM=dumb`, `GIT_TERMINAL_PROMPT=0` e
`GIT_CONFIG_NOSYSTEM=1`; o supervisor limpa o ambiente antes, sem token MCP.
O container delimita o acesso do shell, como no Q.
Ao iniciar `open_pr`, a extensão passa a aceitar somente `read`, `ls`, `find`,
`grep`, `list_prs`, `post_chat`, `open_pr` e `codemode` com o mesmo filtro
nas chamadas aninhadas. Novas chamadas a ferramentas e recursos MCP são
bloqueadas. Antes de executar Git, o Rust suspende o Bolt e os descendentes
da tentativa com `SIGSTOP`, incluindo servidores MCP, processos em outra
sessão e órfãos adotados. Inspeciona as threads em `/proc`, usa `pidfd` para
sinalizar e encerra os descendentes com `SIGKILL` antes do commit, confirmando
a saída pelos descritores. O prazo é de dois segundos. Falha de inspeção ou
sinalização interrompe a entrega. Serviços anteriores à tentativa ficam de fora.
O supervisor confere o lease, prepara a entrega, publica e persiste o ID.
Só o Bolt recebe `SIGCONT` para concluir a conversa. Isso pressupõe o volume privado do worker,
sem escritores externos ou terceiros enviando `SIGCONT`. Chamadas seguintes devolvem esse ID;
o finalizador confere a PR aberta e não recria uma PR já entregue.
Sem pedido explícito, a entrega automática usa o bundle depois de encerrar
o Bolt. O limite `WORKER_TIMEOUT_SECONDS` (padrão 7200) vale por execução do
agente. O supervisor usa grupos de processos e subreaper Linux para limpar
descendentes; requer `/proc` e permissão de sinalizar o UID do agente.

## Recuperação da entrega local (T.1)

O Rust persiste `bolt_started` antes do prompt. Depois que o Bolt encerra e o
Git cria o commit, persiste `bolt_commit` com SHA e resultado em `state.json`.
Se a exportação falhar, o supervisor pode recriar o bundle do mesmo commit
com o lease da mesma tentativa. Ele confere branch e SHA sem iniciar o Bolt,
sem criar outro commit e sem repetir inferência. O orquestrador aceita
`expected_local_head` e `expected_attempt` juntos em `open_pr`: confere o
SHA importado e, dentro da transação, o lease ativo do worker. Esses parâmetros
exigem projeto sem GitHub remoto. Uma PR existente só serve como recibo se
corresponder ao autor, ticket, branch e SHA.

Se o supervisor gravou `bolt_started` e ainda não persistiu `bolt_commit`
nem `delivery`, ele para antes de renovar ou executar novamente. Preserve o
volume e confira o run, o checkout, os custos e as PRs antes de autorizar nova
tentativa.

## Reconciliação entre workers (T.2)

Depois da gravação local e antes do prompt, `renew_lease` com `begin_bolt`
e `expected_attempt` registra a geração no SQLite do orquestrador. Somente a
primeira tentativa de um projeto local pode começar. O supervisor acrescenta
`bolt_checkpoint: true` à abertura da PR. O orquestrador exige que a marca
corresponda à geração pendente, mantendo a entrega de checkpoints locais de
outros executores quando não há geração Bolt. A intenção sobrevive à
expiração do lease. Impede novo claim explícito ou automático, abertura de
PR sem checkpoint e liberação do lease até a transação de criação da PR.
Uma resposta perdida ao início exige reconciliação mesmo se nenhum prompt
tiver sido enviado. Instale o orquestrador antes de atualizar o worker e
drene as tentativas experimentais anteriores antes da troca.

Para resolver uma geração interrompida, pare o worker e guarde o estado
local. Confira os efeitos e a auditoria `bolt_started`. Caso seja seguro
autorizar outra tentativa, um administrador deve mover o ticket para
`blocked` e, após expirar o lease, para `ready` via `update_ticket_status`.
Essa transição remove a intenção e registra `bolt_reconciled`. Preserve o
`state.json` antigo fora do caminho ativo antes de reiniciar o worker. O
próximo claim usa Q. A retomada Durable da geração ainda está pendente.
Não habilitar em produção.

## Espera pela CI com Pi Durable (T.3)

`WORKER_BOLT_WAIT_CI_SECONDS` habilita a espera após entregar uma PR local
(0 desabilita, máximo 86400). O supervisor persiste o prazo absoluto e libera
o lease antes de iniciar uma tarefa Pi Durable sem ferramentas ou modelo.
O worker fica ocupado durante a espera. O processo Node fecha após gravar a
tarefa adormecida em `/data/agent/ci-<uuid>.sqlite`. O supervisor Rust consulta
`wait_for_ci` a cada dois segundos, confere projeto, PR e SHA, grava o resultado
e reabre a tarefa para sinalizar `pass`, `fail`, `stale` ou `timeout`.
Reiniciar o worker mantém o prazo e não cria outro claim enquanto houver uma
espera. O sinal é informativo: a autorização de merge permanece no orquestrador.
Os recibos SQLite ficam no volume até a limpeza pelo operador.

Com `PROXY_BIN`, o teste de recuperação de bundle usa o proxy Rust com
preços sintéticos e verifica duas chamadas faturadas, custo positivo e
igualdade do registro de uso antes e depois das retomadas. Isso cobre o
replay da entrega local; falhas durante uma requisição ainda podem exigir
conferência junto ao provedor.

## Paridade com o runner Q (S.1)

A matriz abaixo liga cada recurso ao comportamento do perfil de produção
(opt-in) e à evidência correspondente. O Q continua sendo o padrão e o
fallback da tentativa seguinte.

| Recurso | Perfil Bolt | Evidência e limite |
| --- | --- | --- |
| `read`, `write`, `edit` | Habilitados, confinados ao checkout | `bolt-paths.test.js` e E2E com Bolt real bloqueiam absolutos externos, `..`, `~`, NUL e symlinks; a ferramenta recebe o caminho canônico validado. |
| `bash` | Habilitado no checkout, como o UID do agente | Ambiente sem token MCP, `TERM=dumb`, Git não interativo; bloqueado após `open_pr`. O container segue como limite de acesso. |
| `ls`, `find`, `grep` | Habilitados com raiz confinada | E2E cobre busca recursiva ignorando links externos; imagem traz `fd-find` e `ripgrep`. |
| `codemode`, `tool_search` | Built-ins habilitados | Chamadas aninhadas passam pelo mesmo filtro e bloqueio pós-entrega; `timeout_ms` forçado a 60 s. Heap do built-in é 256 MiB contra 64 MiB no Q (divergência registrada). |
| Ferramentas e recursos MCP | `.pi/mcp.json` do projeto via `builtin:mcp` | Servidor real local cobre ferramenta, lista/leitura de recurso e descoberta `deferred`; MCP roda como o UID do agente, sem `ORCHESTRATOR_TOKEN`, e é bloqueado após `open_pr`. Config é código do projeto, executado na confiança de `--approve`. |
| Hooks | `before_agent_start` e `tool_call` ativos | Filtram contexto, skills e caminhos com falha fechada; `SYSTEM.md`, `APPEND_SYSTEM.md` e `forceSystemPrompt` são neutralizados. |
| Context files e skills | `AGENTS.md` e `.pi/skills` do checkout | Testes cobrem instrução/skill externa ou global removida e neutralização de override de prompt. |
| Sessões | Uma sessão nova por tentativa; histórico JSONL fora do checkout | `--session-dir` fixa `$HOME/sessions` mesmo com `.pi/settings.json`; histórico é diagnóstico e não é usado como recibo nem retomado (fase T). |
| Raciocínio | `low`, `medium`, `high` | O Rust exige `get_state` com provedor `exodus`, alias, nível e zero mensagens antes do prompt; testes conferem `reasoning_effort` no proxy. |
| `open_pr`, `post_chat`, `list_prs` | Mediados pelo supervisor Rust | Lease/tentativa, remetente e projeto fixados pelo Rust; recibos transacionais e recuperação após queda testados. |
| Comandos de extensão (`/...`) | Não expostos no worker | O supervisor envia um prompt fixo; não há canal interativo de comandos e o Q também não expõe comandos. O dono decidiu em 21/12/2026 manter a omissão igual ao Q; o laboratório da fase U valida comandos do runtime. |

Decisões do dono em 21/12/2026: o orçamento de referência do Bolt JIT está em
[e2e/pi-lab/README.md](../e2e/pi-lab/README.md)
(startup mediano ≤ 80 ms, primeira resposta ≤ 20 ms, Code Mode constante
≤ 100 ms, pico do container worker ≤ 120 MiB, CPU ≤ 1,5 s; regressão maior
que 10% sobre a mediana registrada ou violação de teto bloqueia a promoção;
inferência externa fora do orçamento). A imagem e o worker opt-in continuam
com Bolt JIT e extensão dinâmica; o build AOT fica como alternativa de
laboratório.

Se o supervisor gravou `bolt_started` e não persistiu `delivery`, ele para
antes de renovar ou executar novamente. Preserve o volume e confira o run,
o checkout, os custos e as PRs antes de autorizar nova tentativa. A expiração
do lease pode tornar o ticket elegível em outro worker. Falta reconciliação
global e retomada Durable (fase T). Não habilitar em produção.
