//! Internal capability probe for the self-contained CI sandbox.
//!
//! The probe answers one question: can this process launch the Landlock, seccomp
//! and unique-identity confinement on the running kernel? It only reads state
//! and creates (then drops) an unenforced Landlock ruleset; it never restricts
//! the calling thread and never executes anything. Nothing calls it yet.
//!
//! Landlock reference: https://docs.kernel.org/userspace-api/landlock.html
//! Crate reference: https://docs.rs/landlock/0.4.8/landlock/

use std::fs;
use std::os::fd::OwnedFd;

use landlock::{Access, AccessFs, BitFlags, CompatLevel, Compatible, Ruleset, RulesetAttr};

/// Minimum Landlock ABI for CI: Linux 6.7 adds filesystem truncation, which is
/// required so that `truncate(2)`, `ftruncate(2)` and `O_TRUNC` are restricted.
/// Network restrictions of ABI 4 are not relied upon; seccomp denies networking.
pub const REQUIRED_LANDLOCK_ABI: u32 = 4;

/// What a launch needs from the host before any untrusted code may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Requirements {
    /// Minimum Landlock ABI version.
    pub min_landlock_abi: u32,
    /// The launcher must be able to switch to a fresh non-root UID/GID and
    /// signal it afterwards.
    pub identity_drop: bool,
}

/// Requirements of the CI sandbox. There is deliberately no way to lower them.
pub const CI_REQUIREMENTS: Requirements = Requirements {
    min_landlock_abi: REQUIRED_LANDLOCK_ABI,
    identity_drop: true,
};

/// Privileges of the probing process, read from `/proc/self/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Privileges {
    pub euid: u32,
    pub egid: u32,
    pub can_setgid: bool,
    pub can_setuid: bool,
    pub can_signal_other_users: bool,
}

/// Kernel and privilege facts of the running host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxCapabilities {
    /// Landlock ABI version, `None` when the kernel does not implement it.
    pub landlock_abi: Option<u32>,
    /// The kernel accepted a ruleset that handles every required access right.
    pub ruleset_accepted: bool,
    /// The kernel supports seccomp filters.
    pub seccomp_filters: bool,
    /// Privileges of this process; `None` when `/proc/self/status` is
    /// unreadable or malformed.
    pub privileges: Option<Privileges>,
}

/// Every filesystem access right of Landlock ABI 4. Handling all of them makes
/// the ruleset a complete allowlist for open, read, write, execute, list,
/// create, remove, link, rename and truncate.
pub fn required_fs_access() -> BitFlags<AccessFs> {
    AccessFs::from_all(landlock::ABI::V4)
}

impl SandboxCapabilities {
    /// Collects the capabilities of the running host. Never fails and never
    /// restricts the caller; anything unreadable is reported as unavailable.
    pub fn probe() -> Self {
        Self {
            landlock_abi: landlock_abi(),
            ruleset_accepted: ruleset_accepted(),
            seccomp_filters: unsafe { libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) != -1 },
            privileges: read_privileges(),
        }
    }

    /// Returns the reasons this host cannot run the sandbox, or an empty list
    /// when it can. Every missing fact is a reason: the probe fails closed.
    pub fn shortfalls(&self, requirements: Requirements) -> Vec<String> {
        let mut reasons = Vec::new();
        match self.landlock_abi {
            Some(abi) if abi >= requirements.min_landlock_abi => {}
            Some(abi) => reasons.push(format!(
                "Landlock ABI {abi} is below the required {}",
                requirements.min_landlock_abi
            )),
            None => reasons.push("Landlock is not available in the running kernel".to_string()),
        }
        if !self.ruleset_accepted {
            reasons.push(
                "the kernel rejected a Landlock ruleset handling the required access rights"
                    .to_string(),
            );
        }
        if !self.seccomp_filters {
            reasons.push("seccomp filters are not available".to_string());
        }
        if requirements.identity_drop {
            match self.privileges {
                None => reasons.push(
                    "process privileges are unknown (/proc/self/status is unreadable or malformed)"
                        .into(),
                ),
                Some(p) => {
                    if !p.can_setuid || !p.can_setgid {
                        reasons.push(
                            "missing CAP_SETUID or CAP_SETGID to switch to a run identity"
                                .to_string(),
                        );
                    }
                    if !p.can_signal_other_users {
                        reasons.push("missing CAP_KILL to terminate run processes".to_string());
                    }
                }
            }
        }
        reasons
    }

    /// Fails closed when any requirement is unmet.
    pub fn require(&self, requirements: Requirements) -> Result<(), Vec<String>> {
        let reasons = self.shortfalls(requirements);
        if reasons.is_empty() {
            Ok(())
        } else {
            Err(reasons)
        }
    }
}

fn landlock_abi() -> Option<u32> {
    // `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)` returns
    // the ABI version of the running kernel; the crate keeps its own probe
    // private, so the probe issues the documented read-only call directly.
    // Value of LANDLOCK_CREATE_RULESET_VERSION from the kernel UAPI
    // (`include/uapi/linux/landlock.h`).
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    u32::try_from(version).ok()
}

fn ruleset_accepted() -> bool {
    fn create() -> Result<OwnedFd, landlock::RulesetError> {
        let ruleset = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(required_fs_access())?
            .create()?;
        Ok(Option::<OwnedFd>::from(ruleset).expect("a created ruleset always owns a descriptor"))
    }
    // Only creates the descriptor and drops it: nothing is enforced here.
    create().is_ok()
}

fn read_privileges() -> Option<Privileges> {
    parse_privileges(&fs::read_to_string("/proc/self/status").ok()?)
}

/// Parses `/proc/<pid>/status`. `Uid:` and `Gid:` are decimal and list the
/// real, effective, saved and filesystem IDs; the effective ID is the second
/// field. `CapEff:` is printed by the kernel in hexadecimal. A missing or
/// malformed field yields `None`, so the caller fails closed.
fn parse_privileges(status: &str) -> Option<Privileges> {
    // Bits from the kernel UAPI (`include/uapi/linux/capability.h`).
    const CAP_KILL: u32 = 5;
    const CAP_SETGID: u32 = 6;
    const CAP_SETUID: u32 = 7;
    // The kernel writes `<key>:\t<value>`; the value never starts with
    // anything but a single tab.
    let field = |prefix: &str| -> Option<&str> {
        let rest = status.lines().find_map(|line| line.strip_prefix(prefix))?;
        rest.strip_prefix('\t')
    };
    // `<key>:\t<real>\t<effective>\t<saved>\t<filesystem>`: four tab-separated
    // decimal fields, each of which must parse.
    let ids = |prefix: &str| -> Option<u32> {
        let mut fields = field(prefix)?.split('\t');
        let mut ids = [0u64; 4];
        for slot in &mut ids {
            *slot = fields.next()?.parse().ok()?;
        }
        if fields.next().is_some() {
            return None;
        }
        u32::try_from(ids[1]).ok()
    };
    let effective = u64::from_str_radix(field("CapEff:")?.trim_end(), 16).ok()?;
    Some(Privileges {
        euid: ids("Uid:")?,
        egid: ids("Gid:")?,
        can_setgid: effective & (1 << CAP_SETGID) != 0,
        can_setuid: effective & (1 << CAP_SETUID) != 0,
        can_signal_other_users: effective & (1 << CAP_KILL) != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fully_capable(abi: u32) -> SandboxCapabilities {
        SandboxCapabilities {
            landlock_abi: Some(abi),
            ruleset_accepted: true,
            seccomp_filters: true,
            privileges: Some(Privileges {
                euid: 0,
                egid: 0,
                can_setuid: true,
                can_setgid: true,
                can_signal_other_users: true,
            }),
        }
    }

    #[test]
    fn required_access_covers_every_abi_four_right() {
        let access = required_fs_access();
        for right in [
            AccessFs::Execute,
            AccessFs::WriteFile,
            AccessFs::ReadFile,
            AccessFs::ReadDir,
            AccessFs::RemoveDir,
            AccessFs::RemoveFile,
            AccessFs::MakeChar,
            AccessFs::MakeDir,
            AccessFs::MakeReg,
            AccessFs::MakeSock,
            AccessFs::MakeFifo,
            AccessFs::MakeBlock,
            AccessFs::MakeSym,
            AccessFs::Refer,
            AccessFs::Truncate,
        ] {
            assert!(access.contains(right), "{right:?} must be handled");
        }
        assert!(!access.contains(AccessFs::IoctlDev));
        assert!(!access.contains(AccessFs::ResolveUnix));
    }

    #[test]
    fn accepts_a_host_that_meets_every_requirement() {
        assert_eq!(
            fully_capable(REQUIRED_LANDLOCK_ABI).require(CI_REQUIREMENTS),
            Ok(())
        );
    }

    #[test]
    fn rejects_an_abi_below_the_minimum() {
        let reasons = fully_capable(REQUIRED_LANDLOCK_ABI - 1).shortfalls(CI_REQUIREMENTS);
        assert_eq!(
            reasons,
            vec!["Landlock ABI 3 is below the required 4".to_string()]
        );
    }

    #[test]
    fn rejects_a_kernel_without_landlock() {
        let mut caps = fully_capable(REQUIRED_LANDLOCK_ABI);
        caps.landlock_abi = None;
        assert!(caps.require(CI_REQUIREMENTS).is_err());
    }

    #[test]
    fn rejects_a_kernel_that_refuses_the_required_ruleset() {
        let mut caps = fully_capable(REQUIRED_LANDLOCK_ABI);
        caps.ruleset_accepted = false;
        assert!(caps.require(CI_REQUIREMENTS).is_err());
    }

    #[test]
    fn rejects_a_host_without_seccomp() {
        let mut caps = fully_capable(REQUIRED_LANDLOCK_ABI);
        caps.seccomp_filters = false;
        assert!(caps.require(CI_REQUIREMENTS).is_err());
    }

    #[test]
    fn rejects_a_host_without_identity_privileges() {
        for privileges in [
            None,
            Some(Privileges {
                euid: 0,
                egid: 0,
                can_setuid: false,
                can_setgid: true,
                can_signal_other_users: true,
            }),
            Some(Privileges {
                euid: 0,
                egid: 0,
                can_setuid: true,
                can_setgid: false,
                can_signal_other_users: true,
            }),
            Some(Privileges {
                euid: 0,
                egid: 0,
                can_setuid: true,
                can_setgid: true,
                can_signal_other_users: false,
            }),
        ] {
            let caps = SandboxCapabilities {
                privileges,
                ..fully_capable(REQUIRED_LANDLOCK_ABI)
            };
            assert!(caps.require(CI_REQUIREMENTS).is_err(), "{privileges:?}");
        }
    }

    /// Exact kernel layout of a root status, with tab separators.
    const ROOT_STATUS: &str =
        "Name:\tbash\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\t000001ffffffffff\n";

    #[test]
    fn parses_the_kernel_format_of_a_root_status() {
        let privileges = parse_privileges(ROOT_STATUS).expect("root status parses");
        assert_eq!(privileges.euid, 0);
        assert_eq!(privileges.egid, 0);
        assert!(privileges.can_setuid);
        assert!(privileges.can_setgid);
        assert!(privileges.can_signal_other_users);
    }

    #[test]
    fn parses_an_all_zero_capability_set_as_unprivileged() {
        let privileges = parse_privileges(
            "Uid:\t1000\t1001\t1000\t1000\nGid:\t100\t101\t100\t100\nCapEff:\t0000000000000000\n",
        )
        .expect("status parses");
        assert_eq!(privileges.euid, 1001);
        assert_eq!(privileges.egid, 101);
        assert!(!privileges.can_setuid);
        assert!(!privileges.can_setgid);
        assert!(!privileges.can_signal_other_users);
    }

    /// Hexadecimal digits that are also decimal digits must be read in base
    /// 16: 0x202 (CAP_DAC_OVERRIDE, CAP_LINUX_IMMUTABLE) has no CAP_SETUID,
    /// CAP_SETGID or CAP_KILL.
    #[test]
    fn reads_capabilities_in_hexadecimal_not_decimal() {
        let privileges =
            parse_privileges("Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\t0000000000000202\n")
                .expect("status parses");
        assert!(!privileges.can_setuid);
        assert!(!privileges.can_setgid);
        assert!(!privileges.can_signal_other_users);
        // The same bits with CAP_SETGID (bit 6), CAP_SETUID (bit 7) and
        // CAP_KILL (bit 5) set: 0x2e4.
        let privileges =
            parse_privileges("Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\t00000000000002e4\n")
                .expect("status parses");
        assert!(
            privileges.can_setuid && privileges.can_setgid && privileges.can_signal_other_users
        );
    }

    /// A missing or malformed field fails closed instead of guessing.
    #[test]
    fn malformed_or_missing_privilege_fields_fail_closed() {
        for status in [
            "",
            "Name:\tbash\n",
            "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\n",
            "Uid:\t0\t0\t0\t0\nCapEff:\t000001ffffffffff\n",
            "CapEff:\t000001ffffffffff\nGid:\t0\t0\t0\t0\n",
            "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\t\n",
            "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\tnot-a-number\n",
            "Uid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\tzzzzzzzzzzzzzzzz\n",
            "Uid:\t\t0\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\t0000000000000000\n",
            "Uid:\t0\t4294967296\t0\t0\nGid:\t0\t0\t0\t0\nCapEff:\t0000000000000000\n",
            "Uid:\t0\t0\t0\t0\nGid:\t0\tx\t0\t0\nCapEff:\t0000000000000000\n",
        ] {
            assert!(parse_privileges(status).is_none(), "accepted {status:?}");
        }
        let caps = SandboxCapabilities {
            privileges: None,
            ..fully_capable(REQUIRED_LANDLOCK_ABI)
        };
        let reasons = caps.shortfalls(CI_REQUIREMENTS);
        assert_eq!(
            reasons,
            vec![
                "process privileges are unknown (/proc/self/status is unreadable or malformed)"
                    .to_string()
            ]
        );
    }

    #[test]
    fn kernel_facts_are_consistent_on_the_running_host() {
        let caps = SandboxCapabilities::probe();
        let kernel_ok = caps
            .landlock_abi
            .is_some_and(|abi| abi >= REQUIRED_LANDLOCK_ABI)
            && caps.ruleset_accepted
            && caps.seccomp_filters;
        // Without the identity requirement only kernel facts matter, so the
        // verdict must match them exactly.
        let policy_only = Requirements {
            identity_drop: false,
            ..CI_REQUIREMENTS
        };
        assert_eq!(caps.shortfalls(policy_only).is_empty(), kernel_ok);
        if kernel_ok {
            let remaining: Vec<String> = caps
                .shortfalls(CI_REQUIREMENTS)
                .into_iter()
                .filter(|r| !r.contains("CAP_"))
                .collect();
            assert!(remaining.is_empty(), "{remaining:?}");
        }
    }
}
