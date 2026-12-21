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
cargo build --locked --manifest-path native/Cargo.toml --bin worker
WORKER_BIN="$PWD/native/target/debug/worker" WORKER_NODE="$(command -v node)" \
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

Se o supervisor gravou `bolt_started` e não persistiu `delivery`, ele para
antes de renovar ou executar novamente. Preserve o volume e confira o run,
o checkout, os custos e as PRs antes de autorizar nova tentativa. A expiração
do lease pode tornar o ticket elegível em outro worker. Falta reconciliação
global e retomada Durable (fase T). Não habilitar em produção.
