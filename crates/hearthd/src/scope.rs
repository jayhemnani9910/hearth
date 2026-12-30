//! Each terminal in a systemd scope of its own, where there is a user manager.
//! In the server's cgroup, one program that runs out of memory takes the server
//! and every other terminal with it.

use std::process::{Command, Stdio};
use crate::sync::Lock;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The cgroup path of a process ("/user.slice/.../hearth.service").
fn cgroup(pid: impl std::fmt::Display) -> Option<String> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    s.lines().find_map(|l| l.strip_prefix("0::")).map(String::from)
}

/// Calls a method of the user manager; true when it worked. The timeout of
/// `busctl` does not cover connecting to the bus.
fn manager(method: &[&str]) -> bool {
    let mut cmd = Command::new("busctl");
    cmd.args(["--user", "--quiet", "--timeout=1", "call", "org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager"]);
    cmd.args(method).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else { return false };
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return s.success(),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(1)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// When the manager last did not do it. A broken one costs seconds each time,
/// so it is left alone for a while.
static FAILED: Mutex<Option<Instant>> = Mutex::new(None);

/// The scopes bound to the service this server runs as: names and paths.
static BOUND: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn programs(path: &str) -> Vec<i32> {
    let procs = std::fs::read_to_string(format!("/sys/fs/cgroup{path}/cgroup.procs")).unwrap_or_default();
    procs.lines().filter_map(|p| p.parse().ok()).collect()
}

fn in_use(path: &str) -> bool {
    !programs(path).is_empty()
}

/// Ends what still runs in the service's scopes, such as programs under
/// `nohup`. The manager does it when the service stops, not when it restarts.
/// It sees them go by a file watch. When those are used up a restart would wait
/// for 90 s; an empty scope is gone at once.
pub fn end_bound() {
    let left: Vec<_> = BOUND.lk().drain(..).filter(|(_, path)| in_use(path)).collect();
    for pid in left.iter().flat_map(|(_, path)| programs(path)) {
        for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGCONT] {
            unsafe { libc::kill(pid, signal) };
        }
    }
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end && left.iter().any(|(_, path)| in_use(path)) {
        std::thread::sleep(Duration::from_millis(10));
    }
    for (name, _) in left {
        manager(&["StopUnit", "ss", &name, "replace"]);
    }
}

pub struct Scope {
    name: String,
    /// Its cgroup path.
    path: String,
}

impl Scope {
    /// Moves `pid` to a new scope. Without a user manager it stays where it is.
    pub fn enter(pid: i32, generation: &str, block: &str) -> Option<Scope> {
        if FAILED.lk().is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
            return None;
        }
        let scope = Scope::start(pid, generation, block);
        *FAILED.lk() = scope.is_none().then(Instant::now);
        scope
    }

    fn start(pid: i32, generation: &str, block: &str) -> Option<Scope> {
        let name = format!("hearth-{generation}.scope");
        let mut props = vec![
            vec!["Description", "s", block],
            vec!["CollectMode", "s", "inactive-or-failed"],
            // The hungry program is killed, its shell goes on.
            vec!["OOMPolicy", "s", "continue"],
            vec!["SendSIGHUP", "b", "true"],
        ];
        let pid_text = pid.to_string();
        props.push(vec!["PIDs", "au", "1", &pid_text]);
        // Programs do not outlive the service, as without scopes. It stops first:
        // it has to save the layout while the shells still run.
        // A system service is not known to the user's manager.
        let own = cgroup("self").filter(|c| c.contains("/user@")).and_then(|c| Some(c.rsplit_once('/')?.1.to_string())).filter(|u| u.ends_with(".service"));
        if let Some(service) = &own {
            props.push(vec!["BindsTo", "as", "1", service]);
            props.push(vec!["Before", "as", "1", service]);
            // After a crash nobody but the manager ends what is left, see
            // `end_bound`. The new server waits for that.
            props.push(vec!["TimeoutStopUSec", "t", "10000000"]);
        }
        let count = props.len().to_string();
        let head = ["StartTransientUnit", "ssa(sv)a(sa(sv))", &name, "fail", &count];
        if !manager(&[&head, &props.concat()[..], &["0"]].concat()) {
            return None;
        }
        // Answered when the move is queued; it takes a moment.
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end {
            if let Some(path) = cgroup(pid).filter(|c| c.ends_with(&name)) {
                if own.is_some() {
                    let mut bound = BOUND.lk();
                    bound.retain(|(_, path)| in_use(path));
                    bound.push((name.clone(), path.clone()));
                }
                return Some(Scope { name, path });
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        None
    }

    /// Ends the scope when its last program is gone. The manager does that by
    /// itself, unless the user's file watches have run out, which editors and
    /// indexers manage to do.
    pub fn close(&self) {
        let procs = std::fs::read_to_string(format!("/sys/fs/cgroup{}/cgroup.procs", self.path));
        if procs.is_ok_and(|p| p.is_empty()) {
            manager(&["StopUnit", "ss", &self.name, "replace"]);
        }
    }
}
