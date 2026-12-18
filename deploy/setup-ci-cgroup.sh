#!/usr/bin/env bash
# Prepara no host um cgroup v2 delegado para o sandbox de CI do orchestrator.
# Rode como root (sudo) antes de subir o container; o compose monta este
# diretorio em /ci-cgroup e o orchestrator cria sub-cgroups por execucao.
set -euo pipefail

ROOT="${1:-/sys/fs/cgroup/exodus-infra-ci}"
CGROUP_FS="${CGROUP_FS:-/sys/fs/cgroup}"

if [[ "$(id -u)" -ne 0 ]]; then
  echo "rode como root: sudo $0 [caminho-do-cgroup]" >&2
  exit 1
fi

if [[ ! -f "$CGROUP_FS/cgroup.controllers" ]]; then
  echo "$CGROUP_FS nao e um cgroup v2 montado" >&2
  exit 1
fi

for controller in cpu memory pids; do
  if ! grep -qw "$controller" "$CGROUP_FS/cgroup.controllers"; then
    echo "controlador $controller indisponivel em $CGROUP_FS/cgroup.controllers" >&2
    exit 1
  fi
done

# Garante que o cgroup raiz distribua os controladores necessarios.
if [[ -w "$CGROUP_FS/cgroup.subtree_control" ]]; then
  for controller in cpu memory pids; do
    if ! grep -qw "$controller" "$CGROUP_FS/cgroup.subtree_control"; then
      echo "+$controller" > "$CGROUP_FS/cgroup.subtree_control"
    fi
  done
fi

mkdir -p "$ROOT"
# Um diretorio novo nao tem processos; habilita os controladores para os
# sub-cgroups criados pelo orchestrator.
echo "+cpu +memory +pids" > "$ROOT/cgroup.subtree_control"

# No container o orchestrator roda como root; no CI/host de dev, quando o
# script e chamado com sudo, o usuario original precisa poder criar/remover
# os sub-cgroups de cada execucao.
if [[ -n "${CI_CGROUP_OWNER:-}" ]]; then
  owner="$CI_CGROUP_OWNER"
elif [[ -n "${SUDO_UID:-}" ]]; then
  owner="$SUDO_UID:${SUDO_GID:-$(id -g "$SUDO_UID")}"
elif [[ -n "${SUDO_USER:-}" ]]; then
  owner="$(id -u "$SUDO_USER"):$(id -g "$SUDO_USER")"
else
  owner="0:0"
fi
chown "$owner" "$ROOT"
chmod 0755 "$ROOT"

echo "cgroup v2 delegado pronto: $ROOT (owner $owner)"
