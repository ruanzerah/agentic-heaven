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

O ensaio usa `--ignore-cgroups`: não configura limites nem mede picos do grupo.
CPU e RSS vistos pelo convidado não permitem comparar custos totais.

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
