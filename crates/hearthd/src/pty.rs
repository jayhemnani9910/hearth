//! PTY creation and child spawn with a proper controlling terminal.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use crate::sync::Lock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellMode {
    /// Execute argv directly, no shell.
    None,
    /// `$SHELL -l` (login + interactive).
    Login,
    /// `$SHELL -i`.
    Interactive,
}

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    /// Empty argv means "the user's shell".
    pub argv: Vec<String>,
    pub shell: ShellMode,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    /// Shown before the program's own output.
    pub before: Vec<u8>,
    pub cols: u16,
    pub rows: u16,
}

pub struct Spawned {
    pub master: OwnedFd,
    pub pid: i32,
    /// The directory asked for was not there: it started in another.
    pub elsewhere: bool,
}

/// `$SHELL`, or the account's shell, or one every system has: the first that is
/// there, so a shell that was removed does not leave the user without any.
pub fn user_shell() -> String {
    let account = unsafe {
        let pw = libc::getpwuid(libc::getuid());
        (!pw.is_null() && !(*pw).pw_shell.is_null()).then(|| std::ffi::CStr::from_ptr((*pw).pw_shell).to_string_lossy().into_owned())
    };
    let there = |s: &String| {
        // A bare name is looked up in PATH when it starts.
        !s.is_empty() && (!s.contains('/') || std::ffi::CString::new(s.as_str()).is_ok_and(|p| unsafe { libc::access(p.as_ptr(), libc::X_OK) } == 0))
    };
    std::env::var("SHELL").ok().into_iter().chain(account).chain(["/bin/bash".into()]).find(there).unwrap_or("/bin/sh".into())
}

pub fn set_size(fd: i32, cols: u16, rows: u16, px_w: u16, px_h: u16) -> io::Result<()> {
    let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: px_w, ws_ypixel: px_h };
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Foreground process group of the terminal, used for process metadata.
pub fn foreground_pgrp(fd: i32) -> Option<i32> {
    let p = unsafe { libc::tcgetpgrp(fd) };
    (p > 0).then_some(p)
}

fn pipe() -> io::Result<(File, File)> {
    let mut fds = [-1; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}

/// `~` and `~/…` for the home directory, as a shell has it.
pub fn expand_home(dir: &str) -> PathBuf {
    let home = hearth_core::paths::home();
    match dir.strip_prefix('~') {
        Some("") => home,
        Some(rest) if rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => dir.into(),
    }
}

/// Whether it is a directory that can be entered, and answers. One on a network drive that is gone
/// can block for ever, and the whole server with it.
pub fn reachable_dir(dir: &std::path::Path) -> bool {
    /// Asked and not answered yet: not asked again.
    static ASKED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    if ASKED.lk().iter().any(|d| d == dir) {
        return false;
    }
    ASKED.lk().push(dir.to_path_buf());
    let (tx, rx) = std::sync::mpsc::channel();
    let d = dir.to_path_buf();
    let asked = std::thread::Builder::new().spawn(move || {
        let path = std::ffi::CString::new(d.as_os_str().as_bytes());
        let there = d.is_dir() && path.is_ok_and(|p| unsafe { libc::access(p.as_ptr(), libc::X_OK) } == 0);
        ASKED.lk().retain(|x| *x != d);
        let _ = tx.send(there);
    });
    if asked.is_err() {
        ASKED.lk().retain(|x| x != dir);
    }
    rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap_or(false)
}

/// Starts the program of `spec`. `prepare` gets its pid before it runs.
pub fn spawn(spec: &SpawnSpec, prepare: impl FnOnce(i32) + Send) -> io::Result<Spawned> {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let ws = libc::winsize { ws_row: spec.rows, ws_col: spec.cols, ws_xpixel: 0, ws_ypixel: 0 };
    if unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &ws) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // Enable UTF-8 input processing on the line discipline.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(slave.as_raw_fd(), &mut t) == 0 {
            t.c_iflag |= libc::IUTF8;
            libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &t);
        }
    }

    let shell = user_shell();
    let mut cmd = if spec.argv.is_empty() {
        let mut c = Command::new(&shell);
        let base = std::path::Path::new(&shell).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or("sh".into());
        match spec.shell {
            // Login shell by the classic argv[0] convention.
            ShellMode::Login | ShellMode::None => {
                c.arg0(format!("-{base}"));
            }
            ShellMode::Interactive => {
                c.arg("-i");
            }
        }
        c
    } else {
        match spec.shell {
            ShellMode::None => {
                let mut c = Command::new(&spec.argv[0]);
                c.args(&spec.argv[1..]);
                c
            }
            ShellMode::Login | ShellMode::Interactive => {
                let mut c = Command::new(&shell);
                c.arg(if spec.shell == ShellMode::Login { "-lc" } else { "-ic" });
                c.arg(shell_join(&spec.argv));
                c
            }
        }
    };
    let dup = |fd: &OwnedFd| -> io::Result<Stdio> { Ok(Stdio::from(File::from(fd.try_clone()?))) };
    cmd.stdin(dup(&slave)?).stdout(dup(&slave)?).stderr(dup(&slave)?);
    let dir = spec.cwd.iter().cloned().chain([hearth_core::paths::home()]).find(|d| reachable_dir(d));
    let elsewhere = spec.cwd.is_some() && dir != spec.cwd;
    // Without a slash at its end and the like.
    let dir: PathBuf = dir.unwrap_or("/".into()).components().collect();
    // Without the name a shell takes the one behind a link. One with `..` is
    // for the system to work out.
    if !dir.components().any(|c| c == std::path::Component::ParentDir) {
        cmd.env("PWD", &dir);
    } else {
        cmd.env_remove("PWD");
    }
    cmd.current_dir(dir);
    // Strip variables that belong to the daemon's own environment, and those of
    // a tmux or screen it was started in: `tmux kill-server` would end that one.
    for k in ["HEARTH_SOCKET_FD", "LISTEN_FDS", "LISTEN_PID", "LISTEN_FDNAMES", "NOTIFY_SOCKET", "INVOCATION_ID", "TMUX", "TMUX_PANE", "STY"] {
        cmd.env_remove(k);
    }
    cmd.env("TERM", "xterm-256color").env("COLORTERM", "truecolor").env("TERM_PROGRAM", "hearth").env("SHELL", &shell);
    for (k, v) in &spec.env {
        cmd.env(OsString::from(k), OsString::from(v));
    }
    let (mut pid_in, pid_out) = pipe()?;
    let (go_in, mut go_out) = pipe()?;
    let (pid_fd, go_fd) = (pid_out.as_raw_fd(), go_in.as_raw_fd());
    unsafe {
        // Only async-signal-safe calls between fork and exec.
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            // Restore default signal dispositions the daemon may have changed.
            for sig in [libc::SIGPIPE, libc::SIGCHLD, libc::SIGHUP, libc::SIGINT, libc::SIGTERM, libc::SIGQUIT] {
                libc::signal(sig, libc::SIG_DFL);
            }
            if let Some(l) = FILES.get() {
                libc::setrlimit(libc::RLIMIT_NOFILE, l);
            }
            let empty: libc::sigset_t = std::mem::zeroed();
            libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
            // Wait for `prepare`, but not for ever.
            let pid = libc::getpid().to_ne_bytes();
            if libc::write(pid_fd, pid.as_ptr().cast(), pid.len()) == pid.len() as isize {
                let mut go = libc::pollfd { fd: go_fd, events: libc::POLLIN, revents: 0 };
                libc::poll(&mut go, 1, 3000);
            }
            Ok(())
        });
    }
    // `cmd.spawn` returns when the program runs, so someone else has to let it.
    let child = std::thread::scope(|s| {
        s.spawn(move || {
            let mut pid = [0; 4];
            if pid_in.read_exact(&mut pid).is_ok() {
                prepare(i32::from_ne_bytes(pid));
                let _ = go_out.write_all(b".");
            }
        });
        let child = cmd.spawn();
        drop(pid_out);
        child
    })?;
    drop(slave);
    let pid = child.id() as i32;
    // We reap with waitpid ourselves; forget the std handle.
    std::mem::forget(child);
    Ok(Spawned { master, pid, elsewhere })
}

/// The limit on open files the server was started with, which programs get.
static FILES: std::sync::OnceLock<libc::rlimit> = std::sync::OnceLock::new();

/// Lets the server open as many files as it may: a terminal takes about six,
/// and the usual limit of 1024 ends at some 170 of them.
pub fn raise_file_limit() {
    let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) } == 0 && l.rlim_cur < l.rlim_max {
        let _ = FILES.set(l);
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &libc::rlimit { rlim_cur: l.rlim_max, ..l }) };
    }
}

/// POSIX shell quoting for `-c` strings.
pub fn shell_join(argv: &[String]) -> String {
    if argv.len() == 1 {
        // A single argument is taken as a shell command line.
        return argv[0].clone();
    }
    argv.iter()
        .map(|a| {
            if !a.is_empty() && a.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./=:,@%+".contains(&b)) {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Blocking wait for a child; returns (exit code, signal).
pub fn wait(pid: i32) -> (Option<i32>, Option<i32>) {
    let mut status = 0;
    loop {
        let r = unsafe { libc::waitpid(pid, &mut status, 0) };
        if r == pid {
            break;
        }
        if r < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return (None, None);
        }
    }
    if libc::WIFEXITED(status) {
        (Some(libc::WEXITSTATUS(status)), None)
    } else if libc::WIFSIGNALED(status) {
        (None, Some(libc::WTERMSIG(status)))
    } else {
        (None, None)
    }
}

pub fn proc_cwd(pid: i32) -> Option<String> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok().map(|p| p.to_string_lossy().into_owned())
}

pub fn proc_name(pid: i32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).ok().map(|s| s.trim().to_string())
}

/// Process start time in clock ticks since boot (field 22 of /proc/pid/stat),
/// used together with the PID to prove a process is the same one.
pub fn proc_start_time(pid: i32) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = &s[s.rfind(')')? + 2..];
    after.split_whitespace().nth(19)?.parse().ok()
}
