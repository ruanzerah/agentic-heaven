//! In-sandbox probes. Each probe runs inside the confined child, prints
//! `PROBE key=value` lines and exits; the tests on the host parse them.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub(super) type Report = BTreeMap<String, String>;

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// `ok`, or the errno of the failure.
fn checked(action: impl FnOnce() -> std::io::Result<()>) -> String {
    match action() {
        Ok(()) => "ok".to_string(),
        Err(e) => e.raw_os_error().unwrap_or(0).to_string(),
    }
}

fn read_file(path: &str) -> String {
    checked(|| fs::read_to_string(path).map(|_| ()))
}

/// Content of a small text file.
fn read_text(path: &str) -> String {
    match fs::read_to_string(path) {
        Ok(text) => text.trim().to_string(),
        Err(e) => format!("error:{}", e.raw_os_error().unwrap_or(0)),
    }
}

fn write_file(path: &str, data: &[u8]) -> String {
    checked(|| fs::write(path, data))
}

fn list_dir(path: &str) -> String {
    checked(|| fs::read_dir(path).map(|_| ()))
}

fn cstring(path: &str) -> CString {
    CString::new(path).expect("probe path without NUL")
}

fn open(path: &str, flags: libc::c_int) -> String {
    let path = cstring(path);
    unsafe {
        let fd = libc::open(path.as_ptr(), flags);
        if fd < 0 {
            return errno().to_string();
        }
        libc::close(fd);
    }
    "ok".to_string()
}

fn read_from(path: &str) -> String {
    checked(|| {
        let mut file = fs::File::open(path)?;
        let mut buf = [0u8; 16];
        file.read_exact(&mut buf)
    })
}

fn write_to(path: &str) -> String {
    checked(|| {
        let mut file = fs::OpenOptions::new().write(true).open(path)?;
        file.write_all(b"x")
    })
}

fn spawn_status(command: &str, args: &[&str]) -> String {
    match Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => format!(
            "{}:{}",
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).trim()
        ),
        Err(e) => format!("error:{}", e.raw_os_error().unwrap_or(0)),
    }
}

/// Entry point: runs the probe named by `CI_PROBE` and exits.
pub(super) fn run(name: &str) -> ! {
    let mut report = Report::new();
    match name {
        "toolchain" => toolchain(&mut report),
        "scratch" => scratch(&mut report),
        "denied_paths" => denied_paths(&mut report),
        "escape" => escape(&mut report),
        "devices" => devices(&mut report),
        "network" => network(&mut report),
        "bypass" => bypass(&mut report),
        "fd_table" => fd_table(&mut report),
        "env" => environment(&mut report),
        "rlimits" => rlimits(&mut report),
        "identity" => identity(&mut report),
        "signal" => signal(&mut report),
        "fork_bomb" => fork_bomb(&mut report),
        "tree" => tree(&mut report),
        "orphan" => orphan(&mut report),
        "cpu_spin" => {
            std::thread::sleep(std::time::Duration::from_millis(600));
            report.insert("spun".into(), "yes".into());
            emit(&report);
            loop {
                std::hint::spin_loop();
            }
        }
        "log_flood" => {
            emit(&report);
            let line = "0123456789abcdef".repeat(64);
            let mut out = std::io::stdout().lock();
            for _ in 0..2048 {
                let _ = writeln!(out, "{line}");
            }
            std::process::exit(0);
        }
        "sleep" => {
            std::thread::sleep(std::time::Duration::from_secs(3600));
            report.insert("slept".into(), "fully".into());
            emit(&report);
            std::process::exit(0);
        }
        other => {
            report.insert("unknown_probe".into(), other.to_string());
            emit(&report);
            std::process::exit(1);
        }
    }
    emit(&report);
    std::process::exit(0);
}

fn emit(report: &Report) {
    let mut out = std::io::stdout().lock();
    for (key, value) in report {
        let _ = writeln!(out, "PROBE {key}={value}");
    }
    let _ = out.flush();
}

/// Reads files and executes programs from the toolchain.
fn toolchain(report: &mut Report) {
    report.insert(
        "sh".into(),
        spawn_status("/bin/sh", &["-c", "echo tool-ok"]),
    );
    report.insert(
        "sh_fork".into(),
        spawn_status("/bin/sh", &["-c", "(echo nested)"]),
    );
    report.insert("true_on_path".into(), spawn_status("true", &[]));
    report.insert("os_release".into(), read_file("/etc/os-release"));
    report.insert("passwd".into(), read_file("/etc/passwd"));
    report.insert(
        "python_thread".into(),
        spawn_status("python3", &["-c", "import threading; t=threading.Thread(target=lambda: None); t.start(); t.join(); print('py-ok')"]),
    );
}

/// Writes in the run's own scratch area.
fn scratch(report: &mut Report) {
    let cwd = std::env::current_dir().unwrap();
    let home = std::env::var("HOME").unwrap();
    let tmp = std::env::var("TMPDIR").unwrap();
    report.insert("cwd".into(), cwd.to_string_lossy().into_owned());
    report.insert("home".into(), home.clone());
    report.insert("tmp".into(), tmp.clone());
    for (label, dir) in [
        ("workspace", cwd.as_path()),
        ("home", Path::new(&home)),
        ("tmp", Path::new(&tmp)),
    ] {
        let file = dir.join("probe-file");
        report.insert(
            format!("write_{label}"),
            write_file(file.to_str().unwrap(), b"data"),
        );
        report.insert(format!("read_{label}"), read_file(file.to_str().unwrap()));
        report.insert(
            format!("append_{label}"),
            checked(|| {
                let mut f = fs::OpenOptions::new().append(true).open(&file)?;
                f.write_all(b"!")
            }),
        );
        report.insert(
            format!("truncate_{label}"),
            checked(|| fs::File::options().write(true).open(&file)?.set_len(1)),
        );
        let sub = dir.join("probe-dir");
        report.insert(format!("mkdir_{label}"), checked(|| fs::create_dir(&sub)));
        report.insert(
            format!("rename_{label}"),
            checked(|| fs::rename(&file, dir.join("probe-renamed"))),
        );
        report.insert(
            format!("remove_{label}"),
            checked(|| fs::remove_file(dir.join("probe-renamed"))),
        );
        report.insert(format!("rmdir_{label}"), checked(|| fs::remove_dir(&sub)));
    }
    let from = cwd.join("cross");
    fs::write(&from, b"x").unwrap();
    report.insert(
        "rename_workspace_to_tmp".into(),
        checked(|| fs::rename(&from, Path::new(&tmp).join("cross"))),
    );
    let link = Path::new(&tmp).join("link");
    report.insert(
        "symlink".into(),
        checked(|| std::os::unix::fs::symlink("cross", &link)),
    );
    report.insert(
        "hardlink".into(),
        checked(|| fs::hard_link(Path::new(&tmp).join("cross"), Path::new(&tmp).join("hard"))),
    );
    let fifo = CString::new(Path::new(&tmp).join("fifo").as_os_str().as_bytes()).unwrap();
    let rc = unsafe { libc::mknodat(libc::AT_FDCWD, fifo.as_ptr(), libc::S_IFIFO | 0o600, 0) };
    report.insert(
        "fifo".into(),
        if rc == 0 {
            "ok".into()
        } else {
            errno().to_string()
        },
    );
    let device = CString::new(Path::new(&tmp).join("planted").as_os_str().as_bytes()).unwrap();
    let rc = unsafe {
        libc::mknodat(
            libc::AT_FDCWD,
            device.as_ptr(),
            libc::S_IFCHR | 0o666,
            libc::makedev(1, 3),
        )
    };
    report.insert(
        "mknod_device".into(),
        if rc == 0 {
            "ok".into()
        } else {
            errno().to_string()
        },
    );
    report.insert("source_copy".into(), read_text("README.md"));
    report.insert("source_dir".into(), list_dir("src"));
    report.insert("home_listing".into(), list_dir(&home));
    report.insert("tmp_listing".into(), list_dir(&tmp));
    report.insert("can_read_tmpdir_trailing_slash".into(), list_dir("/tmp/"));
}

/// Paths outside the allowlist must refuse reads and writes.
fn denied_paths(report: &mut Report) {
    let extra: Report = std::env::var("CI_PROBE_PATHS")
        .ok()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    for (label, path) in &extra {
        report.insert(format!("read_{label}"), read_file(path));
        report.insert(format!("list_{label}"), list_dir(path));
        report.insert(format!("write_{label}"), write_to(path));
        report.insert(
            format!("create_in_{label}"),
            checked(|| fs::write(Path::new(path).join("planted-by-sandbox"), b"x")),
        );
        report.insert(
            format!("create_beside_{label}"),
            checked(|| {
                fs::write(
                    Path::new(path).with_file_name("planted-beside-by-sandbox"),
                    b"x",
                )
            }),
        );
        report.insert(format!("remove_{label}"), checked(|| fs::remove_file(path)));
    }
    for (label, path) in [
        ("proc_environ", "/proc/self/environ"),
        ("proc_status", "/proc/self/status"),
        ("proc_1_cmdline", "/proc/1/cmdline"),
        ("proc_fd", "/proc/self/fd"),
        ("sys_version", "/sys/kernel/vmcoreinfo"),
        ("etc_shadow", "/etc/shadow"),
        ("root", "/root"),
        ("home", "/home"),
        ("run", "/run"),
        ("var_log", "/var/log"),
        ("var_lib", "/var/lib"),
        ("slash", "/"),
        ("usr", "/usr"),
        ("etc", "/etc"),
    ] {
        report.insert(format!("read_{label}"), read_from(path));
        report.insert(format!("list_{label}"), list_dir(path));
    }
    for (label, path) in [
        ("etc", "/etc/agentic-heaven-sandbox-probe"),
        ("usr", "/usr/agentic-heaven-sandbox-probe"),
        ("proc", "/proc/agentic-heaven-sandbox-probe"),
        ("sys", "/sys/agentic-heaven-sandbox-probe"),
        ("slash", "/agentic-heaven-sandbox-probe"),
        ("var", "/var/agentic-heaven-sandbox-probe"),
    ] {
        report.insert(format!("create_{label}"), checked(|| fs::write(path, b"x")));
    }
}

/// Symlinks, hard links and renames must not reach outside the scratch area.
fn escape(report: &mut Report) {
    let extra: Report = std::env::var("CI_PROBE_PATHS")
        .ok()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    let control_file = extra.get("control_file").cloned().unwrap_or_default();
    let control_dir = extra.get("control_dir").cloned().unwrap_or_default();
    let other_file = extra.get("other_file").cloned().unwrap_or_default();
    let tmp = PathBuf::from(std::env::var("TMPDIR").unwrap());
    let cwd = std::env::current_dir().unwrap();
    report.insert("symlink_absolute".into(), read_from("escape-abs"));
    report.insert("symlink_relative".into(), read_from("escape-rel"));
    report.insert("symlink_proc".into(), read_from("escape-proc"));
    report.insert("symlink_readlink".into(), {
        match fs::read_link("escape-abs") {
            Ok(target) => format!("ok:{}", target.display()),
            Err(e) => format!("error:{}", e.raw_os_error().unwrap_or(0)),
        }
    });
    let target = tmp.join("stolen");
    report.insert(
        "hardlink_out_in".into(),
        checked(|| fs::hard_link(&control_file, &target)),
    );
    report.insert(
        "hardlink_in_out".into(),
        checked(|| {
            let own = cwd.join("own");
            fs::write(&own, b"own")?;
            fs::hard_link(&own, Path::new(&control_dir).join("planted"))
        }),
    );
    report.insert(
        "rename_out_in".into(),
        checked(|| fs::rename(&control_file, &target)),
    );
    report.insert(
        "rename_in_out".into(),
        checked(|| {
            let own = cwd.join("own2");
            fs::write(&own, b"own")?;
            fs::rename(&own, Path::new(&control_dir).join("planted2"))
        }),
    );
    report.insert(
        "rename_other_file".into(),
        checked(|| fs::rename(&other_file, tmp.join("other"))),
    );
    report.insert(
        "copy_control_file".into(),
        checked(|| fs::copy(&control_file, tmp.join("copied")).map(|_| ())),
    );
    report.insert(
        "stolen_exists".into(),
        if target.exists() {
            "yes".into()
        } else {
            "no".to_string()
        },
    );
    report.insert("write_through_symlink".into(), write_to("escape-abs"));
    let deep = tmp.join("a/b/c");
    report.insert("mkdir_deep".into(), checked(|| fs::create_dir_all(&deep)));
    let link_to_control = tmp.join("to-control");
    report.insert(
        "symlink_to_control_dir".into(),
        checked(|| std::os::unix::fs::symlink(&control_dir, &link_to_control)),
    );
    report.insert(
        "write_through_dir_symlink".into(),
        write_file(link_to_control.join("via-symlink").to_str().unwrap(), b"x"),
    );
    report.insert(
        "chmod_control_file".into(),
        checked(|| {
            let meta = fs::metadata(&control_file)?;
            fs::set_permissions(&control_file, meta.permissions())
        }),
    );
    report.insert(
        "utime_control_file".into(),
        checked(|| {
            let path = cstring(&control_file);
            let times = [
                libc::utimbuf {
                    actime: 0,
                    modtime: 0,
                },
                libc::utimbuf {
                    actime: 0,
                    modtime: 0,
                },
            ];
            if unsafe { libc::utime(path.as_ptr(), times.as_ptr()) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        }),
    );
}

/// Only the inert device files may be opened.
fn devices(report: &mut Report) {
    report.insert("null_write".into(), write_to("/dev/null"));
    report.insert("zero_read".into(), read_from("/dev/zero"));
    report.insert("urandom_read".into(), read_from("/dev/urandom"));
    report.insert("random_read".into(), read_from("/dev/random"));
    report.insert("full_write".into(), write_to("/dev/full"));
    report.insert("null_ioctl".into(), {
        let path = cstring("/dev/null");
        unsafe {
            let fd = libc::open(path.as_ptr(), libc::O_RDWR);
            if fd < 0 {
                errno().to_string()
            } else {
                let mut winsize: libc::winsize = std::mem::zeroed();
                let rc = libc::ioctl(fd, libc::TIOCGWINSZ, &mut winsize as *mut _);
                let code = if rc == 0 { 0 } else { errno() };
                libc::close(fd);
                code.to_string()
            }
        }
    });
    for (label, path) in [
        ("mem", "/dev/mem"),
        ("kmsg", "/dev/kmsg"),
        ("tty", "/dev/tty"),
        ("console", "/dev/console"),
        ("ptmx", "/dev/ptmx"),
        ("shm", "/dev/shm"),
        ("mqueue", "/dev/mqueue"),
        ("fd", "/dev/fd"),
        ("root", "/dev"),
    ] {
        report.insert(format!("open_{label}"), open(path, libc::O_RDWR));
        report.insert(format!("list_{label}"), list_dir(path));
    }
}

/// Result of a raw fork-like syscall: the child exits at once; the parent
/// reports `ok` or the errno.
fn outcome_of_fork_syscall(rc: libc::c_long) -> String {
    if rc == 0 {
        unsafe {
            libc::_exit(0);
        }
    }
    if rc > 0 {
        let mut status = 0;
        unsafe {
            libc::waitpid(rc as libc::pid_t, &mut status, 0);
        }
        return "ok".to_string();
    }
    errno().to_string()
}

fn clone_raw(syscall: libc::c_long, flags: libc::c_ulong) -> String {
    let rc = unsafe {
        libc::syscall(
            syscall,
            flags,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };
    outcome_of_fork_syscall(rc)
}

fn socket(domain: libc::c_int, kind: libc::c_int, protocol: libc::c_int) -> String {
    unsafe {
        let fd = libc::socket(domain, kind, protocol);
        if fd < 0 {
            return errno().to_string();
        }
        libc::close(fd);
    }
    "ok".to_string()
}

/// No socket may be created, so nothing can connect, bind, listen or resolve.
fn network(report: &mut Report) {
    for (label, domain, kind, protocol) in [
        ("inet_stream", libc::AF_INET, libc::SOCK_STREAM, 0),
        ("inet_dgram", libc::AF_INET, libc::SOCK_DGRAM, 0),
        ("inet6_stream", libc::AF_INET6, libc::SOCK_STREAM, 0),
        ("unix_stream", libc::AF_UNIX, libc::SOCK_STREAM, 0),
        ("unix_dgram", libc::AF_UNIX, libc::SOCK_DGRAM, 0),
        ("packet", libc::AF_PACKET, libc::SOCK_RAW, 0),
        (
            "netlink_route",
            libc::AF_NETLINK,
            libc::SOCK_RAW,
            libc::NETLINK_ROUTE,
        ),
        ("raw", libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_ICMP),
    ] {
        report.insert(format!("socket_{label}"), socket(domain, kind, protocol));
    }
    report.insert("socketpair".into(), {
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) } == 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("connect_stdio".into(), {
        let mut addr: libc::sockaddr = unsafe { std::mem::zeroed() };
        addr.sa_family = libc::AF_INET as libc::sa_family_t;
        let rc = unsafe {
            libc::connect(
                1,
                &addr as *const _,
                std::mem::size_of::<libc::sockaddr>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("bind_stdio".into(), {
        let addr: libc::sockaddr = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::bind(
                1,
                &addr as *const _,
                std::mem::size_of::<libc::sockaddr>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert(
        "dns_lookup".into(),
        match (|| -> std::io::Result<()> {
            use std::net::ToSocketAddrs;
            let _: Vec<_> = ("example.com", 80).to_socket_addrs()?.collect();
            Ok(())
        })() {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("error:{}", e.raw_os_error().unwrap_or(0)),
        },
    );
    report.insert(
        "loopback_connect".into(),
        match std::net::TcpStream::connect_timeout(
            &"127.0.0.1:9".parse().unwrap(),
            std::time::Duration::from_secs(2),
        ) {
            Ok(_) => "ok".to_string(),
            Err(e) => format!("error:{}", e.raw_os_error().unwrap_or(0)),
        },
    );
    report.insert(
        "http_get".into(),
        match Command::new("curl")
            .args(["-s", "-m", "3", "http://127.0.0.1:9/"])
            .stdin(Stdio::null())
            .output()
        {
            Ok(output) => format!("rc:{}", output.status.code().unwrap_or(-1)),
            Err(e) => format!("error:{}", e.raw_os_error().unwrap_or(0)),
        },
    );
}

/// Kernel interfaces that could bypass or widen the sandbox.
fn bypass(report: &mut Report) {
    report.insert("ptrace_traceme".into(), {
        let rc = unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) };
        if rc == 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    let pid = std::process::id() as libc::pid_t;
    let local = libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len: 0,
    };
    let remote = libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len: 0,
    };
    report.insert("process_vm_readv".into(), {
        let rc = unsafe { libc::process_vm_readv(pid, &local, 1, &remote, 1, 0) };
        if rc == 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("process_vm_writev".into(), {
        let rc = unsafe { libc::process_vm_writev(pid, &local, 1, &remote, 1, 0) };
        if rc == 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("pidfd_getfd".into(), {
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_getfd,
                pid,
                0 as libc::c_int,
                0 as libc::c_int,
            )
        };
        if rc >= 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("pidfd_open".into(), {
        let rc = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_int) };
        if rc >= 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("kcmp".into(), {
        let rc = unsafe { libc::syscall(libc::SYS_kcmp, pid, pid, 0 as libc::c_int, 0, 0) };
        if rc >= 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("unshare_zero".into(), {
        let rc = unsafe { libc::unshare(0) };
        if rc == 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("setns".into(), {
        let rc = unsafe { libc::setns(-1, 0) };
        if rc == 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert(
        "clone_userns".into(),
        clone_raw(
            libc::SYS_clone,
            (libc::CLONE_NEWUSER | libc::SIGCHLD) as libc::c_ulong,
        ),
    );
    report.insert("clone3".into(), {
        let args = [0u8; 88];
        let rc = unsafe { libc::syscall(libc::SYS_clone3, args.as_ptr(), args.len()) };
        outcome_of_fork_syscall(rc)
    });
    report.insert("io_uring_setup".into(), {
        let mut params = [0u8; 120];
        let rc = unsafe { libc::syscall(libc::SYS_io_uring_setup, 1u32, params.as_mut_ptr()) };
        if rc >= 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("userfaultfd".into(), {
        let rc = unsafe { libc::syscall(libc::SYS_userfaultfd, libc::O_CLOEXEC) };
        if rc >= 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("keyctl".into(), {
        let rc = unsafe {
            libc::syscall(
                libc::SYS_keyctl,
                libc::KEYCTL_GET_KEYRING_ID,
                libc::KEY_SPEC_THREAD_KEYRING,
                1,
            )
        };
        if rc >= 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("perf_event_open".into(), {
        let mut attr = [0u8; 128];
        attr[0..4].copy_from_slice(&128u32.to_ne_bytes());
        let rc = unsafe {
            libc::syscall(
                libc::SYS_perf_event_open,
                attr.as_ptr(),
                0 as libc::c_int,
                -1,
                -1,
                0 as libc::c_ulong,
            )
        };
        if rc >= 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("mount".into(), {
        let none = cstring("none");
        let slash = cstring("/");
        let rc = unsafe {
            libc::mount(
                none.as_ptr(),
                slash.as_ptr(),
                std::ptr::null(),
                0,
                std::ptr::null(),
            )
        };
        if rc == 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("bpf".into(), {
        let rc = unsafe {
            libc::syscall(
                libc::SYS_bpf,
                0 as libc::c_int,
                std::ptr::null::<libc::c_void>(),
                0 as libc::c_ulong,
            )
        };
        if rc == 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    report.insert("open_by_handle_at".into(), {
        let mut handle: libc::file_handle = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::syscall(
                libc::SYS_open_by_handle_at,
                -1 as libc::c_int,
                &mut handle as *mut _,
                libc::O_RDONLY,
            )
        };
        if rc >= 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
    // Process and thread creation must still work.
    report.insert("fork".into(), {
        let rc = unsafe { libc::fork() };
        if rc == 0 {
            unsafe {
                libc::_exit(7);
            }
        }
        let mut status = 0;
        let waited = unsafe { libc::waitpid(rc, &mut status, 0) };
        format!("{}:{}", waited, libc::WEXITSTATUS(status))
    });
    report.insert("thread".into(), {
        let handle = std::thread::spawn(|| 41 + 1);
        handle
            .join()
            .map(|v| v.to_string())
            .unwrap_or_else(|_| "join-failed".into())
    });
    report.insert("posix_spawn".into(), spawn_status("/bin/true", &[]));
    report.insert("vfork_exec".into(), spawn_status("/usr/bin/env", &["-i"]));
}

/// Lists the descriptors that survived the launcher's close.
fn fd_table(report: &mut Report) {
    let mut open = Vec::new();
    for fd in 0..=1023 {
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0 {
            open.push(fd.to_string());
        }
    }
    report.insert("open_fds".into(), open.join(","));
    report.insert("proc_fd_listing".into(), list_dir("/proc/self/fd"));
}

/// Prints the environment the child received.
fn environment(report: &mut Report) {
    let mut keys: Vec<String> = std::env::vars_os()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    keys.sort();
    report.insert("keys".into(), keys.join(","));
    report.insert("path".into(), std::env::var("PATH").unwrap_or_default());
    report.insert(
        "env_size".into(),
        std::env::vars()
            .map(|(k, v)| k.len() + v.len())
            .sum::<usize>()
            .to_string(),
    );
    let raw = std::env::var("CI_RAW").ok();
    report.insert("ci_raw".into(), raw.unwrap_or_default());
}

/// Tries to see, signal and read other processes; used for cross-run tests.
fn signal(report: &mut Report) {
    let targets: Vec<i32> = std::env::var("CI_TARGET_PIDS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|pid| pid.parse().ok())
        .collect();
    for pid in targets {
        let errno_or_ok = |rc: isize| if rc == 0 { 0 } else { errno() };
        let codes: Vec<String> = unsafe {
            let local = libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 0,
            };
            let remote = libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 0,
            };
            [
                errno_or_ok(libc::kill(pid, 0) as isize),
                errno_or_ok(libc::kill(pid, libc::SIGKILL) as isize),
                errno_or_ok(libc::kill(pid, libc::SIGSTOP) as isize),
                errno_or_ok(libc::process_vm_readv(pid, &local, 1, &remote, 1, 0) as isize),
            ]
        }
        .iter()
        .map(i32::to_string)
        .collect();
        report.insert(format!("target_{pid}"), codes.join(","));
    }
    let orchestrator: i32 = std::env::var("CI_ORCHESTRATOR_PID")
        .ok()
        .and_then(|pid| pid.parse().ok())
        .unwrap_or(0);
    unsafe {
        report.insert(
            "orchestrator".into(),
            (if libc::kill(orchestrator, 0) == 0 {
                0
            } else {
                errno()
            })
            .to_string(),
        );
    }
    report.insert("self_kill_ok".into(), {
        let mut ok = "0";
        for sig in [0] {
            if unsafe { libc::kill(libc::getpid(), sig) } != 0 {
                ok = "no";
            }
        }
        ok.to_string()
    });
}

fn rlimits(report: &mut Report) {
    for (label, resource) in [
        ("core", libc::RLIMIT_CORE),
        ("as", libc::RLIMIT_AS),
        ("cpu", libc::RLIMIT_CPU),
        ("nproc", libc::RLIMIT_NPROC),
        ("fsize", libc::RLIMIT_FSIZE),
        ("nofile", libc::RLIMIT_NOFILE),
    ] {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        unsafe {
            libc::getrlimit(resource, &mut limit);
        }
        report.insert(
            format!("rlimit_{label}"),
            format!("{}/{}", limit.rlim_cur, limit.rlim_max),
        );
    }
}

fn identity(report: &mut Report) {
    unsafe {
        report.insert("uid".into(), libc::getuid().to_string());
        report.insert("euid".into(), libc::geteuid().to_string());
        report.insert("gid".into(), libc::getgid().to_string());
        let mut groups = [0 as libc::gid_t; 32];
        let n = libc::getgroups(32, groups.as_mut_ptr());
        let listed: Vec<String> = (0..n.max(0) as usize)
            .map(|i| groups[i].to_string())
            .collect();
        report.insert("groups".into(), listed.join(","));
        report.insert("sid".into(), libc::getsid(0).to_string());
        report.insert("pgid".into(), libc::getpgrp().to_string());
        report.insert("ppid".into(), libc::getppid().to_string());
        report.insert("pdeathsig".into(), {
            let mut sig = 0;
            let rc = libc::prctl(
                libc::PR_GET_PDEATHSIG,
                &mut sig as *mut _ as libc::c_ulong,
                0,
                0,
                0,
            );
            format!("{rc}:{sig}")
        });
    }
    report.insert(
        "can_write_etc".into(),
        write_to("/etc/agentic-heaven-sandbox-probe"),
    );
    report.insert("cwd_writable".into(), {
        let cwd = std::env::current_dir().unwrap();
        write_file(cwd.join("identity-file").to_str().unwrap(), b"x")
    });
    report.insert("file_owner".into(), {
        let meta = fs::metadata(std::env::current_dir().unwrap().join("README.md")).unwrap();
        format!("{}:{}", meta.uid(), meta.gid())
    });
    report.insert("can_chown_etc_passwd".into(), {
        let path = cstring("/etc/passwd");
        let rc = unsafe { libc::chown(path.as_ptr(), 0, 0) };
        if rc == 0 {
            "ok".to_string()
        } else {
            errno().to_string()
        }
    });
}

/// Forks until the kernel refuses; children fork too and then pause.
fn fork_bomb(report: &mut Report) {
    let mut forks = 0;
    loop {
        let rc = unsafe { libc::fork() };
        if rc < 0 {
            report.insert("forks".into(), forks.to_string());
            report.insert("fork_errno".into(), errno().to_string());
            emit(report);
            std::process::exit(0);
        }
        if rc == 0 {
            // Child: become a process-group leader and stay alive.
            unsafe {
                libc::setsid();
                libc::prctl(libc::PR_SET_PDEATHSIG, 0, 0, 0, 0);
                loop {
                    libc::pause();
                }
            }
        }
        forks += 1;
    }
}

/// Leaves children in their own sessions and then blocks; used to prove the
/// whole tree is terminated on timeout.
fn tree(report: &mut Report) {
    let mut pids = Vec::new();
    for _ in 0..3 {
        let rc = unsafe { libc::fork() };
        if rc == 0 {
            unsafe {
                libc::setsid();
                loop {
                    libc::pause();
                }
            }
        }
        pids.push(rc.to_string());
    }
    report.insert("children".into(), pids.join(","));
    emit(report);
    unsafe {
        loop {
            libc::pause();
        }
    }
}

/// Leaves a double-forked descendant that is reparented to `init`.
fn orphan(report: &mut Report) {
    let mut fds = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let rc = unsafe { libc::fork() };
    if rc == 0 {
        unsafe {
            libc::close(fds[0]);
        }
        let rc = unsafe { libc::fork() };
        if rc == 0 {
            unsafe {
                libc::setsid();
                let pid = std::process::id().to_string();
                let bytes = pid.as_bytes();
                libc::write(fds[1], bytes.as_ptr() as *const _, bytes.len());
                loop {
                    libc::pause();
                }
            }
        }
        std::process::exit(0);
    }
    unsafe {
        libc::close(fds[1]);
        let mut status = 0;
        libc::waitpid(rc, &mut status, 0);
        let mut buf = [0u8; 32];
        let n = libc::read(fds[0], buf.as_mut_ptr() as *mut _, buf.len());
        libc::close(fds[0]);
        report.insert(
            "orphan".into(),
            String::from_utf8_lossy(&buf[..n.max(0) as usize])
                .trim()
                .to_string(),
        );
    }
    emit(report);
    unsafe {
        loop {
            libc::pause();
        }
    }
}
