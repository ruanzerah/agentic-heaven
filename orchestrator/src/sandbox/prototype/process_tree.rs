//! Process-tree accounting and termination for the prototype launcher.
//!
//! Test-only prototype code; not compiled into production builds. A
//! prototype run has no cgroup: its aggregate memory and CPU are read from
//! `/proc` for the sandbox tree in the outer namespace, and a run ends by
//! killing that tree. The process-group kill, the pipes and the log bound
//! stay shared with the production CI module (`crate::ci`).

use std::collections::{HashMap, HashSet};
use std::fs;

use crate::ci;

fn read_ppid(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rfind(')')?;
    let mut fields = stat[after_comm + 1..].split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse().ok()
}

fn read_rss_kb(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

fn read_cpu_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rfind(')')?;
    let mut fields = stat[after_comm + 1..].split_whitespace();
    // Fields after state/ppid/pgrp/session/tty/tpgid/flags/minflt/cminflt/
    // majflt/cmajflt: utime, stime, cutime, cstime.
    for _ in 0..11 {
        fields.next()?;
    }
    let mut ticks = 0u64;
    for _ in 0..4 {
        ticks = ticks.saturating_add(fields.next()?.parse::<u64>().ok()?);
    }
    Some(ticks)
}

fn process_tree_pids(root_pid: u32) -> Vec<u32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return vec![root_pid];
    };
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if let Some(ppid) = read_ppid(pid) {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut stack = vec![root_pid];
    let mut seen = HashSet::new();
    let mut pids = Vec::new();
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        pids.push(pid);
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids.iter().copied());
        }
    }
    pids
}

fn clock_ticks_per_second() -> u64 {
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks > 0 {
        ticks as u64
    } else {
        100
    }
}

/// Returns `(aggregate_rss_kb, aggregate_cpu_usec)` for the sandbox tree in
/// the outer namespace. This limits aggregate consumption without relying on
/// host-delegated cgroups.
pub(super) fn process_tree_usage(root_pid: u32) -> (u64, u64) {
    let mut rss_kb = 0u64;
    let mut ticks = 0u64;
    for pid in process_tree_pids(root_pid) {
        if let Some(kb) = read_rss_kb(pid) {
            rss_kb = rss_kb.saturating_add(kb);
        }
        if let Some(t) = read_cpu_ticks(pid) {
            ticks = ticks.saturating_add(t);
        }
    }
    let cpu_usec = ticks.saturating_mul(1_000_000) / clock_ticks_per_second();
    (rss_kb, cpu_usec)
}

/// Kills every task of the sandbox tree, the leaves first, then the group.
pub(super) fn kill_process_tree(root_pid: u32) {
    for pid in process_tree_pids(root_pid).into_iter().rev() {
        if pid != std::process::id() {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
        }
    }
    ci::kill_process_group(root_pid);
}
