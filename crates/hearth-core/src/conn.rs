//! Blocking client connection used by the CLI and the desktop app.

use crate::paths;
use crate::proto::{self, Frame};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Unix(PathBuf),
    Tcp(String),
    /// Runs `ssh -T <dest> hearth proxy` and speaks the protocol over stdio.
    Ssh(String),
    /// Arbitrary command whose stdio is a hearth protocol stream.
    Command(Vec<String>),
}

impl Target {
    /// Parses `unix:/path`, `tcp:host:port`, `ssh:user@host`, or `local`.
    pub fn parse(s: &str) -> Result<Target, String> {
        if s == "local" || s.is_empty() {
            return Ok(Target::Unix(paths::socket_path()));
        }
        if let Some(p) = s.strip_prefix("unix:") {
            return Ok(Target::Unix(PathBuf::from(p)));
        }
        if let Some(a) = s.strip_prefix("tcp:") {
            return Ok(Target::Tcp(a.to_string()));
        }
        if let Some(d) = s.strip_prefix("ssh:") {
            // ssh would read "-oProxyCommand=..." as an option, not a host.
            if d.is_empty() || d.starts_with('-') {
                return Err(format!("bad ssh destination '{d}'"));
            }
            return Ok(Target::Ssh(d.to_string()));
        }
        if let Some(c) = s.strip_prefix("cmd:") {
            return Ok(Target::Command(c.split_whitespace().map(String::from).collect()));
        }
        Err(format!("unknown host address '{s}' (use local, unix:PATH, tcp:HOST:PORT or ssh:DEST)"))
    }

    pub fn describe(&self) -> String {
        match self {
            Target::Unix(p) => format!("unix:{}", p.display()),
            Target::Tcp(a) => format!("tcp:{a}"),
            Target::Ssh(d) => format!("ssh:{d}"),
            Target::Command(c) => format!("cmd:{}", c.join(" ")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        ApiError { code: code.to_string(), message: message.into() }
    }
}

/// Distinct connection failure classes shown to the user.
#[derive(Debug, Clone)]
pub enum ConnectError {
    NoServer(String),
    Unreachable(String),
    Rejected(String),
    Incompatible(String),
    Io(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::NoServer(m) => write!(f, "no server running: {m}"),
            ConnectError::Unreachable(m) => write!(f, "host unreachable: {m}"),
            ConnectError::Rejected(m) => write!(f, "connection rejected: {m}"),
            ConnectError::Incompatible(m) => write!(f, "incompatible server: {m}"),
            ConnectError::Io(m) => write!(f, "connection failed: {m}"),
        }
    }
}

impl std::error::Error for ConnectError {}

/// Output of one subscription that was received and not handled yet.
#[derive(Debug, Default)]
struct Backlog {
    bytes: AtomicUsize,
    lost: AtomicBool,
}

/// Bytes of terminal output, counted until they are dropped.
#[derive(Debug)]
pub struct Output {
    bytes: Vec<u8>,
    backlog: Arc<Backlog>,
}

impl Output {
    /// True when more came after this than the client wants to keep (see
    /// `limit_backlog`): a `terminal.lost` follows, so there is no use in
    /// showing it.
    pub fn is_stale(&self) -> bool {
        self.backlog.lost.load(Ordering::Relaxed)
    }
}

impl std::ops::Deref for Output {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.backlog.bytes.fetch_sub(self.bytes.len(), Ordering::Relaxed);
    }
}

#[derive(Debug)]
pub enum Incoming {
    Event(Value),
    Data { sub: u32, offset: u64, bytes: Output },
    Snapshot { sub: u32, offset: u64, bytes: Vec<u8> },
    Closed(String),
}

type Pending = Arc<Mutex<HashMap<u64, Sender<Result<Value, ApiError>>>>>;
type Waker = Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>;

pub struct Client {
    writer: Mutex<Box<dyn Write + Send>>,
    /// Ends when all is written, with `write_in_background`.
    written: Mutex<Option<Receiver<()>>>,
    pending: Pending,
    /// The reader thread has ended.
    ended: Arc<AtomicBool>,
    waker: Waker,
    max_backlog: Arc<AtomicUsize>,
    next_id: AtomicU64,
    pub welcome: Value,
    pub target: Target,
    /// Ends with the client.
    _helper: Option<Helper>,
    shutdown: Shutdown,
}

/// Hands over what is written to a thread.
struct Queue(Sender<Vec<u8>>);

impl Write for Queue {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.send(buf.to_vec()).map_err(|_| std::io::ErrorKind::BrokenPipe)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // The last keys are still sent, unless the link takes nothing.
        if let Some(w) = self.written.lock().unwrap().take() {
            *self.writer.lock().unwrap() = Box::new(std::io::sink());
            let _ = w.recv_timeout(Duration::from_millis(200));
        }
        (self.shutdown)();
    }
}

/// Sends small frames at once, and ends the connection about 30 s after the
/// other end vanished (sleep, a changed network) instead of hours later.
pub fn tune(s: &std::net::TcpStream) {
    use std::os::fd::AsRawFd;
    let _ = s.set_nodelay(true);
    let opts = [
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
        (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 15),
        (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 5),
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3),
        // The same for data that is never acknowledged, in ms.
        (libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, 30_000),
    ];
    for (level, name, v) in opts {
        let v: libc::c_int = v;
        unsafe { libc::setsockopt(s.as_raw_fd(), level, name, (&raw const v).cast(), size_of::<libc::c_int>() as libc::socklen_t) };
    }
}

type Shutdown = Arc<dyn Fn() + Send + Sync>;

/// How long a server reached over a socket may take to say hello. It may ask
/// `tailscale whois` first, which has 10 s.
const HANDSHAKE: Duration = Duration::from_secs(20);
/// Over ssh: someone may be typing a password.
const HANDSHAKE_SSH: Duration = Duration::from_secs(120);

/// The program (ssh) that carries a connection.
struct Helper {
    child: Arc<Mutex<Child>>,
    /// The last line it wrote to stderr, once it closed that.
    said: Mutex<Receiver<String>>,
}

impl Helper {
    /// Passes the program's messages on to our stderr and remembers the last,
    /// which says why a connection failed.
    fn new(mut child: Child) -> Helper {
        let (tx, said) = mpsc::channel();
        let err = child.stderr.take();
        std::thread::spawn(move || {
            let mut last = String::new();
            for l in err.into_iter().flat_map(|e| BufReader::new(e).split(b'\n').map_while(Result::ok)) {
                let l = String::from_utf8_lossy(&l).trim().to_string();
                let _ = writeln!(std::io::stderr(), "{l}");
                if !l.is_empty() {
                    last = l.chars().filter(|c| !c.is_control()).take(300).collect();
                }
            }
            let _ = tx.send(last);
        });
        Helper { child: Arc::new(Mutex::new(child)), said: Mutex::new(said) }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// What `hearth proxy --no-start` says when there is no server.
pub const NOT_RUNNING: &str = "no Hearth server is running";
/// The same as `--no-start`, for a proxy that is started by another command.
pub const NO_START_ENV: &str = "HEARTH_NO_START";

/// `start`: a proxy may start the server on its side.
fn open(target: &Target, start: bool) -> Result<(Box<dyn Read + Send>, Box<dyn Write + Send>, Option<Helper>, Shutdown), ConnectError> {
    match target {
        Target::Unix(path) => {
            if let Err(e) = paths::check_socket_owner(path) {
                return Err(if e.kind() == std::io::ErrorKind::NotFound {
                    ConnectError::NoServer(path.display().to_string())
                } else {
                    ConnectError::Rejected(e.to_string())
                });
            }
            let s = UnixStream::connect(path).map_err(|e| match e.kind() {
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound => {
                    ConnectError::NoServer(path.display().to_string())
                }
                _ => ConnectError::Io(e.to_string()),
            })?;
            let r = s.try_clone().map_err(|e| ConnectError::Io(e.to_string()))?;
            let sd = s.try_clone().map_err(|e| ConnectError::Io(e.to_string()))?;
            Ok((Box::new(r), Box::new(s), None, Arc::new(move || {
                let _ = sd.shutdown(std::net::Shutdown::Both);
            })))
        }
        Target::Tcp(addr) => {
            use std::net::ToSocketAddrs;
            let addrs: Vec<_> = addr
                .to_socket_addrs()
                .map_err(|e| ConnectError::Unreachable(format!("{addr}: {e}")))?
                .collect();
            let mut last = None;
            for a in addrs {
                match std::net::TcpStream::connect_timeout(&a, Duration::from_secs(5)) {
                    Ok(s) => {
                        tune(&s);
                        let r = s.try_clone().map_err(|e| ConnectError::Io(e.to_string()))?;
                        let sd = s.try_clone().map_err(|e| ConnectError::Io(e.to_string()))?;
                        return Ok((Box::new(r), Box::new(s), None, Arc::new(move || {
                            let _ = sd.shutdown(std::net::Shutdown::Both);
                        })));
                    }
                    Err(e) => last = Some(e),
                }
            }
            Err(ConnectError::Unreachable(format!("{addr}: {}", last.map(|e| e.to_string()).unwrap_or("no address".into()))))
        }
        // An older hearth there ignores the option.
        Target::Ssh(dest) => open(&Target::Command([
            "ssh".into(),
            "-T".into(),
            "-o".into(),
            "ServerAliveInterval=15".into(),
            "-o".into(),
            "ConnectTimeout=10".into(),
            "--".into(),
            dest.clone(),
            "hearth".into(),
            "proxy".into(),
        ].into_iter().chain((!start).then(|| "--no-start".into())).collect()), start),
        Target::Command(argv) => {
            let (prog, args) = argv.split_first().ok_or(ConnectError::Io("empty command".into()))?;
            let mut child = Command::new(prog)
                .args(args)
                .envs((!start).then_some((NO_START_ENV, "1")))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| ConnectError::Unreachable(format!("{prog}: {e}")))?;
            let r = child.stdout.take().unwrap();
            let w = child.stdin.take().unwrap();
            let helper = Helper::new(child);
            let child = helper.child.clone();
            Ok((Box::new(r), Box::new(w), Some(helper), Arc::new(move || {
                let _ = child.lock().unwrap().kill();
            })))
        }
    }
}

impl Client {
    /// Connects and negotiates. Returns the client and its incoming stream
    /// of events and terminal data.
    pub fn connect(target: &Target, kind: &str, name: &str) -> Result<(Client, Receiver<Incoming>), ConnectError> {
        let limit = if matches!(target, Target::Ssh(_) | Target::Command(_)) { HANDSHAKE_SSH } else { HANDSHAKE };
        Client::connect_within(limit, target, kind, name, true)
    }

    /// Like `connect`, but a server that is not running stays so, also at the
    /// other end of ssh: `NoServer`.
    pub fn connect_running(target: &Target, kind: &str, name: &str) -> Result<(Client, Receiver<Incoming>), ConnectError> {
        let limit = if matches!(target, Target::Ssh(_) | Target::Command(_)) { HANDSHAKE_SSH } else { HANDSHAKE };
        Client::connect_within(limit, target, kind, name, false)
    }

    fn connect_within(limit: Duration, target: &Target, kind: &str, name: &str, start: bool) -> Result<(Client, Receiver<Incoming>), ConnectError> {
        let (r, w, helper, shutdown) = open(target, start)?;
        let mut reader = BufReader::with_capacity(1 << 16, r);
        let mut writer: Box<dyn Write + Send> = Box::new(BufWriter::new(w));
        let hello = json!({
            "type": "hello",
            "protocol": proto::PROTOCOL,
            "min_version": proto::PROTOCOL_VERSION,
            "max_version": proto::PROTOCOL_VERSION,
            "client": {"kind": kind, "name": name, "version": env!("CARGO_PKG_VERSION")},
        });
        // A failed write means the other end is gone; reading says why.
        let _ = proto::write_frame(&mut writer, &Frame::Json(hello));
        let (answered, waiting) = mpsc::channel::<()>();
        let give_up = shutdown.clone();
        let late = Arc::new(AtomicBool::new(false));
        let late2 = late.clone();
        std::thread::spawn(move || {
            if waiting.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
                late2.store(true, Ordering::Relaxed);
                give_up();
            }
        });
        let first = proto::read_frame(&mut reader);
        drop(answered);
        if late.load(Ordering::Relaxed) {
            return Err(ConnectError::Unreachable(format!("no answer in {} s", limit.as_secs())));
        }
        let welcome = match first {
            Ok(Some(Frame::Json(v))) => v,
            Ok(Some(_)) => return Err(ConnectError::Incompatible("unexpected first frame".into())),
            Ok(None) => {
                let why = helper.as_ref().and_then(|h| h.said.lock().unwrap().recv_timeout(Duration::from_secs(1)).ok()).filter(|l| !l.is_empty());
                return Err(match why {
                    Some(l) if l.ends_with(NOT_RUNNING) => ConnectError::NoServer("the other side".into()),
                    Some(l) => ConnectError::Unreachable(l),
                    None => ConnectError::Rejected("server closed the connection during handshake".into()),
                });
            }
            Err(e) => return Err(ConnectError::Incompatible(e.to_string())),
        };
        match welcome["type"].as_str() {
            Some("welcome") => {}
            Some("reject") => {
                let reason = welcome["reason"].as_str().unwrap_or("rejected").to_string();
                return Err(if welcome["code"] == "version" { ConnectError::Incompatible(reason) } else { ConnectError::Rejected(reason) });
            }
            _ => return Err(ConnectError::Incompatible("not a hearth server".into())),
        }
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel();
        let p2 = pending.clone();
        let ended = Arc::new(AtomicBool::new(false));
        let e2 = ended.clone();
        let waker: Waker = Arc::default();
        let w2 = waker.clone();
        let max_backlog = Arc::new(AtomicUsize::new(usize::MAX));
        let max = max_backlog.clone();
        let mut backlogs: HashMap<u32, Arc<Backlog>> = HashMap::new();
        let wake = move || {
            if let Some(f) = &*w2.lock().unwrap() {
                f();
            }
        };
        std::thread::Builder::new()
            .name("hearth-conn-reader".into())
            .spawn(move || {
                let reason = loop {
                    match proto::read_frame(&mut reader) {
                        Ok(Some(Frame::Json(v))) => match v["type"].as_str() {
                            Some("response") => {
                                let id = v["id"].as_u64().unwrap_or(0);
                                if let Some(s) = p2.lock().unwrap().remove(&id) {
                                    let res = if v["ok"].as_bool() == Some(true) {
                                        Ok(v["result"].clone())
                                    } else {
                                        Err(ApiError {
                                            code: v["error"]["code"].as_str().unwrap_or("failed").into(),
                                            message: v["error"]["message"].as_str().unwrap_or("").into(),
                                        })
                                    };
                                    let _ = s.send(res);
                                }
                            }
                            // A caller that stopped reading events can still make calls.
                            Some("event") => {
                                let _ = tx.send(Incoming::Event(v));
                            }
                            Some("close") => break v["reason"].as_str().unwrap_or("closed by server").to_string(),
                            _ => {}
                        },
                        Ok(Some(Frame::Data { sub, offset, bytes })) => {
                            let backlog = backlogs.entry(sub).or_default();
                            if backlog.lost.load(Ordering::Relaxed) {
                                continue;
                            }
                            let n = backlog.bytes.fetch_add(bytes.len(), Ordering::Relaxed) + bytes.len();
                            let _ = tx.send(Incoming::Data { sub, offset, bytes: Output { bytes, backlog: backlog.clone() } });
                            if n > max.load(Ordering::Relaxed) {
                                // As the server does when its own queue is full.
                                backlog.lost.store(true, Ordering::Relaxed);
                                let _ = tx.send(Incoming::Event(json!({"type": "event", "event": "terminal.lost", "data": {"sub": sub, "reason": "slow viewer"}})));
                            }
                        }
                        Ok(Some(Frame::Snapshot { sub, offset, bytes })) => {
                            let _ = tx.send(Incoming::Snapshot { sub, offset, bytes });
                        }
                        Ok(Some(Frame::Input { .. })) => {}
                        Ok(None) => break "server closed the connection".to_string(),
                        Err(e) => break format!("stream error: {e}"),
                    }
                    wake();
                };
                e2.store(true, Ordering::SeqCst);
                for (_, s) in p2.lock().unwrap().drain() {
                    let _ = s.send(Err(ApiError::new("disconnected", reason.clone())));
                }
                let _ = tx.send(Incoming::Closed(reason));
                wake();
            })
            .expect("spawn reader");
        Ok((
            Client {
                writer: Mutex::new(writer),
                written: Mutex::default(),
                pending,
                ended,
                waker,
                max_backlog,
                next_id: AtomicU64::new(1),
                welcome,
                target: target.clone(),
                _helper: helper,
                shutdown,
            },
            rx,
        ))
    }

    /// Calls `f` (on the reader thread) after each incoming message or
    /// response, so a GUI can sleep until there is something to handle.
    pub fn set_waker(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.waker.lock().unwrap() = Some(Box::new(f));
    }

    /// Gives up a subscription with more than `bytes` of output waiting to be
    /// handled: it gets `terminal.lost`, as from the server, and has to attach
    /// again. Without this a slow reader keeps everything in memory.
    pub fn limit_backlog(&self, bytes: usize) {
        self.max_backlog.store(bytes, Ordering::Relaxed);
    }

    /// From now on sending never waits for the link, however slow: for a GUI,
    /// which would stand still during a large paste.
    pub fn write_in_background(&self) {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let (done, written) = mpsc::channel();
        let mut link = std::mem::replace(&mut *self.writer.lock().unwrap(), Box::new(BufWriter::new(Queue(tx))));
        *self.written.lock().unwrap() = Some(written);
        std::thread::spawn(move || {
            let _done = done;
            for b in rx {
                if link.write_all(&b).and_then(|()| link.flush()).is_err() {
                    break;
                }
            }
        });
    }

    fn send(&self, frame: &Frame) -> Result<(), ApiError> {
        proto::write_frame(&mut *self.writer.lock().unwrap(), frame).map_err(|e| ApiError::new("disconnected", e.to_string()))
    }

    /// Sends a request and returns a receiver for its response.
    pub fn call_async(&self, method: &str, params: Value) -> Receiver<Result<Value, ApiError>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx.clone());
        let req = json!({"type": "request", "id": id, "method": method, "params": params});
        let gone = || self.ended.load(Ordering::SeqCst).then(|| ApiError::new("disconnected", "connection closed"));
        // Nobody answers once the reader has ended, even if this can be sent.
        if let Err(e) = gone().map_or_else(|| self.send(&Frame::Json(req)), Err) {
            self.pending.lock().unwrap().remove(&id);
            let _ = tx.send(Err(e));
        }
        rx
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, ApiError> {
        self.call_async(method, params)
            .recv()
            .unwrap_or_else(|_| Err(ApiError::new("disconnected", "connection closed")))
    }

    pub fn call_timeout(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, ApiError> {
        match self.call_async(method, params).recv_timeout(timeout) {
            Ok(r) => r,
            Err(_) => Err(ApiError::new(proto::code::TIMEOUT, format!("no response to {method}"))),
        }
    }

    /// Whether a server refused a call only because it does not know this
    /// parameter: it is older, and may do without.
    pub fn is_unknown_parameter(e: &ApiError, name: &str) -> bool {
        e.message.contains(&format!("unknown parameter '{name}'"))
    }

    pub fn send_input(&self, sub: u32, seq: u64, bytes: &[u8]) -> Result<(), ApiError> {
        self.send(&Frame::Input { sub, seq, bytes: bytes.to_vec() })
    }
}

fn find_daemon() -> PathBuf {
    if let Some(p) = std::env::var_os("HEARTHD") {
        return PathBuf::from(p);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let c = dir.join("hearthd");
            if c.exists() {
                return c;
            }
        }
    }
    PathBuf::from("hearthd")
}

/// Ensures a personal server is listening on the default socket, starting
/// one in the background when needed. Returns true if it was started.
pub fn ensure_local_server() -> Result<bool, ConnectError> {
    let sock = paths::socket_path();
    if UnixStream::connect(&sock).is_ok() {
        return Ok(false);
    }
    // The service is the user's own server, not one for a test or another place.
    let unit_started = std::env::var_os("HEARTH_SOCKET").is_none()
        && paths::is_default_server()
        && Command::new("systemctl")
            .args(["--user", "start", "hearth.service"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    if !unit_started {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new(find_daemon());
        cmd.arg("--auto-exit").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(|e| ConnectError::NoServer(format!("cannot start hearthd: {e}")))?;
        // Reap it if it exits while this process is still running.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if UnixStream::connect(&sock).is_ok() {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(ConnectError::NoServer(format!("server did not start at {}", sock.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_that_never_answers_is_given_up_on() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ssh = Target::Command(vec!["sleep".into(), "30".into()]);
        for t in [Target::Tcp(l.local_addr().unwrap().to_string()), ssh] {
            let t0 = std::time::Instant::now();
            match Client::connect_within(Duration::from_secs(1), &t, "app", "t", true) {
                Err(ConnectError::Unreachable(m)) => assert_eq!(m, "no answer in 1 s"),
                Err(e) => panic!("{e}"),
                Ok(_) => panic!("connected"),
            }
            assert!(t0.elapsed() < Duration::from_secs(5));
        }
    }

    #[test]
    fn an_ssh_destination_cannot_be_an_option() {
        assert!(Target::parse("ssh:-oProxyCommand=touch /tmp/x").is_err());
        assert!(Target::parse("ssh:").is_err());
        assert!(matches!(Target::parse("ssh:me@box"), Ok(Target::Ssh(d)) if d == "me@box"));
    }
}
