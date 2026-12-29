//! Opt-in TCP listener for tailnet access. Every connection's identity is
//! resolved with `tailscale whois` for its peer address and checked against
//! the `allow` list; an empty list admits nobody. Identity is never taken
//! from anything the peer sends.
//!
//! `whois` on this machine's own address names the machine's owner, whoever
//! actually connected. So a connection from a local address must also come
//! from a socket owned by our own uid (looked up in /proc/net/tcp).

use crate::server::Server;
use crate::sync::Lock;
use hearth_core::proto::{self, Frame};
use serde_json::json;
use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Peers being identified at one time. More are turned away, so that nobody
/// can fill the server with threads before it knows who they are.
const MAX_UNKNOWN: usize = 32;
/// Refused peers being told why at one time. More are cut off without a word.
const MAX_REJECTED: usize = 32;
const REJECT_TIME: Duration = Duration::from_secs(2);
const WHOIS_TIMEOUT: Duration = Duration::from_secs(10);

/// Returns the tailnet login name for a peer address.
pub fn whois(cmd: &str, peer: &str, timeout: Duration) -> Result<String, String> {
    let mut child = Command::new(cmd)
        .args(["whois", "--json", peer])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {cmd}: {e}"))?;
    // The answer is far smaller than a pipe holds, so it can be read at the end.
    let deadline = Instant::now() + timeout;
    while child.try_wait().map_err(|e| format!("{cmd}: {e}"))?.is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{cmd} whois {peer} did not answer"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let out = child.wait_with_output().map_err(|e| format!("{cmd}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{cmd} whois {peer} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("bad whois output: {e}"))?;
    v["UserProfile"]["LoginName"].as_str().map(String::from).ok_or_else(|| "whois returned no LoginName".into())
}

/// True for loopback and for any address of this machine's interfaces.
pub fn is_local(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    if ip.is_loopback() {
        return true;
    }
    let mut found = false;
    unsafe {
        let mut ifs: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifs) != 0 {
            return true; // Can't tell: treat as local, which is the stricter path.
        }
        let mut cur = ifs;
        while !cur.is_null() {
            let a = (*cur).ifa_addr;
            if !a.is_null() {
                let addr = match (*a).sa_family as i32 {
                    libc::AF_INET => Some(IpAddr::V4(Ipv4Addr::from(u32::from_be((*(a as *const libc::sockaddr_in)).sin_addr.s_addr)))),
                    libc::AF_INET6 => Some(IpAddr::V6(Ipv6Addr::from((*(a as *const libc::sockaddr_in6)).sin6_addr.s6_addr))),
                    _ => None,
                };
                found |= addr == Some(ip);
            }
            cur = (*cur).ifa_next;
        }
        libc::freeifaddrs(ifs);
    }
    found
}

/// One `/proc/net/tcp{,6}` address ("0100007F:1F90"): 32-bit words in host order.
fn proc_addr(s: &str) -> Option<SocketAddr> {
    let (ip, port) = s.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let mut bytes = vec![];
    for i in (0..ip.len()).step_by(8) {
        bytes.extend(u32::from_str_radix(ip.get(i..i + 8)?, 16).ok()?.to_ne_bytes());
    }
    let ip = match bytes.len() {
        4 => IpAddr::from(<[u8; 4]>::try_from(bytes).ok()?),
        16 => IpAddr::from(<[u8; 16]>::try_from(bytes).ok()?),
        _ => return None,
    };
    Some(SocketAddr::new(ip.to_canonical(), port))
}

/// The uid owning the client end of a local connection `peer` -> `me`.
fn find_uid(table: &str, peer: SocketAddr, me: SocketAddr) -> Option<u32> {
    let norm = |a: SocketAddr| SocketAddr::new(a.ip().to_canonical(), a.port());
    let (peer, me) = (norm(peer), norm(me));
    table.lines().skip(1).find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        (f.len() > 7 && proc_addr(f[1])? == peer && proc_addr(f[2])? == me).then(|| f[7].parse().ok()).flatten()
    })
}

fn local_peer_uid(peer: SocketAddr, me: SocketAddr) -> Option<u32> {
    ["/proc/net/tcp", "/proc/net/tcp6"].iter().find_map(|f| find_uid(&std::fs::read_to_string(f).ok()?, peer, me))
}

pub fn authorize(server: &Server, peer: SocketAddr, me: SocketAddr) -> Result<String, String> {
    if is_local(peer.ip()) {
        let mine = unsafe { libc::getuid() };
        match local_peer_uid(peer, me) {
            Some(u) if u == mine => {}
            Some(u) => return Err(format!("connection from another local account (uid {u})")),
            None => return Err("cannot tell which local account opened this connection".into()),
        }
    }
    let s = server.lua.settings();
    let login = whois(&s.whois, &SocketAddr::new(peer.ip().to_canonical(), peer.port()).to_string(), WHOIS_TIMEOUT)?;
    if s.allow.iter().any(|a| a == &login) {
        Ok(login)
    } else {
        Err(format!("identity '{login}' is not in the allow list"))
    }
}

fn reject(mut stream: TcpStream, reason: String) {
    let end = Instant::now() + REJECT_TIME;
    let _ = stream.set_write_timeout(Some(REJECT_TIME));
    let _ = proto::write_frame(&mut stream, &Frame::Json(json!({"type": "reject", "code": "identity", "reason": reason})));
    let _ = stream.shutdown(std::net::Shutdown::Write);
    // Closing with the peer's hello unread would reset the connection, and the
    // peer would not see why. The time is for all of it, not for each read.
    let mut buf = [0; 4096];
    while let Some(left) = end.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
        let _ = stream.set_read_timeout(Some(left));
        if !matches!(stream.read(&mut buf), Ok(n) if n > 0) {
            break;
        }
    }
}

/// How long to wait before trying an address again: at login the tailnet may
/// not be up yet.
const RETRY: Duration = Duration::from_secs(3);

/// The open TCP listeners, kept in step with the configuration.
pub struct Listeners {
    /// From the command line, in addition to config.lua.
    fixed: Vec<String>,
    open: HashMap<String, (TcpListener, Arc<AtomicBool>)>,
    failed: HashMap<String, Instant>,
}

impl Listeners {
    pub fn new(fixed: Vec<String>) -> Listeners {
        Listeners { fixed, open: HashMap::new(), failed: HashMap::new() }
    }

    pub fn update(&mut self, server: &Arc<Server>) {
        let settings = server.lua.settings();
        for c in server.core.lk().clients.values().filter(|c| c.transport == "tcp") {
            if !settings.allow.iter().any(|a| c.principal.strip_prefix("tailscale:") == Some(a)) {
                c.conn.close("this login is no longer allowed");
            }
        }
        let mut wanted = settings.listen;
        wanted.extend(self.fixed.iter().cloned());
        let before = self.open.len();
        self.failed.retain(|a, _| wanted.contains(a));
        self.open.retain(|a, (l, closed)| {
            let keep = wanted.contains(a);
            if !keep {
                eprintln!("hearthd: no longer listening on {a}");
                closed.store(true, Ordering::Relaxed);
                // Ends the accept in the listener's thread.
                unsafe { libc::shutdown(l.as_raw_fd(), libc::SHUT_RDWR) };
            }
            keep
        });
        let mut changed = self.open.len() != before;
        for addr in wanted {
            if self.open.contains_key(&addr) || self.failed.get(&addr).is_some_and(|t| t.elapsed() < RETRY) {
                continue;
            }
            match listen(server.clone(), addr.strip_prefix("tcp:").unwrap_or(&addr)) {
                Ok(l) => {
                    self.failed.remove(&addr);
                    self.open.insert(addr, l);
                    changed = true;
                }
                Err(e) => {
                    if self.failed.insert(addr.clone(), Instant::now()).is_none() {
                        eprintln!("hearthd: listen {addr}: {e}; trying again");
                    }
                }
            }
        }
        if changed {
            *server.opts.listen.lk() = self.open.keys().cloned().collect();
        }
    }
}

fn listen(server: Arc<Server>, addr: &str) -> std::io::Result<(TcpListener, Arc<AtomicBool>)> {
    let l = TcpListener::bind(addr)?;
    let closed = Arc::new(AtomicBool::new(false));
    let open = (l.try_clone()?, closed.clone());
    eprintln!("hearthd: listening on tcp:{} (tailnet identity required)", l.local_addr()?);
    std::thread::Builder::new().name(format!("tcp-{addr}")).spawn(move || {
        let unknown = Arc::new(AtomicUsize::new(0));
        let rejected = Arc::new(AtomicUsize::new(0));
        for s in l.incoming() {
            if closed.load(Ordering::Relaxed) {
                break;
            }
            let Ok(s) = s else {
                // Out of file descriptors, most likely: do not spin.
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            if unknown.load(Ordering::Relaxed) >= MAX_UNKNOWN {
                continue;
            }
            unknown.fetch_add(1, Ordering::Relaxed);
            let (server, unknown, rejected) = (server.clone(), unknown.clone(), rejected.clone());
            std::thread::spawn(move || {
                hearth_core::conn::tune(&s);
                let who = match (s.peer_addr(), s.local_addr()) {
                    (Ok(peer), Ok(me)) => Some((peer, authorize(&server, peer, me))),
                    _ => None,
                };
                unknown.fetch_sub(1, Ordering::Relaxed);
                let Some((peer, who)) = who else { return };
                match who {
                    Ok(login) => {
                        let r = s.try_clone().unwrap();
                        let _ = s.set_write_timeout(Some(crate::conn::WRITE_TIMEOUT));
                        server.serve_stream(r, crate::conn::Outgoing(s), format!("tailscale:{login}"), "tcp");
                    }
                    Err(reason) => {
                        eprintln!("hearthd: rejected {peer}: {reason}");
                        if rejected.fetch_add(1, Ordering::Relaxed) < MAX_REJECTED {
                            reject(s, reason);
                        }
                        rejected.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            });
        }
    })?;
    Ok(open)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:D431 0100007F:1E15 01 00000000:00000000 00:00000000 00000000  1001        0 1 1
   1: 0100007F:1E15 0100007F:D431 01 00000000:00000000 00:00000000 00000000  1000        0 2 1
   2: 0100007F:D432 0100007F:1E15 01 00000000:00000000 00:00000000 00000000  1000        0 3 1
";
    const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0000000000000000FFFF00000100007F:D433 0000000000000000FFFF00000100007F:1E15 01 00000000:00000000 00:00000000 00000000  1002        0 4 1
";

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn finds_the_account_behind_a_local_connection() {
        let server = a("127.0.0.1:7701");
        assert_eq!(find_uid(TCP, a("127.0.0.1:54321"), server), Some(1001), "another account");
        assert_eq!(find_uid(TCP, a("127.0.0.1:54322"), server), Some(1000));
        assert_eq!(find_uid(TCP, a("127.0.0.1:1"), server), None);
        // A v6 listener sees v4-mapped peers.
        assert_eq!(find_uid(TCP6, a("[::ffff:127.0.0.1]:54323"), a("[::ffff:127.0.0.1]:7701")), Some(1002));
    }

    #[test]
    fn a_whois_that_hangs_is_given_up() {
        use std::os::unix::fs::PermissionsExt;
        let f = std::env::temp_dir().join(format!("hearth-whois-{}", std::process::id()));
        std::fs::write(&f, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o700)).unwrap();
        let t = Instant::now();
        let r = whois(f.to_str().unwrap(), "100.64.0.1:1", Duration::from_millis(200));
        let _ = std::fs::remove_file(&f);
        assert!(r.unwrap_err().contains("did not answer"));
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn local_addresses_are_recognised() {
        assert!(is_local("127.0.0.1".parse().unwrap()));
        assert!(is_local("::1".parse().unwrap()));
        assert!(is_local("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_local("203.0.113.9".parse().unwrap()), "TEST-NET-3 is never assigned here");
    }
}
