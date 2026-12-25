#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 || ( $1 != root && $1 != policy && $1 != identity ) ]]; then
    echo "usage: bash e2e/mounted-ci.sh {root|policy|identity} ORCHESTRATOR_LIB_TEST_BINARY" >&2
    exit 2
fi
mode=$1
binary=$(realpath -- "$2")
test -x "$binary"
uid=10001
caps=(--cap-drop=ALL)
if [[ $mode != policy ]]; then
    uid=0
    caps+=(--cap-add=SETUID --cap-add=SETGID --cap-add=KILL)
fi

# Build with the same image so the copied and re-executed probes use its glibc.
# No host NSS files are mounted; Debian's account database stays read-only.
image=${AH_MOUNTED_CI_IMAGE:-rust:1.100-bookworm}
container=(docker run --rm --init --pull=never --network=none --read-only
    --user "$uid:$uid" "${caps[@]}" --security-opt=no-new-privileges
    --mount "type=bind,src=$binary,dst=/mounted-test,readonly")

if [[ $mode == root ]]; then
    mounts=(--tmpfs '/tmp:rw,exec,nosuid,nodev,size=2g')
else
    root=/mounted-ci
    mount_opts="rw,nosuid,nodev,mode=0755,uid=$uid,gid=$uid"
    mounts=(
        --tmpfs "$root:$mount_opts,noexec,size=1m,nr_inodes=128"
        --tmpfs "$root/scratch:$mount_opts,noexec,size=1m,nr_inodes=128"
        --tmpfs "$root/scratch/workspace:$mount_opts,exec,size=1m,nr_inodes=256"
        --tmpfs "$root/scratch/ci-home:$mount_opts,noexec,size=2m,nr_inodes=512"
        --tmpfs "$root/scratch/tmp:$mount_opts,noexec,size=3m,nr_inodes=768"
    )
fi

log=$(mktemp)
trap 'rm -f -- "$log"' EXIT
run_tests() {
    local expected=$1
    shift
    # Variables in the script are expanded by the container's shell.
    # shellcheck disable=SC2016
    "${container[@]}" "${mounts[@]}" --env "AH_MOUNTED_CI_MODE=$mode" \
        --entrypoint /bin/sh "$image" -ec '
            id
            grep -E "^(CapEff|NoNewPrivs|Seccomp):" /proc/self/status
            if [ "$AH_MOUNTED_CI_MODE" != root ]; then
                stat -f -c "%n type=%T fragment_bytes=%S blocks=%b inodes=%c" /mounted-ci/scratch/*
                grep " /mounted-ci/scratch/" /proc/self/mountinfo
            fi
            exec /mounted-test --ignored --nocapture --test-threads=1 "$@"
        ' sh "$@" 2>&1 | tee "$log"
    # libtest exits successfully even when its filter selects no tests.
    awk -v expected="$expected" '
        /^test result:/ {
            summaries++
            if ($3 == "ok." && $4 == expected && $6 == 0 && $8 == 0) passed++
        }
        END {
            if (summaries != 1 || passed != 1) {
                printf "expected one summary with %d passed, 0 failed, 0 ignored\n", expected > "/dev/stderr"
                exit 1
            }
        }
    ' "$log"
}

if [[ $mode == root ]]; then
    run_tests 16 sandbox::prototype::tests::root_required
    run_tests 2 sandbox::prototype::identity::tests
else
    run_tests 2 --exact \
        sandbox::prototype::tests::mounted_ci::git_project_runs_twice_on_static_scratch \
        sandbox::prototype::tests::mounted_ci::existing_repository_at_the_checkout_root_runs_from_the_project_directory
fi
