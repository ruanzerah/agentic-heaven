#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 || ( $1 != policy && $1 != identity ) ]]; then
    echo "usage: bash e2e/mounted-ci.sh {policy|identity} ORCHESTRATOR_LIB_TEST_BINARY" >&2
    exit 2
fi
mode=$1
binary=$(realpath -- "$2")
test -x "$binary"
root=/mounted-ci
uid=10001
caps=(--cap-drop=ALL)
if [[ $mode == identity ]]; then
    uid=0
    caps+=(--cap-add=SETUID --cap-add=SETGID --cap-add=KILL)
fi

# Use the trusted host-built test's glibc without changing the container's Git runtime.
links=$(ldd "$binary")
binds=(--mount "type=bind,src=$binary,dst=/mounted-test,readonly")
for name in ld-linux-x86-64.so.2 libc.so.6 libm.so.6 libgcc_s.so.1; do
    path=$(awk -v name="$name" '
        $1 == name {print $3}
        $1 ~ /^\// {n = split($1, parts, "/"); if (parts[n] == name) print $1}
    ' <<< "$links")
    test -f "$path"
    binds+=(--mount "type=bind,src=$(realpath -- "$path"),dst=/test-libs/$name,readonly")
done

image=${AH_MOUNTED_CI_IMAGE:-agentic-heaven/orchestrator:local}
mount_opts="rw,nosuid,nodev,mode=0755,uid=$uid,gid=$uid"
exec docker -H unix:///run/docker.sock run --rm --pull=never --network=none --read-only \
    --user "$uid:$uid" "${caps[@]}" --security-opt=no-new-privileges \
    --tmpfs "$root:$mount_opts,noexec,size=1m,nr_inodes=128" \
    --tmpfs "$root/scratch:$mount_opts,noexec,size=1m,nr_inodes=128" \
    --tmpfs "$root/scratch/workspace:$mount_opts,exec,size=1m,nr_inodes=256" \
    --tmpfs "$root/scratch/ci-home:$mount_opts,noexec,size=2m,nr_inodes=512" \
    --tmpfs "$root/scratch/tmp:$mount_opts,noexec,size=3m,nr_inodes=768" \
    "${binds[@]}" --env "AH_MOUNTED_CI_MODE=$mode" --entrypoint /bin/sh "$image" -ec '
        id
        grep -E "^(CapEff|NoNewPrivs|Seccomp):" /proc/self/status
        stat -f -c "%n type=%T fragment_bytes=%S blocks=%b inodes=%c" /mounted-ci/scratch/*
        grep " /mounted-ci/scratch/" /proc/self/mountinfo
        exec /test-libs/ld-linux-x86-64.so.2 --library-path /test-libs /mounted-test --exact \
            sandbox::prototype::tests::mounted_ci::git_project_runs_twice_on_static_scratch \
            sandbox::prototype::tests::mounted_ci::existing_repository_at_the_checkout_root_runs_from_the_project_directory \
            --ignored --nocapture --test-threads=1
    '
