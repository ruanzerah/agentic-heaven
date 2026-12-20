# R.2 — Isolamento sem virtualização aninhada

## Estado inicial (2026-12-20)

Linux com Docker Engine nativo, `runc` 1.6.1, seccomp e cgroup v2.
O daemon local não tem `runsc` registrado. A inspeção usou `docker info`
e `docker compose -f deploy/docker-compose.yml --profile second config`
sem inicializar serviços nem alterar o daemon.

- O Compose declara raiz somente leitura, `no-new-privileges` e `cap_drop: ALL`.
  Orquestrador, workers, PM, reviewer e validator readicionam `SETUID` e
  `SETGID` para rebaixar privilégios. Cada worker participa da rede
  padrão e da rede interna de seu banco. A rede padrão compartilhada exige
  verificação de alcance entre serviços e de saída externa.
- O orquestrador tem um cgroup delegado para CI e perfil seccomp próprio.
  O Compose não declara limites globais de memória e PIDs por worker.
  Medir os picos de compilação antes de propor esses limites.
- Na R.1, o Bubblewrap expôs apenas loopback, capabilities efetivas zeradas,
  sem `/dev/kvm` e sem socket Docker padrão. Esse ensaio tem alcance menor
  que o necessário para um worker comunicar-se com proxy e MariaDB.

## Ensaio local de compatibilidade

Após preparar [o laboratório R.1](../e2e/pi-lab/README.md), na mesma sessão
Bash com `set -euo pipefail` e suporte a zstd:

```bash
(
  cd "$LAB"
  curl -fsSLo gvisor.tar.zstd https://storage.googleapis.com/gvisor/releases/release/20261214.0/x86_64/gvisor.tar.zstd
  echo '0017f87e94d855d103158a2d506933ba9ea047010d3edeaba5c8e93a6813a18c5fdb0e9e6c98b9605d8e8377244a121a9937eb0aec4154b4fa6d3c3bef6c51fb  gvisor.tar.zstd' | sha512sum -c -
  tar -xf gvisor.tar.zstd runsc gvisor-bin
  echo '3335f54e8fe03a51854f9670017a125c2fee6604f36495858285402bbd564978  runsc' | sha256sum -c -
  clamscan -ri --max-filesize=300M runsc gvisor-bin
  ./runsc --version
  ./runsc help bwrap 2>&1 | grep -F 'runs command in gVisor sandbox'
)
PI_LAB_SANDBOX=systrap RUNSC_BIN="$LAB/runsc" node --test --test-concurrency=1 e2e/pi-lab/*.test.mjs
```

Nessa versão, `bwrap` é um subcomando nativo do `runsc`. A ajuda local imprime
`bwrap [flags] <cmd> - runs command in gVisor sandbox with a bubblewrap-like cli.`
O subcomando cria o bundle OCI e atribui o ID `runsc-bwrap-<número>`.
Se a ajuda não reconhecer o subcomando, interromper o ensaio.

Os dez testes passaram tanto em Bubblewrap quanto em `runsc` release-20261214.0
rootless (`bwrap`, rede externa desativada). Duas sessões compilaram C++,
consultaram SQLite e capturaram uma tela Xvfb privada cada. A interrupção
RPC envia SIGKILL ao ambiente convidado via `runsc kill --all`, preservando
o processo responsável pela limpeza. Matar só o launcher deixou auxiliares
ativos no primeiro ensaio. Cada sandbox recebe um diretório de estado temporário.

O ensaio de compatibilidade usa `--ignore-cgroups`: não configura limites nem
mede picos do grupo. CPU e RSS vistos pelo convidado não permitem comparar
custos totais.

## Medição de recursos (2026-12-20)

`e2e/pi-lab/measure.mjs` mede o cgroup v2 inteiro. O kernel impede mover
processo da sessão para um cgroup irmão sem privilégio, então um wrapper curto
com `sudo` escreve o PID no cgroup e cai de volta para o UID original antes de
executar o sandbox — sem isso, o `runsc` recusa iniciar. Amostrar `/proc` do
host subconta o gVisor: processos convidados são threads dentro do sentry
(2–6 PIDs visíveis contra 59–60 do cgroup), então só os totais do cgroup valem
para a comparação.

Três backends: `bwrap`, `systrap` e a referência `runc` via Docker com a
política do Compose (`--read-only`, `--cap-drop ALL`, `--network none`,
`no-new-privileges`, `--user 10001:10001`, `--tmpfs /tmp:rw,exec`). A imagem
`exodus-r2-ref` é Arch Linux com MariaDB 13.1.2 e as mesmas ferramentas da
carga; a receita fixa o digest da imagem base e um snapshot do Arch Linux
Archive (2026-12-20), com versões registradas (bash 5.3.20, gcc 16.2.1, sqlite
3.55.0, glibc 2.44, mariadb 13.1.2). O Docker usa o driver systemd, então o
cgroup pai é `exodus-r2.slice`; o contêiner aguarda a leitura do escopo antes
de sair, e o script exige `--runtime=runc`, o runtime efetivo `runc` e todas
as métricas do cgroup. O tempo do `runc` inclui o cliente Docker e a criação
do contêiner; CPU, memória e tarefas vêm apenas do escopo do contêiner. Mesmo
CachyOS x86-64, Node 26.15, cinco rodadas alternadas por backend, carga
sintética sem provedor e sem checkout do Exodus, em máquina de uso interativo
(carga de fundo variável). Medianas com faixa entre parênteses:

| Carga | Backend | Tempo (ms) | CPU do grupo (ms) | Pico de memória (MiB) | Pico de tarefas |
|---|---|---:|---:|---:|---:|
| C++, SQLite, Xvfb, scrot | Bubblewrap | 221 (169–226) | 164 (128–184) | 20 (19–20) | 6 (6–6) |
| C++, SQLite, Xvfb, scrot | gVisor systrap | 333 (323–387) | 510 (497–594) | 53 (51–55) | 60 (60–61) |
| C++, SQLite, Xvfb, scrot | runc (Docker) | 378 (366–397) | 257 (221–274) | 19 (18–19) | 6 (6–6) |
| MariaDB init + consulta | Bubblewrap | 716 (578–1049) | 588 (435–901) | 305 (305–307) | 20 (20–20) |
| MariaDB init + consulta | gVisor systrap | 1456 (1209–1646) | 2055 (1781–2359) | 315 (312–317) | 79 (73–80) |
| MariaDB init + consulta | runc (Docker) | 1045 (801–1527) | 842 (596–1315) | 306 (305–307) | 22 (17–30) |

Leitura: na carga curta o `bwrap` foi o mais leve; o `runc` pagou ~1,7× o
tempo e ~1,6× a CPU do `bwrap` pela inicialização do contêiner, com a mesma
memória; o `systrap` levou ~1,5× o tempo e ~3,1× a CPU do `bwrap`, com ~2,7×
a memória. Com MariaDB, o `systrap` levou ~2× o tempo, ~3,5× a CPU do `bwrap`
e memória semelhante (~315 MiB contra ~305 MiB); o `runc` ficou em ~1,5× o
tempo e ~1,4× a CPU, com a mesma memória (~306 MiB). As faixas se sobrepõem em
parte por causa da carga de fundo variável da máquina; o `runc` também tem o
custo do daemon Docker, ausente nos outros dois. O número de tarefas inclui as
threads do sentry no gVisor; no Docker, 17–30 tarefas refletem a variação de
threads do MariaDB entre rodadas. São cinco rodadas em uma máquina; não
substituem medição com o worker real, checkout do Exodus, AOT e dois workers.
O gVisor pode expor métricas mais finas via `runsc metric-server`, ainda não
coletadas.

O teste `sandbox.test.mjs` aceita `LAB_DB_ROOT` (raiz do pacote MariaDB
extraído, montada em `/opt/db`): com a variável, cada sessão inicializa o
MariaDB e consulta a versão. Passou nos dez testes de compatibilidade nos dois
backends. `measure.test.mjs` cobre a ausência de Docker, o encerramento por
sinal do cliente e os limites de espera na inspeção e na limpeza do coletor
`runc`.

```bash
docker build -q -t exodus-r2-ref - <<'EOF'
FROM archlinux:latest@sha256:41533ff3bb032b592d715e3b9cb77853bb2135778af096eb618cec6e80eac08c
RUN printf 'Server = https://archive.archlinux.org/repos/2026/12/20/$repo/os/$arch\n' > /etc/pacman.d/mirrorlist.pinned \
    && sed -i 's|/etc/pacman.d/mirrorlist|/etc/pacman.d/mirrorlist.pinned|' /etc/pacman.conf \
    && pacman -Syu --noconfirm --needed bash gcc sqlite \
      xorg-server-xvfb xorg-xdpyinfo scrot mariadb && pacman -Scc --noconfirm
EOF
sudo bash deploy/setup-ci-cgroup.sh /sys/fs/cgroup/exodus-r2
sudo chown -R "$(id -u):$(id -g)" /sys/fs/cgroup/exodus-r2
LAB_ROUNDS=5 LAB_CGROUP_ROOT=/sys/fs/cgroup/exodus-r2 RUNSC_BIN="$LAB/runsc" \
  node e2e/pi-lab/measure.mjs
LAB_DB=1 LAB_ROUNDS=5 LAB_DB_ROOT="$LAB/db/usr" LAB_CGROUP_ROOT=/sys/fs/cgroup/exodus-r2 \
  RUNSC_BIN="$LAB/runsc" node e2e/pi-lab/measure.mjs
sudo rmdir /sys/fs/cgroup/exodus-r2   # após esvaziar
```

Variáveis: `LAB_BACKENDS` (padrão `bwrap,systrap,runc`), `LAB_ROUNDS`
(padrão 3), `LAB_DB=1` para a carga com MariaDB e `RUNSC_BIN` para o binário
verificado do gVisor.

## Comparação a executar

Usar o mesmo checkout descartável, toolchain, respostas simuladas, banco
temporário e carga de dois workers. Registrar versões, arquitetura, tempo
até o primeiro evento, CPU, pico de memória do cgroup, PIDs e duração de
compilação, testes e renderização. Medir o grupo completo, incluindo o custo
do processo de sandbox. Repetir em ordem alternada.

1. Referência: `runc` com as políticas atuais e o Bubblewrap na CI.
2. Candidato: `runsc` com plataforma explicitamente `systrap`, em ambiente
   descartável. Verificar os requisitos do host antes de testar. Evitar
   alterações no runtime padrão. Excluir modos KVM e qualquer opção que
   dependa de virtualização aninhada.
3. Para ambos, usar dados sintéticos e verificar a separação de checkouts,
   bancos, displays e credenciais. Confirmar que apenas os destinos necessários
   estão acessíveis e que o encerramento por perda de lease remove descendentes.
4. Testar Bolt AOT, SQLite, QuickJS/WASM, build C++, MariaDB e Xvfb. Registrar
   regressões e incompatibilidades, inclusive fallback silencioso para bytecode.

Manter o runtime atual até comprovar que a alternativa cumpre os requisitos
de isolamento e cabe no orçamento de recursos. Uma falha em modo restrito
deve bloquear a tarefa e preservar o diagnóstico. Nunca ampliar permissões
automaticamente para concluir o teste.
