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
  BOLT_DIR=/caminho/pi-bolt-linux-x64 node --test worker/test/*.test.js
```

O teste pressupõe as dependências de `worker` instaladas. Como root o
supervisor aceita apenas `/opt/pi-bolt/pi`, com o diretório da distribuição
montado somente para leitura. O Compose continua com Q. Execute o candidato
apenas em ambiente descartável com repositório e provedor simulados.
O isolamento de arquivos depende do container; a seleção de ferramentas
por si só não restringe caminhos ao checkout.

O helper Git prepara o checkout antes do RPC. O Bolt recebe um HOME novo,
sem token MCP. O helper grava nesse HOME um `.gitconfig` protegido (0600) com
`safe.directory` apontando apenas para o repositório fonte do job e
`core.sharedRepository = group`: o repositório fonte pertence ao orquestrador
(outro UID) e o `git-upload-pack` do clone local só aceita `safe.directory`
vindo de configuração protegida, não de `GIT_CONFIG_*`. Sem isso o Compose
falha com "detected dubious ownership". A extensão expõe `list_prs` pelo supervisor. O perfil inclui
`read`, `write` e `edit`. A entrega automática usa o bundle depois de encerrar
o Bolt. O limite `WORKER_TIMEOUT_SECONDS` (padrão 7200) vale por execução do
agente. O supervisor usa grupos de processos e subreaper Linux para limpar
descendentes; requer `/proc` e permissão de sinalizar o UID do agente.

Se o supervisor gravou `bolt_started` e não persistiu `delivery`, ele para
antes de renovar ou executar novamente. Preserve o volume e confira o run,
o checkout, os custos e as PRs antes de autorizar nova tentativa. A expiração
do lease pode tornar o ticket elegível em outro worker. Falta reconciliação
global e retomada Durable (fase T). Não habilitar em produção.
