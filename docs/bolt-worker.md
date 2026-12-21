# Fase S — candidato experimental do worker Linux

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
  BOLT_DIR=/caminho/pi-bolt-linux-x64 node --test worker/test/*.test.js
```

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
contra o que não passe por essas ferramentas. Não há na imagem do worker outro
processo independente com escrita no checkout. As edições e `open_pr`
são sequenciais no Bolt; o modelo não
cria symlinks. Por isso a validação estática cobre o modelo de ameaças atual,
mas confinamento por SO fica para quando houver escritor concorrente no mesmo
checkout.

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
inicialização da tentativa; um servidor MCP já em execução não é congelado
pelo `open_pr` (o bloqueio de escrita do hook vale para as ferramentas do
agente), portanto o repositório precisa ser confiável. `.pi/SYSTEM.md` e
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
`open_pr` encerra as edições da tentativa. Enquanto a ferramenta aguarda,
o supervisor confere o lease, prepara a entrega, publica e persiste o ID
antes de devolvê-lo à conversa. Chamadas seguintes devolvem esse ID;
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
