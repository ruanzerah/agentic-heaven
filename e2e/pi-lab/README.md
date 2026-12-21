# R.1 — Pi e Pi-Bolt em RPC

> **Nota (21/12/2026):** o alvo atual é um único worker com harness Pi-Bolt
> completo + Pi Durable, fila de tickets e Linux exclusivo; as métricas
> históricas de dois workers abaixo continuam como evidência da fase S até a
> simplificação.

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
participar. Esses números são de execuções locais anteriores à variante JIT;
o orçamento aprovado para o Bolt JIT está registrado abaixo. A medição com
inferência externa continua pendente. A comparação com extensão AOT e as
métricas dos dois workers completos em Compose também estão abaixo.

### S.1 — Matriz Pi versus Bolt

| Ferramenta/recurso | Pi 1.10.0 no laboratório | Bolt 1.5.0 JIT no laboratório | Worker Bolt (produção opt-in) |
| --- | --- | --- | --- |
| `read`, `write`, `edit`, `bash` | Sim (`turn.test.mjs`) | Sim (`turn.test.mjs`) | Sim; caminhos confinados ao checkout, `bash` no UID do agente e sem token MCP (E2E) |
| `ls`, `find`, `grep`, `tool_search` | Sim (`turn.test.mjs`) | Sim (`turn.test.mjs`) | Sim; raiz confinada, ferramenta `deferred` descoberta após busca (E2E) |
| `codemode` | Sim (`turn.test.mjs`, `codemode.test.mjs`) | Sim (`turn.test.mjs`, `codemode.test.mjs`) | Sim; chamadas aninhadas passam pelo filtro, prazo forçado de 60 s; heap 256 MiB contra 64 MiB no Q |
| Ferramentas e recursos MCP | Não medido neste laboratório (fase U) | Não medido neste laboratório (fase U) | Sim; `.pi/mcp.json` do checkout, servidor como UID do agente sem token, ferramenta/recurso bloqueados após `open_pr` (E2E) |
| Context files e skills | Não medido neste laboratório (fase U) | Não medido neste laboratório (fase U) | Sim; `AGENTS.md` e `.pi/skills` filtrados pelo hook; `SYSTEM.md`, `APPEND_SYSTEM.md` e override neutralizados (E2E) |
| Hooks | `session_start` e `agent_end` no laboratório | Idem no laboratório | `before_agent_start` e `tool_call` ativos no worker, com falha fechada (testes unitários/E2E) |
| Sessões | Duas sessões RPC concorrentes (`turn.test.mjs`) | Duas sessões concorrentes e reabertura do JSONL após SIGKILL (`turn.test.mjs`) | Sessão nova por tentativa, histórico em `$HOME/sessions` fora do checkout; retomada Durable fica para a fase T |
| Modelo e raciocínio | RPC com provedor local simulado | RPC com provedor local simulado | `low`, `medium` e `high` conferidos em `get_state` antes do prompt e no `reasoning_effort` do proxy (E2E) |
| `open_pr`, `post_chat`, `list_prs` | Não são ferramentas nativas do Pi | Não medido neste laboratório; mediação pelo supervisor Rust no worker | Sim; lease, tentativa, remetente e recibos transacionais testados (E2E) |
| Comandos de extensão (`/...`) | Não medido neste laboratório (fase U) | Não medido neste laboratório (fase U) | Não expostos no worker: prompt fixo do supervisor, sem canal interativo (como no Q) |

Nos itens de MCP, contexto, skills e comandos, o Bolt reutiliza os mesmos
pacotes Pi 1.10.0; a matriz executável completa em Pi e Bolt é o escopo da
fase U. O perfil não omite nenhum recurso usado pelo runner Q. O repositório
precisa ser confiável porque `.pi/mcp.json` executa comandos do projeto na
inicialização; a extensão do worker continua carregada dinamicamente (JIT) e
a variante AOT foi medida separadamente no laboratório. Detalhes em
[docs/bolt-worker.md](../../docs/bolt-worker.md).

### S.3 — Variante JIT para Code Mode (21/12/2026)

Medianas de dez sessões por variante no mesmo host em Bubblewrap, alternando
a ordem de Pi 1.10.0, Bolt 1.5.0 padrão e Bolt 1.5.0 JIT. Cada sessão executa
duas chamadas `return "constant-ok"` e uma escrita seguida de leitura em
Code Mode. Tempos em ms; RSS do processo ao final em MiB, sem medir o pico.

| Variante | Início | Constante 1 | Constante 2 | Escrita + leitura | RSS | CPU | Total |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Pi | 484,23 | 65,13 | 32,10 | 35,59 | 200,96 | 990,50 | 693 |
| Bolt padrão | 57,23 | 346,95 | 343,32 | 348,78 | 108,99 | 1115 | 1117 |
| Bolt JIT | 55,87 | 61,87 | 23,37 | 25,06 | 172,61 | 562,50 | 183 |

O candidato de CI usa a [variante JIT oficial](https://pi-bolt.opensec.in/docs/builds.html).
A segunda chamada caiu 93% frente ao Bolt padrão, com cerca de 64 MiB a mais
de RSS por processo nesse ensaio. A comparação isola a variante do runtime;
não separa o custo da thread, do WASM e da execução do script. O sandbox
continua criando uma thread e uma VM QuickJS por chamada. O teto de heap
de 256 MiB por VM não é memória pré-alocada nem limite de RSS do worker.
Não extrapolar para inferência remota, outras CPUs ou para o runner Q.

Para reproduzir, repita a verificação de assinatura, SHA e antivírus abaixo
também para `pi-bolt-linux-x64-jit.tar.xz` (mesmo release, SHA-256
`1f38578bde17bedac314fe6e3d71f245ede7dcb7bbe397c227e6df0bd533bd1c`).
Com `PI_NODE_MODULES` configurado, execute `node --test e2e/pi-lab/codemode.test.mjs`
dez vezes com `BOLT_DIR` apontando para cada distribuição. Compare as medianas
de `codeMs`, `startupMs`, `rssBytes`, `cpuMs` e `elapsedMs`.

### S.3 — Extensão AOT (21/12/2026)

Compilamos `e2e/pi-lab/fixture.ts` no Bolt 1.5.0 com
`pi --agent-dir DIR compile --out OUT`. O comando baixou o runtime e o kit do
release oficial, gerou um executável com a extensão embutida e o `doctor`
confirmou `compiled in .../fixture.ts`. O mesmo fluxo compilou também
`worker/bolt` (com entrada `index.js` reexportando `worker.js`) e o `doctor`
confirmou a extensão embutida; essa extensão do worker não foi medida em E2E
neste ensaio.

Medianas de dez rodadas alternando Bolt dinâmico e AOT, sem descarte de
aquecimento, Bubblewrap, Intel i5-13420H, Node 26.15.0, Pi 1.10.0 e Bolt 1.5.0.
Em `turn.test.mjs`, cada rodada inicia duas sessões concorrentes: n=20 sessões
Bolt por variante e n=40 para Pi, repetido nas duas metades. Em
`codemode.test.mjs`, uma sessão por rodada: n=10 para cada variante Bolt e
n=20 para Pi. Tempos em ms; RSS do processo ao final em MiB.

| Runtime | Até `get_state` | Primeira resposta | RSS | CPU | Total |
| --- | ---: | ---: | ---: | ---: | ---: |
| Pi | 482,40 | 52,55 | 196,73 | 934,0 | 705 |
| Bolt dinâmico | 53,45 | 7,02 | 121,50 | 348,5 | 151 |
| Bolt AOT | 25,01 | 7,08 | 127,41 | 330,5 | 133 |

| Runtime | Início | Constante 1 | Constante 2 | Escrita + leitura | RSS | CPU | Total |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Pi | 497,81 | 70,47 | 32,05 | 37,36 | 188,48 | 1002,0 | 718,5 |
| Bolt dinâmico | 62,51 | 60,28 | 21,96 | 22,81 | 146,74 | 567,5 | 191,5 |
| Bolt AOT | 29,48 | 57,38 | 23,21 | 25,95 | 151,31 | 498,5 | 151,0 |

AOT reduziu o início do Bolt em cerca de 28 ms e o total do turno em 12%,
sem diferença relevante nas chamadas Code Mode nem na primeira resposta. O
RSS final ficou 5–6 MiB maior. O ganho é menor que o da variante JIT, exige
baixar o kit e recompilar a cada versão do Bolt e não altera o isolamento.
Por decisão do dono, a imagem e o worker opt-in continuam usando o Bolt JIT
com extensão dinâmica; o AOT permanece como alternativa de laboratório.

Para reproduzir, no diretório extraído do Bolt JIT verificado:

```bash
mkdir -p "$LAB/aot-agent/extensions"
cp e2e/pi-lab/fixture.ts "$LAB/aot-agent/extensions/fixture.ts"
"$BOLT_DIR/pi" --agent-dir "$LAB/aot-agent" compile --out "$LAB/aot-out"
export PI_LAB_AOT=1 PI_LAB_AGENT_DIR="$LAB/aot-agent"
export BOLT_DIR="$LAB/aot-out" PI_NODE_MODULES="$LAB/stock/node_modules"
node --test --test-reporter=spec e2e/pi-lab/turn.test.mjs
node --test --test-reporter=spec e2e/pi-lab/codemode.test.mjs
```

O `probe.mjs` monta o agent-dir com escrita para os locks de confiança do
Bolt. `PI_LAB_AOT=1` cobre os ensaios com `fixture.ts` (`turn` e `codemode`),
não `checkpoint.ts`, `bridge.ts` nem o probe padrão de inventário/RPC sem
`experiment`. O `doctor` confirma a compilação, mas o teste acima é a
verificação funcional.

### S.3 — Dois workers completos em Compose

Em 21/12/2026 executamos o E2E completo com dois workers Q e depois dois
workers Bolt JIT simultâneos, provedor simulado e repositório sintético:
`BOLT_ARCHIVE=/caminho/pi-bolt-linux-x64-jit.tar.xz BOLT_VARIANT=jit bash e2e/run.sh`.
O retorno foi 0 em 64,371 s, incluindo build das imagens e todas as fases Q.
Os marcadores `PHASE_Q_CHAT_OK`, `PHASE_H_ONE_OK`, `PHASE_H_TWO_OK` e
`PHASE_S_BOLT_OK` foram confirmados.

Pico de memória do cgroup (`memory.peak`), CPU (`cpu.stat`) e vida do
container de cada execução do worker durante o ensaio:

| Worker | Executor | Memória pico | CPU | Vida |
| --- | --- | ---: | ---: | ---: |
| worker-1 | Q (par concorrente) | 102,75 MiB | 1,24 s | 7,26 s |
| worker-2 | Q (par concorrente) | 100,71 MiB | 1,29 s | 7,26 s |
| worker-1 | Bolt JIT (par concorrente) | 100,94 MiB | 0,87 s | 0,37 s |
| worker-2 | Bolt JIT (par concorrente) | 102,14 MiB | 0,80 s | 0,37 s |

Serviços de apoio no mesmo ensaio, sem somar porque compartilham páginas e
têm tempos de vida diferentes:

| Container | Memória pico | CPU | Vida |
| --- | ---: | ---: | ---: |
| worker-1-db | 169,10 MiB | 2,95 s | 56,62 s |
| worker-2-db | 169,74 MiB | 2,11 s | 20,47 s |
| validator | 60,97 MiB | 1,15 s | 1,51 s |
| provider simulado | 30,36 MiB | 6,04 s | 59,93 s |
| orchestrator | 11,13 MiB | 2,68 s | 50,72 s |
| model-proxy | 10,50 MiB | 2,78 s | 56,97 s |
| openbot | 9,41 MiB | 0,19 s | 7,08 s |

Os valores incluem overhead do container e são de um host, uma execução e um
provedor simulado; não extrapolam para carga real. O worker Bolt JIT não usou
mais memória em pico que o Q neste ensaio e terminou antes.

### Orçamento aprovado para o Bolt JIT (S.3)

O dono aprovou em 21/12/2026 este orçamento de referência para o Bolt JIT
opt-in, no mesmo host e benchmark com provedor simulado:

| Métrica | Teto | Medido |
| --- | ---: | ---: |
| Startup mediano do Bolt (duas sessões RPC) | 80 ms | 53–56 ms |
| Primeira resposta mediana | 20 ms | 6,93–7,02 ms |
| Code Mode, mediana de chamada constante | 100 ms | 61,87 ms |
| Pico de memória do container worker em Compose | 120 MiB | 102,14 MiB |
| CPU do container worker em Compose | 1,5 s | 0,80–0,87 s |

Qualquer mediana mais de 10% acima da mediana registrada no mesmo ensaio ou
qualquer violação de teto bloqueia a promoção e exige investigação e nova
aprovação do dono. A latência de inferência externa fica fora deste orçamento
por depender do provedor; o provedor simulado mede apenas a resposta local.
Os testes de laboratório e o E2E não reprovam automaticamente por esses
limites: a conferência é feita antes de promover o candidato.

Decisões do dono em 21/12/2026, registradas também em
[docs/bolt-worker.md](../../docs/bolt-worker.md): comandos de extensão
`/...` continuam não expostos no worker, igual ao Q; a imagem e o worker
opt-in usam Bolt JIT com extensão dinâmica e o build AOT permanece como
alternativa de laboratório.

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
| Linux x86-64, candidato Bolt do worker | `read`, `write`, `edit`, consulta `list_prs` via Rust, exportação e PR local | Ver matriz atualizada na [fase S](../../docs/bolt-worker.md) |
| PM e reviewer | Mantêm o fluxo Q e as permissões existentes | Sem habilitação Bolt |
| Validator | Verificações determinísticas | Sem dependência de modelo |

O alvo é exclusivamente Linux. O supervisor usa `/proc` e grupos de processos.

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
