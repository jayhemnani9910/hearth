//! Each terminal in a systemd scope of its own, where there is a user manager.
//! In the server's cgroup, one program that runs out of memory takes the server
//! and every other terminal with it.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The cgroup path of a process ("/user.slice/.../hearth.service").
fn cgroup(pid: impl std::fmt::Display) -> Option<String> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    s.lines().find_map(|l| l.strip_prefix("0::")).map(String::from)
}

/// Calls a method of the user manager; true when it worked.
fn manager(method: &[&str]) -> bool {
    let mut cmd = Command::new("busctl");
    cmd.args(["--user", "--quiet", "--timeout=1", "call", "org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager"]);
    cmd.args(method).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.status().is_ok_and(|s| s.success())
}

pub struct Scope {
    name: String,
    /// Its cgroup path.
    path: String,
}

impl Scope {
    /// Moves `pid` to a new scope. Without a user manager it stays where it is.
    pub fn enter(pid: i32, generation: &str, block: &str) -> Option<Scope> {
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
        let own = cgroup("self").and_then(|c| Some(c.rsplit_once('/')?.1.to_string())).filter(|u| u.ends_with(".service"));
        if let Some(service) = &own {
            props.push(vec!["BindsTo", "as", "1", service]);
            props.push(vec!["Before", "as", "1", service]);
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
