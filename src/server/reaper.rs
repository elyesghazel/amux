//! The daemon as a child subreaper (#68).
//!
//! A process in a pane can leave the pane's process tree with `setsid` plus a
//! double fork. Without a subreaper it is reparented to init and no longer
//! looks like anything perch started. With `PR_SET_CHILD_SUBREAPER` it is
//! reparented to the daemon instead, so the pane check (`descends_from_pane`)
//! still finds it: everything a pane starts stays below the daemon for as long
//! as the daemon runs.
//!
//! The daemon then has to reap those adopted orphans, and must never take the
//! exit status of a child it started itself (a pane, an agent, a notify
//! command, git). A zombie child is reaped here only when it is outside the
//! daemon's own session (git and other plain commands stay in it) and was not
//! started through [`own`]. Every child the daemon starts with `setsid` goes
//! through [`own`], which records its pid under the same lock the reaper holds
//! while it scans, so a fresh child can't be mistaken for an orphan. A missed
//! orphan only stays a zombie until the daemon exits; a missed own child would
//! lose its exit status, which is why the rules lean that way.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard};

/// Pids of the children the daemon started in a new session of their own.
static OWN: Mutex<Option<HashSet<u32>>> = Mutex::new(None);

fn own_pids() -> MutexGuard<'static, Option<HashSet<u32>>> {
    OWN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Start a child that leads a session of its own (`setsid`) and remember its
/// pid, so the orphan reaper leaves it to its owner. Holds the registry lock
/// across the spawn: the reaper can't scan between the fork and the record.
pub fn own<T, E>(
    spawn: impl FnOnce() -> Result<T, E>,
    pid: impl FnOnce(&T) -> Option<u32>,
) -> Result<T, E> {
    let mut own = own_pids();
    let child = spawn()?;
    if let Some(pid) = pid(&child) {
        own.get_or_insert_with(HashSet::new).insert(pid);
    }
    Ok(child)
}

#[cfg(target_os = "linux")]
pub use linux::{enable, proc_stat};

#[cfg(not(target_os = "linux"))]
pub fn enable() -> Result<(), String> {
    Err("child subreapers are Linux only".into())
}

#[cfg(target_os = "linux")]
mod linux {
    use std::sync::OnceLock;
    use std::thread;
    use std::time::Duration;

    use super::own_pids;

    static STARTED: OnceLock<Result<(), String>> = OnceLock::new();

    /// How often adopted orphans that exited are reaped.
    const REAP_EVERY: Duration = Duration::from_secs(1);

    /// Make this process a child subreaper and start the orphan reaper, once
    /// per process.
    pub fn enable() -> Result<(), String> {
        STARTED
            .get_or_init(|| {
                // The reaper first: a subreaper that can't reap would collect
                // zombies. Without the flag it finds nothing to do.
                thread::Builder::new()
                    .name("perch-reaper".into())
                    .spawn(|| {
                        loop {
                            thread::sleep(REAP_EVERY);
                            reap_orphans();
                        }
                    })
                    .map_err(|error| format!("reaper thread: {error}"))?;
                // SAFETY: sets a flag on this process; no memory is passed.
                let rc = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
                if rc != 0 {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                Ok(())
            })
            .clone()
    }

    /// State, parent pid and session id from `/proc/<pid>/stat`.
    pub fn proc_stat(pid: u32) -> Option<(char, u32, u32)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name may contain spaces and parentheses: skip past the last ')'.
        let mut fields = stat.get(stat.rfind(')')? + 1..)?.split_whitespace();
        // state, ppid, pgrp, session
        let state = fields.next()?.chars().next()?;
        let parent = fields.next()?.parse().ok()?;
        let session = fields.nth(1)?.parse().ok()?;
        Some((state, parent, session))
    }

    /// Whether some child has exited and waits to be reaped (not reaping it).
    fn zombie_waiting() -> bool {
        // SAFETY: waitid fills `info`; WNOWAIT leaves the child waitable.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_ALL,
                0,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        // SAFETY: si_pid is set (or left zero) for WEXITED.
        rc == 0 && unsafe { info.si_pid() } != 0
    }

    /// Reap every exited child that is an adopted orphan, never one the daemon
    /// started itself.
    pub(in crate::server) fn reap_orphans() {
        if !zombie_waiting() {
            return;
        }
        let me = std::process::id();
        // SAFETY: getsid(0) only reads this process's session id.
        let Ok(my_session) = u32::try_from(unsafe { libc::getsid(0) }) else {
            return;
        };
        let orphan = |pid: u32| {
            proc_stat(pid).is_some_and(|(state, parent, session)| {
                state == 'Z' && parent == me && session != my_session
            })
        };
        // Scan without the lock, so spawns don't wait for it. Only we can
        // reap these zombies, so their pids stay theirs until we do.
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return;
        };
        let candidates: Vec<u32> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .filter(|&pid| orphan(pid))
            .collect();
        if candidates.is_empty() {
            return;
        }
        // Held from here: no own child can start (and be recorded) meanwhile.
        let mut own = own_pids();
        let own = own.get_or_insert_with(Default::default);
        // Forget children that are gone, so a reused pid isn't spared forever.
        own.retain(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists());
        for pid in candidates {
            // An own zombie its owner reaped since the scan may have handed its
            // pid to a new own child: check both again under the lock.
            if own.contains(&pid) || !orphan(pid) {
                continue;
            }
            let Ok(raw) = libc::pid_t::try_from(pid) else {
                continue;
            };
            let mut status = 0;
            // SAFETY: reaps exactly this zombie, an orphan the kernel handed
            // to us; nobody else waits for it.
            unsafe { libc::waitpid(raw, &mut status, libc::WNOHANG) };
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::linux::reap_orphans;
    use super::*;

    fn setsid(command: &mut Command) -> &mut Command {
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
        }
    }

    #[test]
    fn adopted_orphans_are_reaped_and_own_children_keep_their_status() {
        enable().unwrap();

        // An own child in its own session that exits with 7 at once, and a
        // plain child (the daemon's session) that exits with 5.
        let mut own_child = own(
            || setsid(Command::new("sh").args(["-c", "exit 7"])).spawn(),
            |c| Some(c.id()),
        )
        .unwrap();
        let mut plain = Command::new("sh").args(["-c", "exit 5"]).spawn().unwrap();

        // A pane-like process that detaches a grandchild: setsid, fork, the
        // middle exits. The grandchild is reparented to us and then exits.
        let mut middle = own(
            || {
                setsid(Command::new("sh").args(["-c", "sleep 0.3 & echo $!"]))
                    .stdout(Stdio::piped())
                    .spawn()
            },
            |c| Some(c.id()),
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(middle.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let orphan: u32 = line.trim().parse().unwrap();
        middle.wait().unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline, "the orphan was not reaped");
            reap_orphans();
            if proc_stat(orphan).is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Several passes over the zombies of the own children leave them alone.
        for _ in 0..5 {
            reap_orphans();
        }
        assert_eq!(own_child.wait().unwrap().code(), Some(7));
        assert_eq!(plain.wait().unwrap().code(), Some(5));
    }
}
