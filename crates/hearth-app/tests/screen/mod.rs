//! Real key presses and mouse clicks for the app: speaks the web socket the
//! Broadway display has for a browser.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SHIFT: i32 = 1;
pub const CTRL: i32 = 4;
pub const ALT: i32 = 8;

/// Position and size of each visible surface: windows and open menus.
type Surfaces = Arc<Mutex<BTreeMap<i32, ([i32; 4], bool)>>>;

pub struct Screen {
    out: Arc<Mutex<Out>>,
    surfaces: Surfaces,
    started: Instant,
}

/// The way to the display, and the number of its last command.
struct Out(TcpStream, i32);

/// The second word of every message is that number.
fn send(out: &Mutex<Out>, words: &[i32]) {
    let mut out = out.lock().unwrap();
    // One masked binary message; a mask of zero leaves it as it is.
    let mut m = vec![0x82, 0x80 | (words.len() * 4) as u8, 0, 0, 0, 0];
    words.iter().enumerate().for_each(|(i, w)| m.extend(if i == 1 { out.1 } else { *w }.to_be_bytes()));
    out.0.write_all(&m).unwrap();
}

fn message(s: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut all = vec![];
    loop {
        let mut head = [0; 2];
        s.read_exact(&mut head)?;
        let mut len = (head[1] & 0x7f) as usize;
        if len >= 126 {
            let mut more = vec![0; if len == 126 { 2 } else { 8 }];
            s.read_exact(&mut more)?;
            len = more.iter().fold(0, |n, b| n << 8 | *b as usize);
        }
        let start = all.len();
        all.resize(start + len, 0);
        s.read_exact(&mut all[start..])?;
        if head[0] & 0x80 != 0 {
            return Ok(all);
        }
    }
}

/// Follows the commands for a browser: answers what has to be answered.
fn follow(m: &[u8], surfaces: &Surfaces, out: &Mutex<Out>) {
    let mut at = 0;
    let mut take = |n: usize| {
        at += n;
        m[at - n..at].iter().rev().fold(0u32, |v, b| v << 8 | *b as u32) as i32
    };
    let mut left = m.len();
    while left > 0 {
        let op = take(1);
        out.lock().unwrap().1 = take(4);
        let mut used = 5;
        let mut surfaces = surfaces.lock().unwrap();
        let mut n16 = || {
            used += 2;
            take(2) as i16 as i32
        };
        match op {
            // The end of a grab, and below its start: a menu keeps the mouse
            // until it hears that it has let go.
            1 => send(out, &[10, 0, 0]),
            2 => {
                let id = n16();
                surfaces.insert(id, ([n16(), n16(), n16(), n16()], false));
            }
            3 | 4 => {
                let id = n16();
                surfaces.get_mut(&id).unwrap().1 = op == 3;
            }
            5 | 6 | 12 => drop(n16()),
            7 => drop(surfaces.remove(&n16())),
            8 => {
                let id = n16();
                used += 1;
                let has = take(1);
                let place = &mut surfaces.get_mut(&id).unwrap().0;
                for (i, bit) in [(0, 1), (1, 1), (2, 2), (3, 2)] {
                    if has & bit != 0 {
                        used += 2;
                        place[i] = take(2) as i16 as i32;
                    }
                }
                send(out, &[11, 0, 0, id, place[0], place[1], place[2], place[3]]);
            }
            9 => drop((n16(), n16())),
            0 => {
                n16();
                used += 1;
                take(1);
                send(out, &[9, 0, 0]);
            }
            13 => {
                take(4);
                let len = take(4) as usize;
                used += 8 + len;
                take(len);
            }
            14 => {
                take(4);
                used += 4;
            }
            15 => {
                n16();
                let len = take(4) as usize * 4;
                used += 4 + len;
                take(len);
            }
            16 => {
                let id = n16();
                used += 4;
                send(out, &[14, 0, 0, id, take(4)]);
            }
            _ => panic!("unknown display command {op}"),
        }
        left -= used;
    }
}

impl Screen {
    pub fn new(display: u32) -> Screen {
        let mut s = TcpStream::connect(("127.0.0.1", 8080 + display as u16)).unwrap();
        s.write_all(format!("GET /socket HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: broadway\r\nSec-WebSocket-Version: 13\r\nOrigin: http://127.0.0.1\r\n\r\n", 8080 + display).as_bytes()).unwrap();
        let mut head = vec![];
        while !head.ends_with(b"\r\n\r\n") {
            let mut b = [0];
            s.read_exact(&mut b).unwrap();
            head.push(b[0]);
        }
        assert!(head.starts_with(b"HTTP/1.1 101"), "{}", String::from_utf8_lossy(&head));
        let out = Arc::new(Mutex::new(Out(s.try_clone().unwrap(), 0)));
        let surfaces = Surfaces::default();
        let (o, su) = (out.clone(), surfaces.clone());
        std::thread::spawn(move || {
            while let Ok(m) = message(&mut s) {
                follow(&m, &su, &o);
            }
        });
        send(&out, &[12, 0, 0, 1400, 900, 1]);
        Screen { out, surfaces, started: Instant::now() }
    }

    fn input(&self, what: i32, args: &[i32]) {
        let ms = self.started.elapsed().as_millis() as i32 + 1;
        send(&self.out, &[&[what, 0, ms], args].concat());
        std::thread::sleep(Duration::from_millis(15));
    }

    /// Presses and releases a key, by X11 keysym (a character is its own).
    pub fn key(&self, sym: u32, mods: i32) {
        self.input(7, &[sym as i32, mods]);
        self.input(8, &[sym as i32, mods]);
    }

    /// Keys that come faster than the app draws.
    pub fn typed_at_once(&self, keys: &[(u32, i32)]) {
        let ms = self.started.elapsed().as_millis() as i32 + 1;
        for (sym, mods) in keys {
            send(&self.out, &[7, 0, ms, *sym as i32, *mods]);
            send(&self.out, &[8, 0, ms, *sym as i32, *mods]);
        }
    }

    pub fn text(&self, s: &str) {
        s.chars().for_each(|c| self.key(if c == '\n' { 0xff0d } else { c as u32 }, 0));
    }

    /// The visible surfaces, the oldest first.
    pub fn shown(&self) -> Vec<(i32, [i32; 4])> {
        self.surfaces.lock().unwrap().iter().filter(|(_, s)| s.1).map(|(id, s)| (*id, s.0)).collect()
    }

    /// Presses a button at one point of a surface and lets go at another.
    pub fn drag(&self, surface: i32, from: (i32, i32), to: (i32, i32), button: i32, mods: i32) {
        let [x, y, ..] = self.surfaces.lock().unwrap()[&surface].0;
        let at = |p: (i32, i32)| [surface, surface, x + p.0, y + p.1, p.0, p.1];
        let held = mods | 0x80 << button;
        self.input(0, &[&at(from)[..], &[mods, 0]].concat());
        self.input(2, &[&at(from)[..], &[mods]].concat());
        self.input(3, &[&at(from)[..], &[held, button]].concat());
        if from != to {
            let middle = ((from.0 + to.0) / 2, (from.1 + to.1) / 2);
            self.input(2, &[&at(middle)[..], &[held]].concat());
            self.input(2, &[&at(to)[..], &[held]].concat());
        }
        self.input(4, &[&at(to)[..], &[mods, button]].concat());
    }

    /// Presses the left button at the first point and goes on to the others, at
    /// the speed of a hand. Lets go at the last one, or not at all.
    pub fn drag_slowly(&self, surface: i32, points: &[(i32, i32)], mods: i32, let_go: bool) {
        let [x, y, ..] = self.surfaces.lock().unwrap()[&surface].0;
        let at = |p: (i32, i32)| [surface, surface, x + p.0, y + p.1, p.0, p.1];
        let held = mods | 0x80 << 1;
        self.input(2, &[&at(points[0])[..], &[mods]].concat());
        self.input(3, &[&at(points[0])[..], &[mods, 1]].concat());
        for p in points {
            self.input(2, &[&at(*p)[..], &[held]].concat());
            std::thread::sleep(Duration::from_millis(100));
        }
        if let_go {
            self.input(4, &[&at(points[points.len() - 1])[..], &[mods, 1]].concat());
        }
    }

    /// Turns the wheel, `up` or down.
    pub fn wheel(&self, surface: i32, at: (i32, i32), up: bool, steps: usize) {
        let [x, y, ..] = self.surfaces.lock().unwrap()[&surface].0;
        let at = [surface, surface, x + at.0, y + at.1, at.0, at.1];
        self.input(2, &[&at[..], &[0]].concat());
        (0..steps).for_each(|_| self.input(6, &[&at[..], &[0, !up as i32]].concat()));
    }

    pub fn click(&self, surface: i32, at: (i32, i32), button: i32, mods: i32) {
        self.drag(surface, at, at, button, mods);
    }
}
