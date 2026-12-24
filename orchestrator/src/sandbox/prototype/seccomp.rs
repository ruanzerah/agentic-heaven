//! Additive seccomp allowlist for CI processes.
//!
//! Reference: https://docs.kernel.org/userspace-api/seccomp_filter.html
//!
//! The filter is a default-deny allowlist: every syscall the CI toolchain does
//! not need returns `EPERM`, including every socket, namespace, mount, ptrace,
//! `io_uring`, `perf` and `bpf` entry. A syscall made through another CPU ABI
//! kills the process. The filter is installed after `PR_SET_NO_NEW_PRIVS`, is
//! inherited by every descendant and never uses `SECCOMP_RET_TRACE`.
//!
//! Test-only prototype code; not compiled into production builds.

/// Action the filter takes for one syscall invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Decision {
    Allow,
    /// The syscall returns `EPERM` without running.
    Deny,
    /// The syscall reports `ENOSYS`, so libraries fall back to the legacy call.
    Unavailable,
    /// The calling process is killed (`SECCOMP_RET_KILL_PROCESS`).
    KillProcess,
}

/// A compiled filter, ready to hand to the kernel as a `sock_fprog`.
pub(super) struct SyscallFilter {
    instructions: Vec<libc::sock_filter>,
}

/// Filters that decide from syscall arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgumentRule {
    /// `clone` without namespace flags and with a 32-bit flags word.
    PlainClone,
    /// `mknod`/`mknodat` restricted to regular files and FIFOs; the value is
    /// the index of the `mode` argument.
    NoDeviceNodes(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Next,
    Label(usize),
}

#[derive(Debug, Clone, Copy)]
enum Instruction {
    /// Load the 32-bit word of `seccomp_data` at `offset` into the accumulator.
    Load(usize),
    /// Compare the accumulator with `k`; jump to `taken` or `skipped`.
    Compare {
        code: u32,
        k: u32,
        taken: Target,
        skipped: Target,
    },
    /// Bitwise-and the accumulator with `k`.
    And(u32),
    Return(u32),
}

const fn nr(syscall: libc::c_long) -> u32 {
    syscall as u32
}

const NR: usize = std::mem::offset_of!(libc::seccomp_data, nr);
const ARCH: usize = std::mem::offset_of!(libc::seccomp_data, arch);
const ARGS: usize = std::mem::offset_of!(libc::seccomp_data, args);

const fn arg_word(arg: usize, high: bool) -> usize {
    ARGS + arg * 8 + if high { 4 } else { 0 }
}

const BPF_ABS_WORD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
const BPF_JEQ: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
const BPF_JGE: u32 = libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K;
const BPF_JSET: u32 = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;
const BPF_AND: u32 = libc::BPF_ALU | libc::BPF_AND | libc::BPF_K;
const BPF_RET: u32 = libc::BPF_RET | libc::BPF_K;

const ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
const DENY: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
/// `clone3` cannot be argument-checked by seccomp (its flags live in a memory
/// structure), so it reports "not implemented" and libc falls back to the
/// `clone` syscall, which is checked.
const UNAVAILABLE: u32 = libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32;
const KILL_PROCESS: u32 = libc::SECCOMP_RET_KILL_PROCESS;

/// `__X32_SYSCALL_BIT`: syscall numbers of the x32 ABI set this bit.
const X32_SYSCALL_BIT: u32 = 0x4000_0000;
const S_IFMT: u32 = 0o170_000;
const S_IFIFO: u32 = 0o010_000;
/// Every `CLONE_NEW*` flag: user, mount, pid, net, uts, ipc, cgroup, time.
const CLONE_NAMESPACE_FLAGS: u32 = libc::CLONE_NEWNS as u32
    | libc::CLONE_NEWUSER as u32
    | libc::CLONE_NEWPID as u32
    | libc::CLONE_NEWNET as u32
    | libc::CLONE_NEWUTS as u32
    | libc::CLONE_NEWIPC as u32
    | libc::CLONE_NEWCGROUP as u32
    | libc::CLONE_NEWTIME as u32;

/// `AUDIT_ARCH_*` of the vetted architectures, built from the kernel UAPI
/// values (`include/uapi/linux/audit.h`): `__AUDIT_ARCH_64BIT | __AUDIT_ARCH_LE
/// | EM_<machine>`.
#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: Option<u32> = Some(0xC000_0000 | libc::EM_X86_64 as u32);
#[cfg(not(target_arch = "x86_64"))]
const AUDIT_ARCH: Option<u32> = None;

mod syscalls {
    /// Builds a syscall number table from `libc` names.
    macro_rules! table {
        ($($name:ident),* $(,)?) => {
            &[$(super::nr(libc::$name)),*]
        };
    }

    /// Syscalls allowed for every vetted architecture.
    #[cfg(any(target_arch = "x86_64", test))]
    pub(super) const COMMON: &[u32] = table![
        // Process exit, execution and waiting for children.
        SYS_exit,
        SYS_exit_group,
        SYS_execve,
        SYS_execveat,
        SYS_wait4,
        SYS_waitid,
        SYS_restart_syscall,
        // Thread and process bookkeeping (the legacy `clone` is argument-checked).
        SYS_set_tid_address,
        SYS_set_robust_list,
        SYS_get_robust_list,
        SYS_rseq,
        SYS_futex,
        SYS_gettid,
        SYS_getpid,
        SYS_getppid,
        SYS_getpgid,
        SYS_getpgrp,
        SYS_getsid,
        SYS_setsid,
        SYS_setpgid,
        // Identity queries and drops. A non-root process cannot gain anything
        // through the setters; the UID is fixed by the kernel.
        SYS_getuid,
        SYS_geteuid,
        SYS_getgid,
        SYS_getegid,
        SYS_getgroups,
        SYS_getresuid,
        SYS_getresgid,
        SYS_setuid,
        SYS_setgid,
        SYS_setreuid,
        SYS_setregid,
        SYS_setresuid,
        SYS_setresgid,
        SYS_setgroups,
        SYS_setfsuid,
        SYS_setfsgid,
        SYS_capget,
        SYS_capset,
        SYS_prctl,
        SYS_seccomp,
        SYS_landlock_create_ruleset,
        SYS_landlock_add_rule,
        SYS_landlock_restrict_self,
        SYS_personality,
        // Scheduler and priorities: only for processes of the same (unique) UID.
        SYS_sched_yield,
        SYS_sched_getaffinity,
        SYS_sched_setaffinity,
        SYS_sched_getscheduler,
        SYS_sched_setscheduler,
        SYS_sched_getparam,
        SYS_sched_setparam,
        SYS_sched_get_priority_max,
        SYS_sched_get_priority_min,
        SYS_sched_rr_get_interval,
        SYS_sched_getattr,
        SYS_sched_setattr,
        SYS_getpriority,
        SYS_setpriority,
        SYS_getrusage,
        SYS_times,
        // Clocks, timers and sleeping.
        SYS_time,
        SYS_gettimeofday,
        SYS_clock_gettime,
        SYS_clock_getres,
        SYS_nanosleep,
        SYS_clock_nanosleep,
        SYS_getcpu,
        SYS_setitimer,
        SYS_getitimer,
        SYS_alarm,
        SYS_timer_create,
        SYS_timer_settime,
        SYS_timer_gettime,
        SYS_timer_getoverrun,
        SYS_timer_delete,
        SYS_timerfd_create,
        SYS_timerfd_settime,
        SYS_timerfd_gettime,
        // Signals: delivery is permission-checked by the kernel per UID.
        SYS_kill,
        SYS_tkill,
        SYS_tgkill,
        SYS_rt_sigaction,
        SYS_rt_sigprocmask,
        SYS_rt_sigpending,
        SYS_rt_sigtimedwait,
        SYS_rt_sigqueueinfo,
        SYS_rt_tgsigqueueinfo,
        SYS_rt_sigreturn,
        SYS_pause,
        SYS_sigaltstack,
        // Memory management.
        SYS_brk,
        SYS_mmap,
        SYS_mprotect,
        SYS_munmap,
        SYS_mremap,
        SYS_madvise,
        SYS_msync,
        SYS_mincore,
        SYS_mlock,
        SYS_munlock,
        SYS_mlockall,
        SYS_munlockall,
        SYS_mlock2,
        SYS_membarrier,
        // Limits and process information.
        SYS_getrlimit,
        SYS_setrlimit,
        SYS_prlimit64,
        SYS_umask,
        SYS_uname,
        SYS_sysinfo,
        SYS_getrandom,
        // Files, directories and metadata (governed by Landlock).
        SYS_open,
        SYS_openat,
        SYS_openat2,
        SYS_close,
        SYS_close_range,
        SYS_creat,
        SYS_read,
        SYS_write,
        SYS_readv,
        SYS_writev,
        SYS_pread64,
        SYS_pwrite64,
        SYS_preadv,
        SYS_pwritev,
        SYS_preadv2,
        SYS_pwritev2,
        SYS_lseek,
        SYS_dup,
        SYS_dup2,
        SYS_dup3,
        SYS_fcntl,
        SYS_flock,
        SYS_fsync,
        SYS_fdatasync,
        SYS_sync,
        SYS_syncfs,
        SYS_sync_file_range,
        SYS_fadvise64,
        SYS_fallocate,
        SYS_truncate,
        SYS_ftruncate,
        SYS_stat,
        SYS_lstat,
        SYS_fstat,
        SYS_newfstatat,
        SYS_statx,
        SYS_statfs,
        SYS_fstatfs,
        SYS_access,
        SYS_faccessat,
        SYS_faccessat2,
        SYS_chdir,
        SYS_fchdir,
        SYS_getcwd,
        SYS_mkdir,
        SYS_mkdirat,
        SYS_rmdir,
        SYS_unlink,
        SYS_unlinkat,
        SYS_rename,
        SYS_renameat,
        SYS_renameat2,
        SYS_link,
        SYS_linkat,
        SYS_symlink,
        SYS_symlinkat,
        SYS_readlink,
        SYS_readlinkat,
        SYS_chmod,
        SYS_fchmod,
        SYS_fchmodat,
        SYS_fchmodat2,
        SYS_chown,
        SYS_fchown,
        SYS_lchown,
        SYS_fchownat,
        SYS_utime,
        SYS_utimes,
        SYS_utimensat,
        SYS_futimesat,
        SYS_getdents,
        SYS_getdents64,
        SYS_ioctl,
        SYS_copy_file_range,
        SYS_sendfile,
        SYS_splice,
        SYS_tee,
        SYS_memfd_create,
        // Pipes and readiness polling.
        SYS_pipe,
        SYS_pipe2,
        SYS_poll,
        SYS_ppoll,
        SYS_select,
        SYS_pselect6,
        SYS_epoll_create,
        SYS_epoll_create1,
        SYS_epoll_ctl,
        SYS_epoll_wait,
        SYS_epoll_pwait,
        SYS_epoll_pwait2,
        SYS_eventfd,
        SYS_eventfd2,
        SYS_signalfd,
        SYS_signalfd4,
    ];

    /// Architecture-specific additions.
    #[cfg(target_arch = "x86_64")]
    pub(super) const ARCH: &[u32] = table![
        // Thread-local storage and legacy process creation without flags.
        SYS_arch_prctl,
        SYS_set_thread_area,
        SYS_fork,
        SYS_vfork,
    ];

    #[cfg(not(target_arch = "x86_64"))]
    pub(super) const ARCH: &[u32] = &[];
}

enum Slot {
    Code(Instruction),
    Mark(usize),
}

/// Two-pass assembler for the classic BPF program.
struct Program {
    slots: Vec<Slot>,
    labels: usize,
}

impl Program {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            labels: 0,
        }
    }

    fn label(&mut self) -> usize {
        let label = self.labels;
        self.labels += 1;
        label
    }

    fn emit(&mut self, instruction: Instruction) {
        self.slots.push(Slot::Code(instruction));
    }

    fn mark(&mut self, label: usize) {
        self.slots.push(Slot::Mark(label));
    }

    fn finish(self) -> Vec<libc::sock_filter> {
        let mut position = vec![usize::MAX; self.labels];
        let mut count = 0;
        for slot in &self.slots {
            match slot {
                Slot::Code(_) => count += 1,
                Slot::Mark(label) => position[*label] = count,
            }
        }
        assert!(
            position.iter().all(|&p| p != usize::MAX),
            "every label must be marked"
        );
        assert!(count <= 4096, "seccomp accepts at most 4096 instructions");

        let mut program = Vec::with_capacity(count);
        for slot in &self.slots {
            let Slot::Code(instruction) = slot else {
                continue;
            };
            let pc = program.len();
            let offset = |target: Target| -> u8 {
                let Target::Label(label) = target else {
                    return 0;
                };
                let distance = position[label].checked_sub(pc + 1).expect("forward jump");
                u8::try_from(distance).expect("jump distance below 256")
            };
            let filter = |code: u32, jt: u8, jf: u8, k: u32| libc::sock_filter {
                code: code as u16,
                jt,
                jf,
                k,
            };
            program.push(match *instruction {
                Instruction::Load(offset) => filter(BPF_ABS_WORD, 0, 0, offset as u32),
                Instruction::And(k) => filter(BPF_AND, 0, 0, k),
                Instruction::Return(action) => filter(BPF_RET, 0, 0, action),
                Instruction::Compare {
                    code,
                    k,
                    taken,
                    skipped,
                } => filter(code, offset(taken), offset(skipped), k),
            });
        }
        program
    }
}

impl SyscallFilter {
    /// Compiles the filter for the build architecture. Fails closed on an
    /// architecture without a vetted allowlist.
    pub(super) fn for_current_architecture() -> Result<Self, String> {
        let Some(audit_arch) = AUDIT_ARCH else {
            return Err(format!(
                "no seccomp allowlist for architecture {}",
                std::env::consts::ARCH
            ));
        };
        let checked = [
            (nr(libc::SYS_clone), ArgumentRule::PlainClone),
            (nr(libc::SYS_mknod), ArgumentRule::NoDeviceNodes(1)),
            (nr(libc::SYS_mknodat), ArgumentRule::NoDeviceNodes(2)),
        ];
        let allow = {
            let mut p = Program::new();
            let kill = p.label();
            let native = p.label();
            let deny = p.label();
            let unavailable = p.label();
            let allow = p.label();
            // A syscall from another ABI (e.g. a 32-bit x86 binary) would see a
            // different number space: kill the process instead of guessing.
            p.emit(Instruction::Load(ARCH));
            p.emit(Instruction::Compare {
                code: BPF_JEQ,
                k: audit_arch,
                taken: Target::Label(native),
                skipped: Target::Label(kill),
            });
            p.mark(kill);
            p.emit(Instruction::Return(KILL_PROCESS));
            p.mark(native);
            p.emit(Instruction::Load(NR));
            p.emit(Instruction::Compare {
                code: BPF_JEQ,
                k: nr(libc::SYS_clone3),
                taken: Target::Label(unavailable),
                skipped: Target::Next,
            });
            // The x32 ABI shares this architecture number but sets the high
            // bit of every syscall number.
            p.emit(Instruction::Compare {
                code: BPF_JGE,
                k: X32_SYSCALL_BIT,
                taken: Target::Label(deny),
                skipped: Target::Next,
            });
            for &syscall in syscalls::COMMON.iter().chain(syscalls::ARCH) {
                if checked.iter().any(|(nr, _)| *nr == syscall) {
                    continue;
                }
                p.emit(Instruction::Compare {
                    code: BPF_JEQ,
                    k: syscall,
                    taken: Target::Label(allow),
                    skipped: Target::Next,
                });
            }
            let mut entries = Vec::new();
            for (syscall, rule) in checked {
                let entry = p.label();
                entries.push((entry, rule));
                p.emit(Instruction::Compare {
                    code: BPF_JEQ,
                    k: syscall,
                    taken: Target::Label(entry),
                    skipped: Target::Next,
                });
            }
            p.mark(deny);
            p.emit(Instruction::Return(DENY));
            p.mark(unavailable);
            p.emit(Instruction::Return(UNAVAILABLE));
            p.mark(allow);
            p.emit(Instruction::Return(ALLOW));
            let deny_checked = p.label();
            let allow_checked = p.label();
            for (entry, rule) in entries {
                p.mark(entry);
                match rule {
                    ArgumentRule::PlainClone => {
                        // `clone(flags, ...)`: refuse flags above 32 bits and
                        // every namespace flag.
                        p.emit(Instruction::Load(arg_word(0, true)));
                        p.emit(Instruction::Compare {
                            code: BPF_JEQ,
                            k: 0,
                            taken: Target::Next,
                            skipped: Target::Label(deny_checked),
                        });
                        p.emit(Instruction::Load(arg_word(0, false)));
                        p.emit(Instruction::Compare {
                            code: BPF_JSET,
                            k: CLONE_NAMESPACE_FLAGS,
                            taken: Target::Label(deny_checked),
                            skipped: Target::Label(allow_checked),
                        });
                    }
                    ArgumentRule::NoDeviceNodes(mode_arg) => {
                        // `mknod(at)(..., mode, dev)`: only a regular file
                        // (type bits clear) or a FIFO may be created.
                        p.emit(Instruction::Load(arg_word(mode_arg, false)));
                        p.emit(Instruction::And(S_IFMT));
                        p.emit(Instruction::Compare {
                            code: BPF_JEQ,
                            k: 0,
                            taken: Target::Label(allow_checked),
                            skipped: Target::Next,
                        });
                        p.emit(Instruction::Compare {
                            code: BPF_JEQ,
                            k: S_IFIFO,
                            taken: Target::Label(allow_checked),
                            skipped: Target::Label(deny_checked),
                        });
                    }
                }
            }
            p.mark(deny_checked);
            p.emit(Instruction::Return(DENY));
            p.mark(allow_checked);
            p.emit(Instruction::Return(ALLOW));
            p
        };
        Ok(Self {
            instructions: allow.finish(),
        })
    }

    pub(super) fn as_fprog(&self) -> libc::sock_fprog {
        libc::sock_fprog {
            len: u16::try_from(self.instructions.len())
                .expect("filter shorter than 4096 instructions"),
            filter: self.instructions.as_ptr() as *mut libc::sock_filter,
        }
    }

    #[cfg(test)]
    fn instructions(&self) -> &[libc::sock_filter] {
        &self.instructions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter() -> SyscallFilter {
        SyscallFilter::for_current_architecture().expect("x86_64 allowlist")
    }

    fn decide(filter: &SyscallFilter, nr: u32, args: &[u64; 6]) -> Decision {
        let arch = AUDIT_ARCH.expect("x86_64");
        interpret(filter.instructions(), arch, nr, args)
    }

    /// Reads 32-bit words exactly where the kernel lays out `seccomp_data`.
    fn interpret(
        instructions: &[libc::sock_filter],
        arch: u32,
        nr: u32,
        args: &[u64; 6],
    ) -> Decision {
        let data = libc::seccomp_data {
            nr: nr as libc::c_int,
            arch,
            instruction_pointer: 0,
            args: *args,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                &data as *const libc::seccomp_data as *const u8,
                std::mem::size_of::<libc::seccomp_data>(),
            )
        };
        let word = |offset: usize| -> u32 {
            let mut raw = [0u8; 4];
            raw.copy_from_slice(
                bytes
                    .get(offset..offset + 4)
                    .unwrap_or_else(|| panic!("load outside seccomp_data at byte {offset}")),
            );
            u32::from_le_bytes(raw)
        };
        let mut accumulator = 0u32;
        let mut pc = 0usize;
        for _ in 0..=instructions.len() {
            let ins = instructions[pc];
            let code = match u32::from(ins.code) {
                BPF_ABS_WORD => {
                    accumulator = word(ins.k as usize);
                    pc += 1;
                    continue;
                }
                BPF_AND => {
                    accumulator &= ins.k;
                    pc += 1;
                    continue;
                }
                BPF_RET => {
                    return match ins.k {
                        ALLOW => Decision::Allow,
                        DENY => Decision::Deny,
                        UNAVAILABLE => Decision::Unavailable,
                        KILL_PROCESS => Decision::KillProcess,
                        other => panic!("unexpected return action {other:#x}"),
                    };
                }
                BPF_JEQ => accumulator == ins.k,
                BPF_JGE => accumulator >= ins.k,
                BPF_JSET => accumulator & ins.k != 0,
                other => panic!("unexpected filter instruction {other:#x}"),
            };
            pc += 1 + if code {
                ins.jt as usize
            } else {
                ins.jf as usize
            };
            assert!(pc < instructions.len(), "jump past the end of the filter");
        }
        panic!("filter did not terminate");
    }

    const NONE: [u64; 6] = [0; 6];

    #[test]
    fn filter_compiles_for_the_build_architecture() {
        let filter = filter();
        assert!(filter.instructions().len() < 4096);
        let fprog = filter.as_fprog();
        assert_eq!(fprog.len as usize, filter.instructions().len());
        assert!(!filter.instructions().is_empty());
    }

    #[test]
    fn every_syscall_of_the_toolchain_allowlist_is_allowed() {
        let filter = filter();
        for &syscall in syscalls::COMMON.iter().chain(syscalls::ARCH) {
            assert_eq!(
                decide(&filter, syscall, &NONE),
                Decision::Allow,
                "syscall {syscall} must be allowed"
            );
        }
    }

    #[test]
    fn syscall_numbers_are_unique_in_the_allowlist() {
        let mut numbers: Vec<u32> = syscalls::COMMON
            .iter()
            .chain(syscalls::ARCH)
            .copied()
            .collect();
        numbers.extend([
            nr(libc::SYS_clone),
            nr(libc::SYS_mknod),
            nr(libc::SYS_mknodat),
        ]);
        numbers.sort_unstable();
        let before = numbers.len();
        numbers.dedup();
        assert_eq!(numbers.len(), before, "allowlist entries must not repeat");
    }

    #[test]
    fn denies_network_creation_for_every_socket_family_and_operation() {
        let filter = filter();
        for syscall in [
            libc::SYS_socket,
            libc::SYS_socketpair,
            libc::SYS_connect,
            libc::SYS_bind,
            libc::SYS_listen,
            libc::SYS_accept,
            libc::SYS_accept4,
            libc::SYS_sendto,
            libc::SYS_recvfrom,
            libc::SYS_sendmsg,
            libc::SYS_recvmsg,
            libc::SYS_sendmmsg,
            libc::SYS_recvmmsg,
            libc::SYS_shutdown,
            libc::SYS_getsockname,
            libc::SYS_getpeername,
            libc::SYS_getsockopt,
            libc::SYS_setsockopt,
        ] {
            assert_eq!(
                decide(&filter, nr(syscall), &NONE),
                Decision::Deny,
                "syscall {} must be denied",
                nr(syscall)
            );
        }
    }

    #[test]
    fn denies_process_inspection_and_kernel_introspection() {
        let filter = filter();
        for syscall in [
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_pidfd_getfd,
            libc::SYS_pidfd_open,
            libc::SYS_kcmp,
            libc::SYS_name_to_handle_at,
            libc::SYS_open_by_handle_at,
            libc::SYS_bpf,
            libc::SYS_perf_event_open,
            libc::SYS_userfaultfd,
            libc::SYS_keyctl,
            libc::SYS_add_key,
            libc::SYS_request_key,
            libc::SYS_process_madvise,
            libc::SYS_process_mrelease,
            libc::SYS_lookup_dcookie,
            libc::SYS_memfd_secret,
            libc::SYS_ioperm,
            libc::SYS_iopl,
        ] {
            assert_eq!(
                decide(&filter, nr(syscall), &NONE),
                Decision::Deny,
                "syscall {} must be denied",
                nr(syscall)
            );
        }
    }

    #[test]
    fn clone3_is_unavailable_so_libc_falls_back_to_the_checked_clone() {
        let filter = filter();
        assert_eq!(
            decide(&filter, nr(libc::SYS_clone3), &NONE),
            Decision::Unavailable
        );
        // Every namespace flag still has a syscall number the filter knows.
        assert_eq!(
            decide(&filter, nr(libc::SYS_unshare), &NONE),
            Decision::Deny
        );
    }

    #[test]
    fn seccomp_kernel_check_allows_threads_after_clone3_falls_back() {
        let filter = filter();
        let installed = unsafe {
            match libc::fork() {
                -1 => panic!("fork failed"),
                0 => {
                    let fprog = filter.as_fprog();
                    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                        || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &fprog) != 0
                    {
                        libc::_exit(2);
                    }
                    // A thread needs clone3 -> ENOSYS -> clone; a child needs fork.
                    let thread = std::thread::spawn(|| 6 * 7).join();
                    let mut status = 0;
                    let forked = libc::fork();
                    let child_ok = if forked == 0 {
                        libc::_exit(0);
                    } else {
                        libc::waitpid(forked, &mut status, 0) == forked
                            && libc::WIFEXITED(status)
                            && libc::WEXITSTATUS(status) == 0
                    };
                    let clone3 = libc::syscall(
                        libc::SYS_clone3,
                        std::ptr::null::<libc::c_void>(),
                        0 as libc::c_ulong,
                    );
                    let clone3_unavailable = clone3 == -1
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS);
                    libc::_exit(
                        if thread.ok() == Some(42) && child_ok && clone3_unavailable {
                            0
                        } else {
                            3
                        },
                    )
                }
                pid => pid,
            }
        };
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(installed, &mut status, 0) },
            installed
        );
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "child status {status}"
        );
    }

    #[test]
    fn denies_io_uring() {
        let filter = filter();
        for syscall in [
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_enter,
            libc::SYS_io_uring_register,
            // Legacy asynchronous I/O is not needed either.
            libc::SYS_io_setup,
            libc::SYS_io_destroy,
            libc::SYS_io_getevents,
            libc::SYS_io_submit,
            libc::SYS_io_cancel,
        ] {
            assert_eq!(decide(&filter, nr(syscall), &NONE), Decision::Deny);
        }
    }

    #[test]
    fn denies_namespace_mount_and_module_operations() {
        let filter = filter();
        for syscall in [
            libc::SYS_unshare,
            libc::SYS_setns,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_pivot_root,
            libc::SYS_chroot,
            libc::SYS_fsopen,
            libc::SYS_fsconfig,
            libc::SYS_fsmount,
            libc::SYS_open_tree,
            libc::SYS_move_mount,
            libc::SYS_mount_setattr,
            libc::SYS_init_module,
            libc::SYS_finit_module,
            libc::SYS_delete_module,
            libc::SYS_kexec_load,
            libc::SYS_kexec_file_load,
            libc::SYS_delete_module,
            libc::SYS_reboot,
            libc::SYS_swapon,
            libc::SYS_swapoff,
            libc::SYS_init_module,
            libc::SYS_sethostname,
            libc::SYS_setdomainname,
            libc::SYS_acct,
            libc::SYS_settimeofday,
            libc::SYS_adjtimex,
            libc::SYS_clock_settime,
            libc::SYS_clock_adjtime,
            libc::SYS_vhangup,
            libc::SYS_syslog,
            libc::SYS_sysfs,
            libc::SYS__sysctl,
            libc::SYS_uselib,
            libc::SYS_modify_ldt,
            libc::SYS_vmsplice,
        ] {
            assert_eq!(
                decide(&filter, nr(syscall), &NONE),
                Decision::Deny,
                "syscall {} must be denied",
                nr(syscall)
            );
        }
    }

    #[test]
    fn denies_system_v_and_posix_message_queue_ipc() {
        let filter = filter();
        for syscall in [
            libc::SYS_msgget,
            libc::SYS_msgsnd,
            libc::SYS_msgrcv,
            libc::SYS_msgctl,
            libc::SYS_semget,
            libc::SYS_semop,
            libc::SYS_semctl,
            libc::SYS_semtimedop,
            libc::SYS_shmget,
            libc::SYS_shmat,
            libc::SYS_shmdt,
            libc::SYS_shmctl,
            libc::SYS_mq_open,
            libc::SYS_mq_unlink,
            libc::SYS_mq_timedsend,
            libc::SYS_mq_timedreceive,
            libc::SYS_mq_notify,
            libc::SYS_mq_getsetattr,
        ] {
            assert_eq!(
                decide(&filter, nr(syscall), &NONE),
                Decision::Deny,
                "syscall {} must be denied",
                nr(syscall)
            );
        }
    }

    #[test]
    fn denies_unknown_and_unlisted_syscalls_by_default() {
        let filter = filter();
        for syscall in [
            999 as libc::c_long,
            libc::SYS_vserver,
            libc::SYS_security,
            libc::SYS_afs_syscall,
            libc::SYS_tuxcall,
            libc::SYS_putpmsg,
            libc::SYS_getpmsg,
            libc::SYS_pkey_alloc,
            libc::SYS_pkey_free,
            libc::SYS_pkey_mprotect,
            // statmount(457), listmount(458), cachestat(459) and
            // map_shadow_stack(353): unlisted x86_64 numbers.
            457,
            458,
            459,
            353,
            libc::SYS_quotactl,
            libc::SYS_quotactl_fd,
            libc::SYS_ustat,
            libc::SYS_vmsplice,
        ] {
            assert_eq!(decide(&filter, nr(syscall), &NONE), Decision::Deny);
        }
    }

    #[test]
    fn kills_a_process_that_calls_through_a_foreign_architecture() {
        let filter = filter();
        // i386, aarch64 and an unrelated value all take the kill branch.
        for arch in [0x4000_0003u32, 0xC000_00B7, 0, 0xFFFF_FFFF] {
            assert_eq!(
                interpret(filter.instructions(), arch, nr(libc::SYS_write), &NONE),
                Decision::KillProcess
            );
        }
    }

    #[test]
    fn denies_the_x32_abi() {
        let filter = filter();
        let arch = AUDIT_ARCH.unwrap();
        for syscall in [
            libc::SYS_read,
            libc::SYS_write,
            libc::SYS_execve,
            libc::SYS_socket,
        ] {
            let x32 = nr(syscall) | X32_SYSCALL_BIT;
            assert_eq!(
                interpret(filter.instructions(), arch, x32, &NONE),
                Decision::Deny
            );
        }
    }

    #[test]
    fn allows_plain_clone_but_refuses_namespace_flags() {
        let filter = filter();
        let clone = nr(libc::SYS_clone);
        let allowed = [
            0u64,
            libc::CLONE_VM as u64,
            libc::SIGCHLD as u64,
            (libc::CLONE_VM | libc::CLONE_FS | libc::CLONE_FILES | libc::SIGCHLD) as u64,
            (libc::CLONE_THREAD | libc::CLONE_SIGHAND | libc::CLONE_VM) as u64,
        ];
        for flags in allowed {
            assert_eq!(
                decide(&filter, clone, &[flags, 0, 0, 0, 0, 0]),
                Decision::Allow
            );
        }
        let refused = [
            libc::CLONE_NEWUSER as u64,
            libc::CLONE_NEWNS as u64,
            libc::CLONE_NEWPID as u64,
            libc::CLONE_NEWNET as u64,
            libc::CLONE_NEWUTS as u64,
            libc::CLONE_NEWIPC as u64,
            libc::CLONE_NEWCGROUP as u64,
            libc::CLONE_NEWTIME as u64,
            (libc::CLONE_VM | libc::CLONE_NEWUSER) as u64,
            u64::from(u32::MAX) + 1,
        ];
        for flags in refused {
            assert_eq!(
                decide(&filter, clone, &[flags, 0, 0, 0, 0, 0]),
                Decision::Deny,
                "flags {flags:#x} must be refused"
            );
        }
    }

    #[test]
    fn allows_mknod_only_for_regular_files_and_fifos() {
        let filter = filter();
        for syscall in [libc::SYS_mknod, libc::SYS_mknodat] {
            let mode_arg = if syscall == libc::SYS_mknodat { 2 } else { 1 };
            let mut args = NONE;
            args[mode_arg] = 0o644;
            assert_eq!(decide(&filter, nr(syscall), &args), Decision::Allow);
            args[mode_arg] = u64::from(libc::S_IFIFO) | 0o644;
            assert_eq!(decide(&filter, nr(syscall), &args), Decision::Allow);
            for mode in [libc::S_IFCHR, libc::S_IFBLK, libc::S_IFSOCK] {
                args[mode_arg] = u64::from(mode) | 0o666;
                assert_eq!(decide(&filter, nr(syscall), &args), Decision::Deny);
            }
            // Type bits beyond S_IFMT are ignored by the kernel, but a mode
            // with unknown type bits is still refused here.
            args[mode_arg] = 0o777_000 | 0o644;
            assert_eq!(decide(&filter, nr(syscall), &args), Decision::Deny);
        }
    }

    /// Isolated seccomp validation: the kernel must accept the compiled
    /// program, then allow a plain syscall and refuse a socket in a forked
    /// child. This does not validate the launcher or Landlock.
    #[test]
    fn kernel_accepts_the_program_and_enforces_it_in_a_child() {
        let filter = filter();
        let installed = unsafe {
            match libc::fork() {
                -1 => panic!("fork failed: {}", std::io::Error::last_os_error()),
                0 => {
                    let fprog = filter.as_fprog();
                    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                        || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &fprog) != 0
                        || libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0)
                            != libc::SECCOMP_MODE_FILTER as libc::c_int
                    {
                        libc::_exit(2);
                    }
                    // A plain syscall passes; every socket creation is refused.
                    let denied = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) == -1
                        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
                    let plain =
                        libc::getpid() > 0 && libc::write(1, b"\n".as_ptr() as *const _, 0) == 0;
                    libc::_exit(if denied && plain { 0 } else { 3 })
                }
                pid => pid,
            }
        };
        assert_ne!(installed, 2, "the kernel rejected the seccomp program");
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(installed, &mut status, 0) },
            installed
        );
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "child status {status}"
        );
    }

    #[test]
    fn program_uses_no_trace_log_or_trap_actions() {
        let filter = filter();
        let mut returns = 0;
        for instruction in filter.instructions() {
            if u32::from(instruction.code) == BPF_RET {
                returns += 1;
                // Only the three vetted actions may appear; RET_TRACE would let
                // a tracer take over, RET_LOG and RET_TRAP are never used.
                assert!(
                    [ALLOW, DENY, UNAVAILABLE, KILL_PROCESS].contains(&instruction.k),
                    "unexpected return action {:#x}",
                    instruction.k
                );
                assert_ne!(
                    instruction.k & libc::SECCOMP_RET_ACTION_FULL,
                    libc::SECCOMP_RET_TRACE
                );
            }
        }
        assert!(returns >= 5);
    }
}
