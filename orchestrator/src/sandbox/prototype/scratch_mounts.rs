//! Read-only preflight for an explicitly provisioned test scratch layout.

use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;

use super::landlock_policy::SCRATCH_PARENTS;
use super::launcher::{open_dir_component, open_dir_no_links};

#[derive(Debug, Clone, Copy)]
pub(super) struct MountLimit {
    pub bytes: u64,
    pub inodes: u64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct StaticScratch {
    pub workspace: MountLimit,
    pub home: MountLimit,
    pub tmp: MountLimit,
}

#[derive(Clone, Copy)]
struct MountFacts {
    id: u64,
    device: (u32, u32),
    whole_root: bool,
    fs_type: i64,
    fragment_size: u64,
    blocks: u64,
    inodes: u64,
    noexec: bool,
}

fn mount_identity(dir: &File) -> io::Result<libc::statx> {
    let mut stat: libc::statx = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::statx(
            dir.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_MNT_ID,
            &mut stat,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    if stat.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(io::Error::other("statx did not report a mount ID"));
    }
    Ok(stat)
}

/// A bind of a subdirectory is a mount root as far as statx is concerned,
/// but its mountinfo root (relative to its filesystem) is not `/`.
fn filesystem_root(mountinfo: &[u8], id: u64) -> bool {
    let id = id.to_string();
    mountinfo.split(|byte| *byte == b'\n').any(|line| {
        let mut fields = line.split(|byte| *byte == b' ');
        fields.next() == Some(id.as_bytes()) && fields.nth(2) == Some(b"/")
    })
}

fn observe(dir: &File, mountinfo: &[u8]) -> io::Result<MountFacts> {
    let stat = mount_identity(dir)?;
    let root_flag = libc::STATX_ATTR_MOUNT_ROOT as u64;
    let mut fs: libc::statfs64 = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs64(dir.as_raw_fd(), &mut fs) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(MountFacts {
        id: stat.stx_mnt_id,
        device: (stat.stx_dev_major, stat.stx_dev_minor),
        whole_root: stat.stx_attributes_mask & stat.stx_attributes & root_flag != 0
            && filesystem_root(mountinfo, stat.stx_mnt_id),
        fs_type: fs.f_type as i64,
        fragment_size: fs.f_frsize.try_into().unwrap_or(0),
        blocks: fs.f_blocks,
        inodes: fs.f_files,
        noexec: fs.f_flags as libc::c_ulong & libc::ST_NOEXEC != 0,
    })
}

/// Read only. The caller must keep the validated paths and mounts stable
/// while the launcher uses them. No mounting or remounting is performed.
pub(super) fn validate(root: &Path, layout: StaticScratch) -> Result<(), String> {
    let root_error = |e| format!("scratch directory {}: {e}", root.display());
    let root_dir = open_dir_no_links(root).map_err(root_error)?;
    let root_stat = mount_identity(&root_dir).map_err(root_error)?;
    let open = |name| {
        let component = CString::new(name).expect("fixed scratch names have no NUL");
        open_dir_component(root_dir.as_fd(), &component)
            .map_err(|e| format!("scratch directory {}: {e}", root.join(name).display()))
    };
    let [workspace, home, tmp] = SCRATCH_PARENTS;
    let dirs = [open(workspace)?, open(home)?, open(tmp)?];
    let mountinfo = fs::read("/proc/self/mountinfo")
        .map_err(|e| format!("cannot read scratch mount identities: {e}"))?;
    let inspect = |i: usize| {
        observe(&dirs[i], &mountinfo).map_err(|e| format!("scratch {}: {e}", SCRATCH_PARENTS[i]))
    };
    check_mounts(
        &[layout.workspace, layout.home, layout.tmp],
        &[inspect(0)?, inspect(1)?, inspect(2)?],
        root_stat.stx_mnt_id,
        (root_stat.stx_dev_major, root_stat.stx_dev_minor),
    )
}

fn check_mounts(
    limits: &[MountLimit; 3],
    mounts: &[MountFacts; 3],
    root_id: u64,
    root_device: (u32, u32),
) -> Result<(), String> {
    for (i, ((name, limit), mount)) in SCRATCH_PARENTS.iter().zip(limits).zip(mounts).enumerate() {
        let fail = |reason| Err(format!("scratch {name}: {reason}"));
        if mount.fs_type != libc::TMPFS_MAGIC as i64 {
            return fail("filesystem is not tmpfs".to_string());
        }
        if !mount.whole_root {
            return fail("must be a mount of a whole filesystem at its root".to_string());
        }
        if mount.id == root_id
            || mount.device == root_device
            || mounts[..i]
                .iter()
                .any(|other| other.id == mount.id || other.device == mount.device)
        {
            return fail(
                "mount and filesystem must be separate from other scratch paths".to_string(),
            );
        }
        let Some(bytes) = mount.fragment_size.checked_mul(mount.blocks) else {
            return fail("tmpfs byte capacity overflows".to_string());
        };
        if limit.bytes == 0 || bytes != limit.bytes {
            return fail(format!("expected {} bytes, found {bytes}", limit.bytes));
        }
        if limit.inodes == 0 || mount.inodes != limit.inodes {
            return fail(format!(
                "expected {} inodes, found {}",
                limit.inodes, mount.inodes
            ));
        }
        if i == 0 && mount.noexec {
            return fail("workspace mount has noexec set".to_string());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_support::temp_dir;
    use super::*;

    const LIMITS: [MountLimit; 3] = [
        MountLimit {
            bytes: 1 << 20,
            inodes: 256,
        },
        MountLimit {
            bytes: 2 << 20,
            inodes: 512,
        },
        MountLimit {
            bytes: 3 << 20,
            inodes: 768,
        },
    ];

    fn fixture() -> [MountFacts; 3] {
        std::array::from_fn(|i| MountFacts {
            id: 11 + i as u64,
            device: (0, 21 + i as u32),
            whole_root: true,
            fs_type: libc::TMPFS_MAGIC as i64,
            fragment_size: 4096,
            blocks: LIMITS[i].bytes / 4096,
            inodes: LIMITS[i].inodes,
            noexec: i != 0,
        })
    }

    #[test]
    fn checks_exact_tmpfs_capacity_and_workspace_exec() {
        assert!(check_mounts(&LIMITS, &fixture(), 10, (0, 20)).is_ok());
        let cases: [(MountFacts, &str); 7] = [
            (
                MountFacts {
                    fs_type: 0,
                    ..fixture()[0]
                },
                "not tmpfs",
            ),
            (
                MountFacts {
                    blocks: 257,
                    ..fixture()[0]
                },
                "bytes",
            ),
            (
                MountFacts {
                    blocks: 255,
                    ..fixture()[0]
                },
                "bytes",
            ),
            (
                MountFacts {
                    inodes: 257,
                    ..fixture()[0]
                },
                "inodes",
            ),
            (
                MountFacts {
                    inodes: 255,
                    ..fixture()[0]
                },
                "inodes",
            ),
            (
                MountFacts {
                    blocks: u64::MAX,
                    ..fixture()[0]
                },
                "capacity",
            ),
            (
                MountFacts {
                    noexec: true,
                    ..fixture()[0]
                },
                "noexec",
            ),
        ];
        for (workspace, reason) in cases {
            let mut observed = fixture();
            observed[0] = workspace;
            let error = check_mounts(&LIMITS, &observed, 10, (0, 20)).unwrap_err();
            assert!(error.contains(reason), "expected {reason}: {error}");
        }
    }

    #[test]
    fn requires_distinct_mounts_of_whole_distinct_filesystems() {
        for home in [
            MountFacts {
                id: 10,
                ..fixture()[1]
            },
            MountFacts {
                device: (0, 20),
                ..fixture()[1]
            },
            MountFacts {
                id: 11,
                ..fixture()[1]
            },
            MountFacts {
                device: (0, 21),
                ..fixture()[1]
            },
            MountFacts {
                whole_root: false,
                ..fixture()[1]
            },
        ] {
            let mut observed = fixture();
            observed[1] = home;
            let error = check_mounts(&LIMITS, &observed, 10, (0, 20)).unwrap_err();
            assert!(error.contains("ci-home"), "{error}");
        }
    }

    #[test]
    fn mountinfo_root_is_bound_to_the_descriptor_mount_id() {
        let mountinfo = b"11 10 0:21 / /scratch/a\\040b rw - tmpfs tmpfs rw\n\
                          12 10 0:22 /subdir /scratch/ci-home rw - tmpfs tmpfs rw\n\
                          13 10 0:23\n";
        assert!(filesystem_root(mountinfo, 11));
        assert!(!filesystem_root(mountinfo, 12));
        assert!(!filesystem_root(mountinfo, 13));
        assert!(!filesystem_root(mountinfo, 99));
    }

    const LAYOUT: StaticScratch = StaticScratch {
        workspace: LIMITS[0],
        home: LIMITS[1],
        tmp: LIMITS[2],
    };

    #[test]
    fn refuses_links_in_scratch_paths() {
        use std::os::unix::fs::symlink;

        let base = temp_dir("mount-links");
        for name in SCRATCH_PARENTS {
            fs::create_dir_all(base.join("real/child").join(name)).unwrap();
            fs::create_dir(base.join(name)).unwrap();
        }
        symlink(base.join("real"), base.join("alias")).unwrap();
        let error = validate(&base.join("alias/child"), LAYOUT).unwrap_err();
        assert!(
            error.starts_with("scratch directory ") && error.contains("alias/child"),
            "{error}"
        );
        fs::remove_dir(base.join("workspace")).unwrap();
        symlink(base.join("real/child/workspace"), base.join("workspace")).unwrap();
        let error = validate(&base, LAYOUT).unwrap_err();
        assert!(
            error.starts_with("scratch directory ") && error.contains("workspace"),
            "{error}"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    #[ignore = "requires pre-provisioned read-only Docker tmpfs mounts at /scratch"]
    fn read_only_static_mounts() {
        let root = Path::new("/scratch");
        match std::env::var("AH_STATIC_SCRATCH_EXPECT_ERROR") {
            Ok(reason) => {
                let error = validate(root, LAYOUT).unwrap_err();
                assert!(error.contains(&reason), "expected {reason}: {error}");
                println!("{error}");
            }
            Err(_) => validate(root, LAYOUT).unwrap(),
        }
    }
}
