//! Per-connection outbound queue. Producers never block: terminal data
//! that does not fit marks the subscription lost (the viewer must
//! re-attach), and control frames that do not fit close the connection.

use crate::sync::Lock;
use hearth_core::proto::{self, Frame};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

/// Frames that may wait per connection.
pub const QUEUE_FRAMES: usize = 16384;
/// Bytes of queued frames allowed per connection before overflow.
pub const QUEUE_BYTES: usize = 8 << 20;
/// Of these, what live output may take: all that waits is sent before the next
/// answer, 8 s at 1 Mbit/s. Output behind a snapshot waits for that as well,
/// and may take as much more: given up, it would only ask for the next one.
pub const LIVE_BYTES: usize = 1 << 20;
const ROOM_BEHIND: usize = 4 << 20;
/// Bytes of attach replies (snapshots, resumed output) allowed on top: a window
/// asks for every pane of a tab at once, and may be on a slow link.
pub const CATCH_UP_BYTES: usize = 128 << 20;
/// To set on the sockets of viewers.
pub const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// A queued frame; `catch_up` says which of the two counts it is in.
pub struct Queued {
    frame: Frame,
    catch_up: bool,
}

/// What waits to be sent, or is being sent.
#[derive(Default)]
struct Waiting {
    frames: usize,
    /// Bytes of live output and control frames, and of what was asked for.
    live: usize,
    catch_up: usize,
    /// Bytes that were asked for, less the live output sent since: what may
    /// wait for them.
    ahead: usize,
    /// Bytes and frames of live output of each subscription.
    subs: HashMap<u32, (usize, usize)>,
}

impl Waiting {
    /// Whether live output of `n` bytes is too much. The subscription that has
    /// most waiting pays, not a quiet one beside it, as long as there is room.
    fn too_much(&self, sub: u32, n: usize) -> bool {
        // Below what closes the connection: there is always room for control
        // frames, however short the pieces are that a program writes.
        let (most, frames) = (QUEUE_BYTES - LIVE_BYTES, QUEUE_FRAMES / 4 * 3);
        if self.frames > 0 && (self.live + n > most || self.frames >= frames) {
            return true;
        }
        let mine = self.subs.get(&sub).copied().unwrap_or_default();
        self.live + n > LIVE_BYTES + self.ahead && mine.0 > 0 && self.subs.values().all(|s| s.0 <= mine.0)
            || self.frames >= QUEUE_FRAMES / 2 && mine.1 > 0 && self.subs.values().all(|s| s.1 <= mine.1)
    }

    fn sent(&mut self, frame: &Frame, catch_up: bool) {
        let n = frame_len(frame);
        self.frames -= 1;
        if catch_up {
            self.catch_up -= n;
        } else {
            self.live -= n;
            self.ahead = self.ahead.saturating_sub(n);
            if let Frame::Data { sub, .. } = frame && let Some(s) = self.subs.get_mut(sub) {
                (s.0, s.1) = (s.0 - n, s.1 - 1);
                if s.1 == 0 {
                    self.subs.remove(sub);
                }
            }
        }
        if self.frames == 0 {
            self.ahead = 0;
        }
    }
}

pub struct ConnOut {
    pub id: u64,
    tx: Sender<Queued>,
    closed: AtomicBool,
    waiting: Mutex<Waiting>,
    pub close_reason: Mutex<Option<String>>,
    /// Everything was written, the goodbye too, or never will be.
    pub finished: AtomicBool,
}

fn frame_len(f: &Frame) -> usize {
    match f {
        Frame::Data { bytes, .. } | Frame::Snapshot { bytes, .. } | Frame::Input { bytes, .. } => bytes.len() + 16,
        Frame::Json(v) => json_len(v),
    }
}

/// About the size of a message.
fn json_len(v: &Value) -> usize {
    match v {
        Value::String(s) => s.len() + 16,
        Value::Array(a) => a.iter().map(json_len).sum::<usize>() + 16,
        Value::Object(o) => o.iter().map(|(k, v)| k.len() + json_len(v)).sum::<usize>() + 16,
        _ => 16,
    }
}

/// Goes on when a write times out (`WRITE_TIMEOUT`), until the connection is
/// closed: a viewer that was stopped would hold it for ever.
struct Patient<'a, W: Write>(W, &'a ConnOut);

impl<W: Write> Write for Patient<'_, W> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        loop {
            match self.0.write(b) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && !self.1.is_closed() => {}
                r => return r,
            }
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// The writing end of a socket. The connection ends with its last message,
/// also when the other side goes on.
pub struct Outgoing<S: Write + std::os::fd::AsRawFd>(pub S);

impl<S: Write + std::os::fd::AsRawFd> Write for Outgoing<S> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl<S: Write + std::os::fd::AsRawFd> Drop for Outgoing<S> {
    fn drop(&mut self) {
        unsafe { libc::shutdown(self.0.as_raw_fd(), libc::SHUT_RDWR) };
    }
}

impl ConnOut {
    pub fn new(id: u64) -> (Arc<ConnOut>, Receiver<Queued>) {
        let (tx, rx) = mpsc::channel();
        (Arc::new(ConnOut { id, tx, closed: AtomicBool::new(false), waiting: Mutex::default(), close_reason: Mutex::new(None), finished: AtomicBool::new(false) }), rx)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn close(&self, reason: &str) {
        let mut why = self.close_reason.lk();
        if !self.closed.swap(true, Ordering::Relaxed) {
            *why = Some(reason.to_string());
            self.queue(&mut self.waiting.lk(), Frame::Json(json!({"type": "close", "reason": reason})), false);
        }
    }

    /// Returns false when nobody sends it any more.
    fn queue(&self, w: &mut Waiting, frame: Frame, catch_up: bool) -> bool {
        let n = frame_len(&frame);
        w.frames += 1;
        if catch_up {
            w.catch_up += n;
            w.ahead = (w.ahead + n).min(ROOM_BEHIND);
        } else {
            w.live += n;
        }
        self.tx.send(Queued { frame, catch_up }).is_ok()
    }

    /// Control/ordered frames. Overflow closes the connection.
    pub fn send_ordered(&self, frame: Frame) {
        self.send(frame, false);
    }

    /// Terminal state a viewer asked for by attaching. In order with the rest,
    /// but it does not use up the budget of live output.
    pub fn send_catch_up(&self, frame: Frame) {
        self.send(frame, true);
    }

    fn send(&self, frame: Frame, catch_up: bool) {
        if self.is_closed() {
            return;
        }
        // Answers were asked for as well, and can be as large.
        let catch_up = catch_up || matches!(&frame, Frame::Json(v) if v["type"] == "response");
        let mut w = self.waiting.lk();
        let full = w.frames >= QUEUE_FRAMES || if catch_up { w.catch_up > CATCH_UP_BYTES } else { w.live > QUEUE_BYTES };
        let failed = if full { "outbound queue overflow (slow client)" } else if !self.queue(&mut w, frame, catch_up) { "writer gone" } else { return };
        drop(w);
        self.close(failed);
    }

    /// Terminal data for one subscription. Returns false when the
    /// subscription must be dropped (lost or connection closed).
    pub fn send_data(&self, sub: u32, frame: &Frame) -> bool {
        if self.is_closed() {
            return false;
        }
        let n = frame_len(frame);
        let mut w = self.waiting.lk();
        if w.too_much(sub, n) {
            let lost = json!({"type": "event", "event": "terminal.lost", "data": {"sub": sub, "reason": "viewer queue overflow; re-attach for a fresh snapshot"}});
            self.queue(&mut w, Frame::Json(lost), false);
            return false;
        }
        let f = match frame {
            Frame::Data { offset, bytes, .. } => Frame::Data { sub, offset: *offset, bytes: bytes.clone() },
            other => other.clone(),
        };
        let mine = w.subs.entry(sub).or_default();
        (mine.0, mine.1) = (mine.0 + n, mine.1 + 1);
        self.queue(&mut w, f, false)
    }

    /// Writer loop: drains the queue to the stream until closed.
    pub fn run_writer(self: Arc<Self>, rx: Receiver<Queued>, w: impl Write) {
        let mut buf = std::io::BufWriter::with_capacity(1 << 16, Patient(w, &self));
        let mut next = rx.recv().ok();
        while let Some(Queued { mut frame, mut catch_up }) = next {
            let mut said_close = false;
            // Coalesce queued frames into one write.
            let written = loop {
                said_close |= matches!(&frame, Frame::Json(v) if v["type"] == "close");
                let mut bytes = proto::encode(&frame);
                if bytes.len() > proto::MAX_FRAME && let Frame::Json(v) = &frame && v["type"] == "response" {
                    // The other end would refuse it and hang up.
                    let error = json!({"code": "failed", "message": "the answer is too large"});
                    bytes = proto::encode(&Frame::Json(json!({"type": "response", "id": v["id"], "ok": false, "error": error})));
                }
                if let Err(e) = buf.write_all(&bytes) {
                    break Err(e);
                }
                self.waiting.lk().sent(&frame, catch_up);
                match rx.try_recv() {
                    Ok(q) => Queued { frame, catch_up } = q,
                    Err(_) => break Ok(()),
                }
            };
            if written.and_then(|()| buf.flush()).is_err() {
                self.close("write failed");
                break;
            }
            next = if said_close { None } else { rx.recv().ok() };
        }
        drop(buf);
        self.finished.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The byte count must return to zero, or a long-lived busy connection
    /// slowly runs out of budget and is closed.
    #[test]
    fn the_queued_byte_count_does_not_drift() {
        let (out, rx) = ConnOut::new(1);
        let o = out.clone();
        let w = std::thread::spawn(move || o.run_writer(rx, std::io::sink()));
        let data = Frame::Data { sub: 1, offset: 0, bytes: vec![b'x'; 1] };
        // Small bursts keep the writer caught up and waiting for the next frame.
        for _ in 0..10_000 {
            for _ in 0..5 {
                assert!(out.send_data(1, &data));
            }
            let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while out.waiting.lk().live != 0 {
                assert!(std::time::Instant::now() < end, "{} bytes counted with nothing queued", out.waiting.lk().live);
                std::thread::yield_now();
            }
        }
        out.close("done");
        w.join().unwrap();
    }

    /// A program that prints a letter at a time, for a viewer on a slow link,
    /// costs it that terminal and not the connection.
    #[test]
    fn short_pieces_of_output_leave_room_for_control_frames() {
        let (out, rx) = ConnOut::new(1);
        let mut sent = 0;
        while out.send_data(1, &Frame::Data { sub: 1, offset: 0, bytes: vec![b'x'] }) {
            sent += 1;
            assert!(sent < QUEUE_FRAMES, "all the room is taken");
        }
        for i in 0..1000 {
            out.send_ordered(Frame::Json(json!({"n": i})));
        }
        assert!(!out.is_closed(), "{:?}", out.close_reason.lk());
        out.close("done");
        out.clone().run_writer(rx, std::io::sink());
        let w = out.waiting.lk();
        assert_eq!((w.frames, w.live, w.subs.len()), (0, 0, 0));
    }

    /// All that waits is sent before the answer to Ctrl+C.
    #[test]
    fn live_output_waiting_for_a_slow_link_is_limited() {
        let (out, _rx) = ConnOut::new(1);
        let data = Frame::Data { sub: 1, offset: 0, bytes: vec![b'x'; 10_000] };
        let sent = (0..QUEUE_FRAMES).take_while(|_| out.send_data(1, &data)).count();
        assert!((90..=105).contains(&sent), "{sent} pieces of 10 kB");
    }

    /// Panes that attach on a slow link would else do so for ever.
    #[test]
    fn output_behind_a_snapshot_waits_for_it() {
        let (out, _rx) = ConnOut::new(1);
        let data = Frame::Data { sub: 1, offset: 0, bytes: vec![b'x'; 10_000] };
        let fits = || (0..QUEUE_FRAMES).take_while(|_| out.send_data(1, &data)).count();
        out.send_catch_up(Frame::Snapshot { sub: 1, offset: 0, bytes: vec![b's'; 3_000_000] });
        let sent = fits();
        assert!((380..=405).contains(&sent), "{sent} pieces of 10 kB");
        // However large it is, control frames have room.
        out.send_catch_up(Frame::Snapshot { sub: 1, offset: 0, bytes: vec![b's'; 30_000_000] });
        fits();
        for i in 0..1000 {
            out.send_ordered(Frame::Json(json!({"n": i})));
        }
        assert!(!out.is_closed(), "{:?}", out.close_reason.lk());
    }

    /// A flood in one pane does not cost the quiet ones beside it theirs.
    #[test]
    fn the_terminal_that_floods_a_slow_link_pays_for_it() {
        let (out, rx) = ConnOut::new(1);
        let line = |sub| Frame::Data { sub, offset: 0, bytes: vec![b'x'; 40] };
        for sub in [2, 3] {
            assert!(out.send_data(sub, &line(sub)));
        }
        let flood = Frame::Data { sub: 1, offset: 0, bytes: vec![b'y'; 10_000] };
        while out.send_data(1, &flood) {}
        for sub in [2, 3].repeat(500) {
            assert!(out.send_data(sub, &line(sub)), "{sub} pays");
        }
        // Told after its last piece.
        out.close("done");
        let mut bytes = Vec::new();
        out.run_writer(rx, &mut bytes);
        let mut r = &bytes[..];
        let mut seen = vec![];
        while let Ok(Some(f)) = proto::read_frame(&mut r) {
            seen.push(match f {
                Frame::Data { sub, .. } => sub,
                Frame::Json(v) if v["event"] == "terminal.lost" => 100 + v["data"]["sub"].as_u64().unwrap() as u32,
                _ => 0,
            });
        }
        let told = seen.iter().position(|x| *x == 101).expect("told");
        assert!(!seen[told..].contains(&1), "{told} of {}", seen.len());
        assert_eq!(seen.iter().filter(|x| **x > 100).count(), 1);
    }

    /// The same for many short pieces.
    #[test]
    fn the_terminal_with_most_pieces_waiting_pays() {
        let (out, _rx) = ConnOut::new(1);
        let piece = |sub| Frame::Data { sub, offset: 0, bytes: vec![b'x'] };
        assert!(out.send_data(2, &piece(2)));
        while out.send_data(1, &piece(1)) {}
        assert!((0..1000).all(|_| out.send_data(2, &piece(2))));
    }

    /// A viewer knows nothing yet of a terminal it is told it has lost, if that
    /// comes before the screen it asked for.
    #[test]
    fn a_terminal_is_lost_after_its_screen() {
        let (out, rx) = ConnOut::new(1);
        for sub in 0..QUEUE_FRAMES as u32 / 4 * 3 {
            out.send_data(sub, &Frame::Data { sub, offset: 0, bytes: vec![b'x'] });
        }
        let new = 1 << 20;
        out.send_catch_up(Frame::Snapshot { sub: new, offset: 0, bytes: vec![b's'; 10] });
        assert!(!out.send_data(new, &Frame::Data { sub: new, offset: 0, bytes: vec![b'x'] }));
        out.close("done");
        let order: Vec<_> = rx.try_iter().filter_map(|q| match q.frame {
            Frame::Snapshot { .. } => Some("screen"),
            Frame::Json(v) if v["event"] == "terminal.lost" => Some("lost"),
            _ => None,
        }).collect();
        assert_eq!(order, ["screen", "lost"]);
    }

    /// The room a snapshot made is gone when the output behind it is sent, also
    /// when there is always something waiting.
    #[test]
    fn answers_do_not_get_slower_with_every_snapshot() {
        let (out, rx) = ConnOut::new(1);
        out.send_catch_up(Frame::Snapshot { sub: 1, offset: 0, bytes: vec![b's'; 12_000_000] });
        let data = Frame::Data { sub: 1, offset: 0, bytes: vec![b'x'; 10_000] };
        let mut most = 0;
        for _ in 0..1000 {
            while out.send_data(1, &data) {}
            most = most.max(out.waiting.lk().live);
            let q = rx.recv().unwrap();
            out.waiting.lk().sent(&q.frame, q.catch_up);
        }
        assert!(most > 3_000_000, "{most}");
        assert!(out.waiting.lk().live <= LIVE_BYTES, "{}", out.waiting.lk().live);
    }

    /// Also when the snapshot has left the queue and is on its way.
    #[test]
    fn output_behind_a_snapshot_that_is_being_sent_waits_for_it() {
        struct Link(mpsc::Sender<()>, Receiver<()>);
        impl Write for Link {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.send(());
                let _ = self.1.recv();
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (out, rx) = ConnOut::new(1);
        let ((busy, is_busy), (go, may_go)) = (mpsc::channel(), mpsc::channel());
        out.send_catch_up(Frame::Snapshot { sub: 1, offset: 0, bytes: vec![b's'; 3_000_000] });
        let w = std::thread::spawn({
            let out = out.clone();
            move || out.run_writer(rx, Link(busy, may_go))
        });
        is_busy.recv().unwrap();
        let data = Frame::Data { sub: 1, offset: 0, bytes: vec![b'x'; 10_000] };
        let sent = (0..QUEUE_FRAMES).take_while(|_| out.send_data(1, &data)).count();
        assert!((380..=405).contains(&sent), "{sent} pieces of 10 kB");
        drop(go);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while out.waiting.lk().ahead != 0 {
            assert!(std::time::Instant::now() < end, "still counted");
            std::thread::yield_now();
        }
        out.close("done");
        w.join().unwrap();
    }

    /// A viewer whose queue is full still has to hear that it was cut off.
    #[test]
    fn a_full_queue_still_ends_with_the_close_message() {
        let (out, rx) = ConnOut::new(1);
        for i in 0..=QUEUE_FRAMES {
            out.send_ordered(Frame::Json(json!({"n": i})));
        }
        assert!(out.is_closed());
        let mut bytes = Vec::new();
        out.run_writer(rx, &mut bytes);
        let mut r = &bytes[..];
        let mut last = None;
        while let Ok(Some(f)) = proto::read_frame(&mut r) {
            last = Some(f);
        }
        let Some(Frame::Json(v)) = last else { panic!("nothing written") };
        assert_eq!(v["type"], "close");
        assert!(v["reason"].as_str().unwrap().contains("overflow"), "{v}");
    }
}
