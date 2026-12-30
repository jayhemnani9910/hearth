//! A terminal block: PTY, child process, canonical model, output ring and
//! the viewers subscribed to it.

use crate::sync::Lock;
use crate::conn::ConnOut;
use crate::model::{Effect, Model};
use crate::pty::{self, SpawnSpec};
use crate::scope::Scope;
use hearth_core::proto::Frame;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Retained output for resume after a short disconnect.
pub const RING_CAP: usize = 4 << 20;
/// Bytes per Data frame sent to viewers.
const CHUNK: usize = 64 << 10;
/// Of what a viewer gets when it attaches: 100,000 lines or so.
const SNAPSHOT_BYTES: usize = 12 << 20;
/// Input a program may leave unread before more is refused, and before
/// answers to its questions are left out.
const MAX_UNREAD: usize = 64 << 20;
const MAX_UNREAD_REPLIES: usize = 1 << 20;

#[derive(Debug, Clone, serde::Serialize)]
pub struct ExitInfo {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub at_ms: u64,
}

pub struct Sub {
    pub conn: Arc<ConnOut>,
    pub sub: u32,
    pub client: String,
    /// Viewer's preferred geometry (cols, rows, cell px w, h).
    pub pref: Option<(u16, u16, u16, u16)>,
}

pub struct Inner {
    pub model: Model,
    ring: VecDeque<u8>,
    ring_start: u64,
    /// Where in the output the width last changed.
    sized_at: u64,
    pub total: u64,
    pub subs: Vec<Sub>,
    pub owner: Option<String>,
    pub exit: Option<ExitInfo>,
    /// The process is gone and its id may be another's by now.
    reaped: bool,
    pub eof: bool,
    pub last_output: Option<Instant>,
    pub killed: bool,
    /// The process group in front when the directory was last reported.
    cwd_from: Option<i32>,
    /// The directory that program was in by then.
    cwd_then: Option<String>,
    /// Whether the directory it reported is there. Asked once for a report.
    cwd_there: Option<bool>,
}

pub struct Block {
    pub id: String,
    /// Changes with every daemon incarnation and process; resume offsets
    /// from another generation are rejected.
    pub generation: String,
    pub pid: i32,
    pub start_time: Option<u64>,
    pub spec: SpawnSpec,
    pub created_ms: u64,
    /// Closed (None) once the block is retired.
    master: Mutex<Option<OwnedFd>>,
    input: Mutex<Option<Sender<Vec<u8>>>>,
    /// Bytes the program has not read yet.
    unread: Arc<AtomicUsize>,
    /// Someone has typed or sent something into it.
    pub used: AtomicBool,
    /// The directory it was to start in, if that was not there.
    pub missing_dir: Option<String>,
    /// Closed once the block is retired, which ends the reader: a program left
    /// in the background may hold the terminal long after.
    in_use: Mutex<Option<PipeWriter>>,
    pub inner: Mutex<Inner>,
    pub exited: Condvar,
}

/// Notifications from block threads to the server (outside block locks).
pub enum Notice {
    Output(String),
    Effects(String, Vec<Effect>),
    Exit(String, ExitInfo),
    Eof(String),
    /// The reader thread panicked; the block's state can't be trusted.
    Failed(String, String),
}

/// A program can ring the bell or set its title thousands of times a second
/// (a binary file printed to the terminal does). Viewers get it this often.
const EFFECTS_EVERY: Duration = Duration::from_millis(50);

/// Adds to the effects held back: the newest of each kind, and a few
/// different notifications.
fn hold(held: &mut Vec<Effect>, e: Effect) {
    if matches!(e, Effect::Notify { .. }) {
        if held.iter().filter(|h| matches!(h, Effect::Notify { .. })).count() < 8 && !held.contains(&e) {
            held.push(e);
        }
        return;
    }
    held.retain(|h| std::mem::discriminant(h) != std::mem::discriminant(&e));
    held.push(e);
}

/// Waits up to `t` (for ever without) for output; also true when it ended or
/// cannot be told. The second one is whether the block was retired.
fn readable(f: &File, retired: &PipeReader, t: Option<Duration>) -> (bool, bool) {
    let mut p = [f.as_raw_fd(), retired.as_raw_fd()].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    let r = unsafe { libc::poll(p.as_mut_ptr(), 2, t.map_or(-1, |t| t.as_micros().div_ceil(1000) as i32)) };
    if r < 0 {
        // Interrupted: a read would tell, but may wait for ever.
        return (false, false);
    }
    (p[0].revents != 0, p[1].revents != 0)
}

/// Writes it all, however slowly the program reads. False when it is gone or
/// the block was retired.
fn write_until(f: &mut File, mut bytes: &[u8], retired: &PipeReader) -> bool {
    while !bytes.is_empty() {
        match f.write(bytes) {
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let mut p = [(f.as_raw_fd(), libc::POLLOUT), (retired.as_raw_fd(), libc::POLLIN)].map(|(fd, events)| libc::pollfd { fd, events, revents: 0 });
                unsafe { libc::poll(p.as_mut_ptr(), 2, -1) };
                if p[1].revents != 0 {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

/// Debug builds only: panics on output containing `$HEARTH_TEST_PANIC_ON`,
/// so tests can check that one failing terminal leaves the rest running.
fn test_panic(bytes: &[u8]) {
    if cfg!(debug_assertions) {
        static MARK: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        if let Some(m) = MARK.get_or_init(|| std::env::var("HEARTH_TEST_PANIC_ON").ok().filter(|m| !m.is_empty())) {
            if bytes.windows(m.len()).any(|w| w == m.as_bytes()) {
                panic!("test panic on output marker");
            }
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl Block {
    pub fn spawn(id: String, generation: String, mut spec: SpawnSpec, history: usize, notify: Sender<Notice>) -> std::io::Result<Arc<Block>> {
        let mut scope = None;
        let sp = pty::spawn(&spec, |pid| scope = Scope::enter(pid, &generation, &id)).inspect_err(|_| {
            if let Some(s) = &scope {
                s.close();
            }
        })?;
        // Not kept with the block: it can be megabytes.
        let before = std::mem::take(&mut spec.before);
        let reader = File::from(sp.master.try_clone()?);
        let mut writer = File::from(sp.master.try_clone()?);
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let unread = Arc::new(AtomicUsize::new(0));
        let taken = unread.clone();
        // Both ends below wait for the program and for the block's end.
        unsafe { libc::fcntl(sp.master.as_raw_fd(), libc::F_SETFL, libc::fcntl(sp.master.as_raw_fd(), libc::F_GETFL) | libc::O_NONBLOCK) };
        let (retired, in_use) = std::io::pipe()?;
        let retired2 = retired.try_clone()?;
        let mut model = Model::new(spec.cols, spec.rows, history);
        model.hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").ok().map(|h| h.trim().to_string());
        let block = Arc::new(Block {
            id: id.clone(),
            generation,
            pid: sp.pid,
            start_time: pty::proc_start_time(sp.pid),
            created_ms: now_ms(),
            master: Mutex::new(Some(sp.master)),
            input: Mutex::new(Some(tx)),
            unread,
            used: AtomicBool::new(false),
            missing_dir: spec.cwd.as_ref().filter(|_| sp.elsewhere).map(|d| d.display().to_string()),
            in_use: Mutex::new(Some(in_use)),
            inner: Mutex::new(Inner {
                model,
                ring: VecDeque::new(),
                ring_start: 0,
                sized_at: 0,
                total: 0,
                subs: Vec::new(),
                owner: None,
                exit: None,
                reaped: false,
                eof: false,
                last_output: None,
                killed: false,
                cwd_from: None,
                cwd_then: None,
                cwd_there: None,
            }),
            exited: Condvar::new(),
            spec,
        });
        if !before.is_empty() {
            block.ingest(&before);
        }
        // Writer: the only place that writes to the PTY, so client input and
        // model replies keep one order and never block the reader.
        std::thread::Builder::new().name(format!("pty-w-{id}")).spawn(move || {
            for buf in rx {
                if !write_until(&mut writer, &buf, &retired2) {
                    break;
                }
                taken.fetch_sub(buf.len(), Ordering::Relaxed);
            }
        })?;
        let b = block.clone();
        let n = notify.clone();
        std::thread::Builder::new().name(format!("pty-r-{id}")).spawn(move || {
            // A bug triggered by one program's output must not end the others.
            let id = b.id.clone();
            let n2 = n.clone();
            if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| b.read_loop(reader, retired, n))) {
                let why = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "unknown panic".into());
                let _ = n2.send(Notice::Failed(id, why));
            }
        })?;
        let b = block.clone();
        std::thread::Builder::new().name(format!("wait-{id}")).spawn(move || {
            let (code, signal) = pty::wait(b.pid);
            b.inner.lk().reaped = true;
            let info = ExitInfo { code, signal, at_ms: now_ms() };
            // Before anyone hears of the exit: the server may end then.
            if let Some(s) = scope {
                s.close();
            }
            // What it said last comes first: it may have set its state, and
            // after the end nobody knows the block.
            b.wait_last_output();
            let changed = {
                let mut inner = b.inner.lk();
                inner.exit = Some(info.clone());
                inner.model.on_child_exit()
            };
            b.exited.notify_all();
            if changed {
                let _ = notify.send(Notice::Effects(b.id.clone(), vec![Effect::StatusChanged]));
            }
            let _ = notify.send(Notice::Exit(b.id.clone(), info));
        })?;
        Ok(block)
    }

    fn read_loop(self: Arc<Self>, mut reader: File, retired: PipeReader, notify: Sender<Notice>) {
        let mut buf = vec![0u8; CHUNK];
        let mut told: Option<Instant> = None;
        // What viewers have to hear of, kept back while it comes in a flood.
        let mut held: Vec<Effect> = Vec::new();
        let mut sent: Option<Instant> = None;
        // Once retired, what is there already is read, for a moment.
        let mut until: Option<Instant> = None;
        loop {
            let wait = match until {
                Some(t) if Instant::now() > t => break,
                Some(_) => Some(Duration::ZERO),
                None if held.is_empty() => None,
                None => Some(sent.map_or(Duration::ZERO, |t| EFFECTS_EVERY.saturating_sub(t.elapsed()))),
            };
            let (ready, closed) = readable(&reader, &retired, wait);
            if !held.is_empty() && (!ready || wait == Some(Duration::ZERO)) {
                sent = Some(Instant::now());
                let _ = notify.send(Notice::Effects(self.id.clone(), std::mem::take(&mut held)));
            }
            if !ready {
                if until.is_some() {
                    break;
                }
                if closed {
                    until = Some(Instant::now() + Duration::from_millis(200));
                }
                continue;
            }
            if closed && until.is_none() {
                until = Some(Instant::now() + Duration::from_millis(200));
            }
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if matches!(e.kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock) => continue,
                // EIO: every slave descriptor is closed.
                Err(_) => break,
            };
            let effects = self.ingest(&buf[..n]);
            // Others need to know that it prints, not how often.
            if told.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
                told = Some(Instant::now());
                let _ = notify.send(Notice::Output(self.id.clone()));
            }
            if !effects.is_empty() {
                let mut replies = Vec::new();
                for e in effects {
                    match e {
                        Effect::Reply(r) => replies.extend(r),
                        other => hold(&mut held, other),
                    }
                }
                if !replies.is_empty() {
                    // To a program that asks on and on and never reads.
                    if self.unread.load(Ordering::Relaxed) < MAX_UNREAD_REPLIES {
                        self.queue_input(replies);
                    }
                }
            }
        }
        if !held.is_empty() {
            let _ = notify.send(Notice::Effects(self.id.clone(), held));
        }
        {
            let mut inner = self.inner.lk();
            inner.model.finish();
            inner.eof = true;
        }
        self.exited.notify_all();
        let _ = notify.send(Notice::Eof(self.id.clone()));
    }

    /// Appends output to the stream: ring, model, then every viewer, all
    /// under one lock so attach can never interleave with it.
    fn ingest(&self, bytes: &[u8]) -> Vec<Effect> {
        let mut inner = self.inner.lk();
        test_panic(bytes);
        let offset = inner.total;
        inner.total += bytes.len() as u64;
        inner.ring.extend(bytes);
        while inner.ring.len() > RING_CAP {
            let drop = inner.ring.len() - RING_CAP;
            inner.ring.drain(..drop);
            inner.ring_start += drop as u64;
        }
        let Inner { model, owner, .. } = &mut *inner;
        model.set_client(owner.as_deref());
        inner.model.advance(bytes);
        inner.last_output = Some(Instant::now());
        let frame = Frame::Data { sub: 0, offset, bytes: bytes.to_vec() };
        inner.subs.retain(|s| s.conn.send_data(s.sub, &frame));
        let effects = inner.model.take_effects();
        if effects.iter().any(|e| matches!(e, Effect::Cwd(_))) {
            inner.cwd_from = self.foreground_pgrp();
            inner.cwd_then = inner.cwd_from.and_then(pty::proc_cwd);
            inner.cwd_there = None;
        }
        effects
    }

    /// False when there is no program left to read it, or it has not read a
    /// lot already.
    pub fn write_input(&self, bytes: Vec<u8>) -> bool {
        // Not the reports of a window that gets or loses the focus.
        if bytes != b"\x1b[I" && bytes != b"\x1b[O" {
            self.used.store(true, Ordering::Relaxed);
        }
        self.queue_input(bytes)
    }

    fn queue_input(&self, bytes: Vec<u8>) -> bool {
        {
            let inner = self.inner.lk();
            if inner.exit.is_some() && inner.eof {
                return false;
            }
        }
        if self.unread.load(Ordering::Relaxed) > MAX_UNREAD {
            return false;
        }
        let n = bytes.len();
        self.unread.fetch_add(n, Ordering::Relaxed);
        self.input.lk().as_ref().is_some_and(|tx| tx.send(bytes).is_ok())
    }

    /// Runs `f` with the PTY master, unless the block was retired.
    pub fn with_master<R>(&self, f: impl FnOnce(i32) -> R) -> Option<R> {
        self.master.lk().as_ref().map(|m| f(m.as_raw_fd()))
    }

    /// Where the program in the foreground is, or the shell when that one has
    /// just ended.
    pub fn proc_cwd(&self) -> Option<String> {
        self.foreground_pgrp().and_then(pty::proc_cwd).or_else(|| pty::proc_cwd(self.pid))
    }

    pub fn foreground_pgrp(&self) -> Option<i32> {
        self.with_master(pty::foreground_pgrp).flatten()
    }

    /// Ring bytes in `[from, total)`, if still retained.
    fn ring_from(inner: &Inner, from: u64) -> Option<Vec<u8>> {
        if from < inner.ring_start || from > inner.total {
            return None;
        }
        let skip = (from - inner.ring_start) as usize;
        Some(inner.ring.iter().skip(skip).copied().collect())
    }

    /// Subscribes a viewer. Sends either the retained bytes after `resume`
    /// or a snapshot plus the bytes after its offset. Returns attach info.
    pub fn attach(&self, conn: &Arc<ConnOut>, sub: u32, client: &str, resume: Option<(&str, u64)>, pref: Option<(u16, u16, u16, u16)>) -> Value {
        let mut inner = self.inner.lk();
        // Not what was printed for another width than the viewer's: it would
        // wrap elsewhere there, and be drawn over the wrong rows. One that does
        // not have the size saw the same before.
        let same_cols = pref.is_none_or(|(c, ..)| c == inner.model.cols());
        let others = inner.owner.as_deref().is_some_and(|o| o != client);
        let resume = resume.filter(|(_, at)| *at == inner.total || *at >= inner.sized_at && same_cols || *at > inner.sized_at && others);
        // A size given here counts as reporting one: an owner's (or the first
        // viewer's) size applies before the snapshot, so it is taken at the
        // size this viewer will draw.
        if let Some((c, r, w, h)) = pref {
            if inner.owner.is_none() {
                inner.owner = Some(client.to_string());
            }
            if inner.owner.as_deref() == Some(client) {
                self.apply_size(&mut inner, c, r, (w, h));
            }
        }
        let resumed = match resume {
            Some((generation, offset)) if generation == self.generation => Self::ring_from(&inner, offset).map(|b| (offset, b)),
            _ => None,
        };
        let (cols, rows) = (inner.model.cols(), inner.model.rows());
        let mut info = json!({
            "sub": sub, "block": self.id, "generation": self.generation,
            "cols": cols, "rows": rows, "total": inner.total, "owner": inner.owner,
        });
        match resumed {
            Some((offset, bytes)) => {
                info["mode"] = json!("resume");
                info["offset"] = json!(offset);
                conn.send_ordered(event_frame("terminal.attached", &info));
                for (i, c) in bytes.chunks(CHUNK).enumerate() {
                    conn.send_catch_up(Frame::Data { sub, offset: offset + (i * CHUNK) as u64, bytes: c.to_vec() });
                }
            }
            None => {
                let at = inner.model.applied();
                info["mode"] = json!("snapshot");
                info["offset"] = json!(at);
                conn.send_ordered(event_frame("terminal.attached", &info));
                // Well under the frame limit.
                let mut bytes = inner.model.snapshot_within(SNAPSHOT_BYTES);
                bytes.extend(inner.model.unfinished().unwrap_or_default());
                conn.send_catch_up(Frame::Snapshot { sub, offset: at, bytes });
                if let Some(tail) = Self::ring_from(&inner, at) {
                    if !tail.is_empty() {
                        conn.send_catch_up(Frame::Data { sub, offset: at, bytes: tail });
                    }
                }
            }
        }
        inner.subs.push(Sub { conn: conn.clone(), sub, client: client.to_string(), pref });
        info
    }

    pub fn detach(&self, conn_id: u64, sub: Option<u32>) -> bool {
        let mut inner = self.inner.lk();
        let before = inner.subs.len();
        inner.subs.retain(|s| !(s.conn.id == conn_id && sub.is_none_or(|x| x == s.sub)));
        before != inner.subs.len()
    }

    /// Applies a geometry to the PTY and the model, then tells every viewer
    /// in stream order.
    pub fn apply_size(&self, inner: &mut Inner, cols: u16, rows: u16, px: (u16, u16)) -> bool {
        let cols = cols.clamp(2, 1000);
        let rows = rows.clamp(1, 500);
        if (inner.model.cols(), inner.model.rows()) == (cols, rows) {
            return false;
        }
        self.with_master(|fd| pty::set_size(fd, cols, rows, cols.saturating_mul(px.0), rows.saturating_mul(px.1)));
        if cols != inner.model.cols() {
            inner.sized_at = inner.total;
        }
        inner.model.resize(cols, rows);
        inner.model.set_cell_size(px.0, px.1);
        let owner = inner.owner.clone();
        let total = inner.total;
        for s in &inner.subs {
            s.conn.send_ordered(event_frame(
                "terminal.resized",
                &json!({"sub": s.sub, "block": self.id, "cols": cols, "rows": rows, "owner": owner, "offset": total}),
            ));
        }
        true
    }

    /// Size ownership: the owner's preference wins. Returns true on change.
    pub fn set_owner_and_size(&self, client: &str) -> bool {
        let mut inner = self.inner.lk();
        inner.owner = Some(client.to_string());
        let pref = inner.subs.iter().find(|s| s.client == client).and_then(|s| s.pref);
        match pref {
            Some((c, r, w, h)) => self.apply_size(&mut inner, c, r, (w, h)),
            None => false,
        }
    }

    pub fn set_pref(&self, conn_id: u64, sub: u32, pref: (u16, u16, u16, u16)) -> (bool, Option<String>) {
        let mut inner = self.inner.lk();
        let mut client = None;
        for s in inner.subs.iter_mut() {
            if s.conn.id == conn_id && s.sub == sub {
                s.pref = Some(pref);
                client = Some(s.client.clone());
            }
        }
        let Some(client) = client else { return (false, inner.owner.clone()) };
        if inner.owner.is_none() {
            inner.owner = Some(client.clone());
        }
        let applied = inner.owner.as_deref() == Some(client.as_str()) && self.apply_size(&mut inner, pref.0, pref.1, (pref.2, pref.3));
        (applied, inner.owner.clone())
    }

    /// Releases ownership held by a departing client; the next viewer with
    /// a preference becomes owner.
    pub fn release_owner(&self, client: &str) {
        let mut inner = self.inner.lk();
        if inner.owner.as_deref() == Some(client) {
            let next = inner.subs.iter().find(|s| s.client != client && s.pref.is_some()).map(|s| (s.client.clone(), s.pref.unwrap()));
            inner.owner = next.as_ref().map(|n| n.0.clone());
            if let Some((_, (c, r, w, h))) = next {
                self.apply_size(&mut inner, c, r, (w, h));
            }
        }
    }

    pub fn resize_direct(&self, cols: u16, rows: u16) -> bool {
        let mut inner = self.inner.lk();
        self.apply_size(&mut inner, cols, rows, (8, 16))
    }

    /// Releases a retired terminal's PTY, writer thread, output ring and
    /// scrollback; its exit status and last screen stay available.
    pub fn release(&self) {
        // Dropping the sender ends the writer thread, which closes its fd.
        self.input.lk().take();
        self.master.lk().take();
        self.in_use.lk().take();
        let mut inner = self.inner.lk();
        inner.ring_start += inner.ring.len() as u64;
        inner.ring = VecDeque::new();
        inner.subs.clear();
        inner.model.drop_history();
    }

    /// Terminates the process group: SIGHUP, then SIGKILL after a grace.
    pub fn kill(self: &Arc<Self>) {
        self.kill_after(Duration::from_secs(3));
    }

    pub fn kill_after(self: &Arc<Self>, grace: Duration) {
        {
            let mut inner = self.inner.lk();
            if inner.reaped {
                return;
            }
            inner.killed = true;
        }
        unsafe {
            libc::kill(-self.pid, libc::SIGHUP);
            libc::kill(self.pid, libc::SIGHUP);
        }
        let b = self.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + grace;
            let mut inner = b.inner.lk();
            while !inner.reaped {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    unsafe {
                        libc::kill(-b.pid, libc::SIGKILL);
                        libc::kill(b.pid, libc::SIGKILL);
                    }
                    break;
                }
                // A panic in the reader poisons the lock; keep going so SIGKILL still happens
                inner = b.exited.wait_timeout(inner, left).unwrap_or_else(|e| e.into_inner()).0;
            }
        });
    }

    /// Waits until nothing has the terminal open any more (or timeout).
    pub fn wait_closed(&self, timeout: Duration) {
        drop(self.exited.wait_timeout_while(self.inner.lk(), timeout, |i| i.exit.is_none() || !i.eof));
    }

    /// Wait for the child to exit (or timeout).
    pub fn wait_exit(&self, timeout: Option<Duration>) -> Option<ExitInfo> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut inner = self.inner.lk();
        loop {
            if let Some(e) = &inner.exit {
                return Some(e.clone());
            }
            match deadline {
                Some(d) => {
                    let left = d.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return None;
                    }
                    inner = self.exited.wait_timeout(inner, left).unwrap_or_else(|e| e.into_inner()).0;
                }
                None => inner = self.exited.wait(inner).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }

    /// Once the program ended: waits a moment for its last output, which
    /// something it left running may hold open.
    pub fn wait_last_output(&self) {
        let inner = self.inner.lk();
        drop(self.exited.wait_timeout_while(inner, Duration::from_millis(200), |i| !i.eof));
    }

    /// The directory a shell reported, as long as that shell is there: one
    /// started inside another reports its own, and the first may never do. Nor
    /// when it went on without a word, as in `cd proj && vim`, or the
    /// directory has another name by now.
    pub fn reported_cwd(&self, inner: &mut Inner) -> Option<String> {
        let gone = |pg: i32| pg != self.pid && unsafe { libc::killpg(pg, 0) } < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if inner.cwd_from.is_some_and(gone) {
            inner.cwd_from = None;
            inner.model.cwd = None;
        }
        let now = inner.cwd_from.and_then(pty::proc_cwd).filter(|d| !d.ends_with(" (deleted)"));
        if inner.cwd_then.is_some() && now.is_some() && now != inner.cwd_then {
            return None;
        }
        let reported = inner.model.cwd.clone()?;
        // Only another path to it, a link or the old name, is asked for: a
        // network drive that is gone never answers.
        if now.is_some_and(|n| n != reported) && !*inner.cwd_there.get_or_insert_with(|| pty::reachable_dir(std::path::Path::new(&reported))) {
            return None;
        }
        Some(reported)
    }

    /// Metadata reported for this block. Sources are named because they can
    /// be absent or stale.
    pub fn info(&self) -> Value {
        let mut inner = self.inner.lk();
        let reported = self.reported_cwd(&mut inner);
        let fg = self.foreground_pgrp();
        let fg_name = fg.and_then(pty::proc_name);
        let first = if inner.exit.is_none() { pty::proc_name(self.pid) } else { None };
        let proc_cwd = if inner.exit.is_none() { self.proc_cwd() } else { None };
        json!({
            "id": self.id,
            "generation": self.generation,
            "created_ms": self.created_ms,
            "pid": self.pid,
            "start_time": self.start_time,
            "argv": self.spec.argv,
            "shell": self.spec.shell,
            "cols": inner.model.cols(),
            "rows": inner.model.rows(),
            "title": inner.model.title,
            "cwd": {"reported": reported, "process": proc_cwd},
            "process": {"foreground_pgrp": fg, "name": fg_name, "first": first},
            "status": inner.model.status.records(),
            "status_summary": inner.model.status.summary(),
            "owner": inner.owner,
            "viewers": inner.subs.len(),
            "exit": inner.exit,
            "killed": inner.killed,
            "eof": inner.eof,
            "output_bytes": inner.total,
            "idle_ms": inner.last_output.map(|t| t.elapsed().as_millis() as u64),
        })
    }
}

pub fn event_frame(name: &str, data: &Value) -> Frame {
    Frame::Json(json!({"type": "event", "event": name, "data": data}))
}
