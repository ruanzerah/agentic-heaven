# R.1 — Pi e Pi-Bolt em RPC

Teste de laboratório Linux x86-64. O script Node inicia os dois executáveis
em sandboxes descartáveis do Bubblewrap e mede o início de cada sessão.
O supervisor de produção continua em Rust. Nenhuma imagem da V1 é necessária.

## S.3 — Duas sessões com extensão dinâmica

Com as variáveis da reprodução abaixo, execute cinco vezes
`node --test --test-reporter=spec e2e/pi-lab/turn.test.mjs`. Cada rodada
inicia duas sessões simultâneas por runtime, primeiro Pi e depois Bolt.
Medianas de dez sessões por runtime, Bubblewrap, Intel i5-13420H, Node
26.15.0, Pi 1.10.0 e Bolt 1.5.0. Sem descarte de aquecimento.

| Runtime | Até get_state (ms) | Primeira resposta (ms) | RSS final (MiB) | CPU (ms) | Total (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Pi | 445,26 | 49,45 | 191,43 | 887 | 659,5 |
| Bolt | 47,32 | 6,93 | 72,70 | 413,5 | 411,5 |

`startupMs` inclui a criação do sandbox. `firstResponseMs` mede do envio
do prompt até o primeiro `message_end` do assistente com provedor local
simulado. O total termina em `agent_settled`. RSS e CPU são do processo
em `agent_end`, sem subprocessos.

`toolMs` segue a ordem de conclusão validada no teste. Intervalos observados
entre eventos RPC no cliente, em ms:

| Runtime | write | edit | read | find | ls | grep | bash | tool_search | diagnóstico | read interno | codemode |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Pi | 2,925 | 2,744 | 2,852 | 14,969 | 1,653 | 4,250 | 4,308 | 2,112 | 0,237 | 1,765 | 72,211 |
| Bolt | 1,330 | 1,187 | 0,004 | 0,955 | 0,004 | 0,783 | 2,569 | 0,004 | 0,003 | 0,072 | 330,876 |

Eventos podem chegar juntos pelo pipe, comprimindo intervalos curtos.
O `read` interno está incluído em `codemode`. A regressão observada em
Code Mode exige investigação antes da promoção. Em
`e2e/pi-lab/codemode.test.mjs`, chamadas repetidas na mesma sessão com
`return "constant-ok"` mediram, sem medianas, 337–384 ms no Bolt e 55–63 ms
no Pi na primeira chamada, 322–327 ms e 29–34 ms na segunda. O resultado
`Script completed` do Bolt reporta `Wall time 0.3 seconds` também para a
constante, indicando custo por chamada antes de a leitura do arquivo
participar. Esses números são de execuções locais e não definem orçamento.
Continuam pendentes o orçamento aprovado, inferência externa, comparação
com extensão AOT própria e métricas dos dois workers completos em Compose.

## Reprodução

Linux com namespaces de usuário, `bwrap`, `rustc` ≥ 1.77 no PATH, `rg`, `fd`,
`/usr/bin/node` ≥ 22.19.0 (mínimo do Pi), npm, Bash, g++, sqlite3, Xvfb,
xdpyinfo, scrot, awk, grep, curl, OpenSSL 3, ClamAV atualizado, tar e xz.
O teste usa o layout do CachyOS (`/usr/lib` contém o carregador ELF),
Mesa por software e `/usr/share/glvnd/egl_vendor.d/50_mesa.json`.
O laboratório fica fora da CI Ubuntu por depender desse layout, de namespaces
locais e de binários externos verificados. Executar manualmente antes de
promover qualquer candidato; para o segundo backend e a referência Docker ver
[R.2](../../docs/sandbox-r2.md). Opcionalmente, `LAB_DB_ROOT=<usr extraído do
pacote mariadb>` acrescenta MariaDB ao ensaio de sandbox; `measure.mjs` mede
tempo, CPU, memória e tarefas dos três backends com um cgroup v2 delegado
(ver R.2).

```bash
# Na raiz do infra-exodus, em filesystem com execução permitida.
set -euo pipefail
LAB=$(mktemp -d "$HOME/pi-lab-XXXXXXXX")
(
  cd "$LAB"
  repo=opensec-git/Pi-Bolt
  curl -fsSLo release.pub "https://raw.githubusercontent.com/$repo/bolt-v1.5.0/keys/release.pub"
  echo 'ca62e43535443d2bb7235c954d565ec843dabf58a457e4bfaf27de5df4594a51  release.pub' | sha256sum -c -
  for f in SHA256SUMS SHA256SUMS.sig pi-bolt-linux-x64.tar.xz; do
    curl -fsSLo "$f" "https://github.com/$repo/releases/download/bolt-v1.5.0/$f"
  done
  openssl pkeyutl -verify -pubin -inkey release.pub -rawin -in SHA256SUMS -sigfile SHA256SUMS.sig
  grep ' pi-bolt-linux-x64\.tar\.xz$' SHA256SUMS | sha256sum -c -
  tar -xf pi-bolt-linux-x64.tar.xz
  clamscan -ri --max-filesize=500M pi-bolt-linux-x64
)
# Exigir Signature Verified Successfully, hashes OK e Infected files: 0.
npm install --prefix "$LAB/stock" --ignore-scripts --no-audit --no-fund \
  @earendil-works/pi-coding-agent@1.10.0
export PI_NODE_MODULES="$LAB/stock/node_modules"
export BOLT_DIR="$LAB/pi-bolt-linux-x64"  # diretório extraído contendo pi
"$BOLT_DIR/pi" --version
PI_LAB_ROUNDS=10 node --test e2e/pi-lab/rpc.test.mjs
# Para os ensaios com Durable, instalar as dependências fixadas do worker:
npm ci --prefix worker --ignore-scripts --no-audit --no-fund
node --test --test-concurrency=1 e2e/pi-lab/*.test.mjs
```

Release [bolt-v1.5.0](https://github.com/opensec-git/Pi-Bolt/releases/tag/bolt-v1.5.0),
arquivo `pi-bolt-linux-x64.tar.xz`, SHA-256
`2c5c281395fffd58ce4d611c7211bf06fab9457d6b72988b321fa879b73a6a51`.
Na primeira execução foram conferidos a assinatura Ed25519, o hash e os
arquivos extraídos com ClamAV. O aviso `No models available` é esperado no
inventário e na extensão que abre o Durable. Os demais ensaios registram
um provedor HTTP simulado, acessível somente no loopback de cada sandbox.

## Primeiro ensaio — 2026-12-20

CachyOS x86-64, Node 26.15.0, Bubblewrap 0.13.1. Dez rodadas com ordem
alternada e processos novos. Medianas, sem limpar o cache de páginas do SO:

| Executável | Até `get_state` + inventário | RSS em `session_start` |
|---|---:|---:|
| Pi 1.10.0 em Node | 457,5 ms | 151.226 KiB |
| Pi-Bolt 1.5.0 (Pi 1.10.0, JIT off) | 48,5 ms | 81.960 KiB |

O tempo inclui iniciar `bwrap` e carregar a extensão TypeScript. RSS inclui
páginas compartilhadas. Os números medem o início do RPC, sem inferência,
execução das ferramentas ou Durable integrado. O teste exige a mesma lista
ativa nos dois processos: `bash`, `codemode`, `edit`, `find`, `grep`, `ls`,
`read`, `tool_search` e `write`. `--no-extensions` também desliga as extensões
embutidas: ativar explicitamente `builtin:codemode` e `builtin:tool-search`.

O teste confere sessão vazia, ausência de uma variável sentinela, zero
capabilities efetivas, somente loopback e ausência de `/dev/kvm` e do socket
Docker padrão. A extensão de diagnóstico é confiável. Essas observações
não certificam a segurança de extensões de terceiros. O ensaio não depende de
virtualização aninhada. A análise de isolamento de produção pertence à R.2.

Separadamente, `npm test` em `worker/` passou nos 26 testes da referência JS
e nos 27 com `WORKER_BIN` apontando para o supervisor Rust da fase Q.
Esses testes exercitam o runner atual com Node. O candidato segue no laboratório.

## Ferramentas, sessões concorrentes e recuperação

`turn.test.mjs` inicia duas sessões por runtime. Cada uma grava e altera
`sample.txt` com conteúdo próprio. O servidor SSE local devolve a mesma
sequência de chamadas a ambas. O teste exige os resultados das nove ferramentas,
a leitura aninhada em Code Mode, dois fragmentos de resposta e a descoberta de
`lab_diagnostic` apenas após `tool_search`. Para preservar ferramentas diferidas,
usamos seleção aditiva (`+grep,+find,+ls,+codemode,+tool_search`); a lista
fechada do inventário deixou o diagnóstico fora da pesquisa no primeiro ensaio.

Uma execução com dois processos simultâneos em cada grupo:

| Runtime | Tempo até `agent_settled` (ms) | CPU do processo (ms) |
|---|---:|---:|
| Pi | 685 / 679 | 915 / 915 |
| Bolt | 424 / 419 | 422 / 422 |

São observações de uma rodada, sem garantia de ganho em produção. A CPU soma
modo usuário e sistema do processo até `agent_end`, incluindo o provedor
simulado e as threads do runtime, excluindo processos filhos.

O teste de interrupção encerra a sandbox com SIGKILL depois da gravação e
antes de Bash terminar. O arquivo de sessão do Bolt reabre com a chamada,
sem o resultado da ferramenta. Consultar o histórico não repetiu a gravação.

`durable.test.mjs` testa uma extensão TypeScript carregada pelo Bolt 1.5.0
(JIT desligado), com os pacotes npm do worker, Durable 1.10.0 e SQLite via
Chord. Só o diretório temporário do teste em `/trial` persiste entre processos.

- A tarefa adormecida sobreviveu ao encerramento, recebeu um sinal ao reabrir
  e manteve o resultado após um segundo encerramento.
- Um modelo simulado do Durable acionou Bash. Após o primeiro append e antes
  do fim do comando, o teste encerrou o processo. Ao reabrir, Durable registrou
  `interrupted`, o modelo concluiu o turno e o arquivo continha uma única cópia.
- No Code Mode, o script concluiu um append e iniciou outro antes da interrupção.
  O script retomado leu o diário, tratou a interrupção da chamada aninhada e
  gravou um terceiro arquivo. Cada efeito ocorreu uma vez. O teste usa o
  `BoundedSandbox` do worker, limite de 64 MiB e `models: false`.

### Ponte entre o loop do Bolt e a persistência do Durable

`bridge.test.mjs` registra `lab_effect` como ferramenta do próprio Bolt.
A extensão grava um identificador de intenção em um documento Durable no
SQLite antes de pedir confirmação via RPC. Um programa Rust de teste, fora
da sandbox, aceita uma única operação fixa por diretório privado. Ele verifica
o dono simulado, o identificador da chamada e o recibo da operação.

O teste encerra a sandbox após criar o recibo e antes de confirmar ao Bolt.
Ao reenviar a mesma chamada, o dono antigo é recusado durante uma transferência
simulada. Quando o dono volta a ser autorizado, o recibo já existente permite
confirmar a intenção original. Um identificador diferente é recusado.

Limites: o provedor simulado reenvia deliberadamente o mesmo `call_0` em uma
nova sessão. O recibo é o próprio efeito de teste; não há transação distribuída
com GitHub. O arquivo de dono simula a troca sequencial, sem disputa concorrente
ou expiração real. A confirmação RPC serve apenas como transporte de teste.
Nenhum diálogo ou identificador vindo do modelo autoriza operações em produção.

## U.1 — comandos, hooks e sessões

`parity.test.mjs` executa um comando de extensão `/lab-id probe` descoberto
por `get_commands`. Confere a notificação, o modelo simulado selecionado,
a mudança de raciocínio para `high`, os dois eventos `session_start` e o
novo identificador após `new_session`. Nenhum prompt deve chegar ao modelo:
o endpoint de teste é uma porta fechada no loopback isolado.

O segundo cenário habilita o MCP integrado apenas para a sessão de teste.
O servidor `mcp.mjs` usa stdio com respostas fixas. Cada runtime chama
`mcp__lab__echo`, lista e lê `fixture://sample`. O teste verifica os três
resultados e a resposta final. Os demais cenários mantêm `--no-mcp`.

| Plataforma e perfil | Capacidade verificada | Limite |
|---|---|---|
| Linux x86-64, Pi 1.10.0 e Bolt 1.5.0 no laboratório | Comandos, hooks, sessões, modelo local, raciocínio, `read`, `write`, `edit`, `bash`, `find`, `ls`, `grep`, `tool_search`, `codemode`, ferramenta e recurso MCP | Extensões fixas, MCP local com dados sintéticos |
| Linux x86-64, candidato Bolt do worker | `read`, `write`, `edit`, consulta `list_prs` via Rust, exportação e PR local | Sem shell ou Code Mode no perfil candidato |
| PM e reviewer | Mantêm o fluxo Q e as permissões existentes | Sem habilitação Bolt |
| Validator | Verificações determinísticas | Sem dependência de modelo |

No Windows nativo, a execução PowerShell ainda precisa de validação própria:
registrar versões de `pwsh` e do runtime, testar `-NoProfile -NonInteractive`,
UTF-8, caminhos com espaços, encerramento dos descendentes e códigos de saída
com `$LASTEXITCODE`. O supervisor atual depende de Linux, `/proc` e grupos
de processos. Estes ensaios não qualificam Windows nem habilitam PowerShell.

## Decisão para o próximo protótipo

Priorizar a extensão no Bolt oficial com um único executor por turno. O
[Coding Agent](https://github.com/opensec-git/Pi-Bolt/tree/bolt-v1.5.0/packages/coding-agent)
usa `pi-agent-core`. Abrir um [Harness Durable](https://github.com/opensec-git/Pi-Bolt/tree/bolt-v1.5.0/packages/durable)
dentro da extensão provou interoperabilidade; a persistência só cobriu as ações
iniciadas pelo próprio Durable. O ensaio não converte o loop RPC do Bolt em
um loop durável. A extensão carregada dinamicamente também não foi compilada AOT.

Na fase S, o supervisor Rust precisa gerar a identidade a partir da tentativa,
da operação e dos argumentos validados, verificar o lease real no ponto de
execução e reconciliar recibos sem depender de IDs repetidos pelo modelo.
Testar reconexão do cliente e disputa real por lease antes de ativar o novo
runner. Usar os exemplos 19, 20, 38–44 e o
[P4](https://github.com/opensec-git/Pi-Bolt/tree/bolt-v1.5.0/apps/p4) como referências.
O processo separado mantém a compatibilidade com o Node da fase Q, ao custo
de mais IPC e memória. O build AOT próprio exige manter a entrada e o kit a
cada versão. Manter ambos como alternativas a medir. Se faltar uma garantia,
manter o runner Q e reverter entre tentativas, sem trocar o executor em curso.
