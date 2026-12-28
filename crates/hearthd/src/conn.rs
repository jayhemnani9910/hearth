//! Per-connection outbound queue. Producers never block: terminal data
//! that does not fit marks the subscription lost (the viewer must
//! re-attach), and control frames that do not fit close the connection.

use crate::sync::Lock;
use hearth_core::proto::{self, Frame};
use serde_json::json;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

pub const QUEUE_FRAMES: usize = 4096;
/// Bytes of queued frames allowed per connection before overflow.
pub const QUEUE_BYTES: usize = 8 << 20;

pub struct ConnOut {
    pub id: u64,
    tx: SyncSender<Frame>,
    closed: AtomicBool,
    lost: Mutex<Vec<u32>>,
    queued: AtomicUsize,
    pub close_reason: Mutex<Option<String>>,
}

fn frame_len(f: &Frame) -> usize {
    match f {
        Frame::Data { bytes, .. } | Frame::Snapshot { bytes, .. } | Frame::Input { bytes, .. } => bytes.len() + 16,
        Frame::Json(_) => 256,
    }
}

impl ConnOut {
    pub fn new(id: u64) -> (Arc<ConnOut>, Receiver<Frame>) {
        Self::with_capacity(id, QUEUE_FRAMES)
    }

    pub fn with_capacity(id: u64, cap: usize) -> (Arc<ConnOut>, Receiver<Frame>) {
        let (tx, rx) = mpsc::sync_channel(cap);
        (Arc::new(ConnOut { id, tx, closed: AtomicBool::new(false), lost: Mutex::new(Vec::new()), queued: AtomicUsize::new(0), close_reason: Mutex::new(None) }), rx)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn close(&self, reason: &str) {
        let mut why = self.close_reason.lk();
        if !self.closed.swap(true, Ordering::Relaxed) {
            *why = Some(reason.to_string());
            // Wake the writer. When the queue is full it is awake already, and
            // says goodbye itself once the queue is empty (`run_writer`).
            let _ = self.tx.try_send(Self::close_frame(reason));
        }
    }

    fn close_frame(reason: &str) -> Frame {
        Frame::Json(json!({"type": "close", "reason": reason}))
    }

    /// Queues a frame of `n` counted bytes. Counted before sending: the writer
    /// can take the frame, and subtract it, before `try_send` returns here.
    fn queue(&self, frame: Frame, n: usize) -> Result<(), TrySendError<Frame>> {
        self.queued.fetch_add(n, Ordering::Relaxed);
        self.tx.try_send(frame).inspect_err(|_| {
            self.queued.fetch_sub(n, Ordering::Relaxed);
        })
    }

    /// Control/ordered frames. Overflow closes the connection.
    pub fn send_ordered(&self, frame: Frame) {
        if self.is_closed() {
            return;
        }
        let n = frame_len(&frame);
        // Snapshots may exceed the budget on their own; allow one at a time.
        if self.queued.load(Ordering::Relaxed) > QUEUE_BYTES {
            self.close("outbound queue overflow (slow client)");
            return;
        }
        match self.queue(frame, n) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => self.close("outbound queue overflow (slow client)"),
            Err(TrySendError::Disconnected(_)) => self.close("writer gone"),
        }
    }

    /// Terminal data for one subscription. Returns false when the
    /// subscription must be dropped (lost or connection closed).
    pub fn send_data(&self, sub: u32, frame: &Frame) -> bool {
        if self.is_closed() {
            return false;
        }
        let n = frame_len(frame);
        if self.queued.load(Ordering::Relaxed) + n > QUEUE_BYTES {
            self.lost.lk().push(sub);
            return false;
        }
        let f = match frame {
            Frame::Data { offset, bytes, .. } => Frame::Data { sub, offset: *offset, bytes: bytes.clone() },
            other => other.clone(),
        };
        match self.queue(f, n) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.lost.lk().push(sub);
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// Writer loop: drains the queue to the stream until closed.
    pub fn run_writer(self: Arc<Self>, rx: Receiver<Frame>, mut w: impl Write) {
        let mut buf = std::io::BufWriter::with_capacity(1 << 16, &mut w);
        let mut next = rx.recv().ok();
        while let Some(mut frame) = next {
            let mut said_close = false;
            // Coalesce queued frames into one write.
            let written = loop {
                if matches!(&frame, Frame::Json(v) if v["type"] == "close") {
                    said_close = true;
                } else {
                    self.queued.fetch_sub(frame_len(&frame), Ordering::Relaxed);
                }
                if let Err(e) = buf.write_all(&proto::encode(&frame)) {
                    break Err(e);
                }
                match rx.try_recv() {
                    Ok(f) => frame = f,
                    Err(_) => break Ok(()),
                }
            };
            let lost: Vec<u32> = std::mem::take(&mut *self.lost.lk());
            for sub in lost {
                let ev = Frame::Json(json!({"type": "event", "event": "terminal.lost", "data": {"sub": sub, "reason": "viewer queue overflow; re-attach for a fresh snapshot"}}));
                let _ = buf.write_all(&proto::encode(&ev));
            }
            if written.and_then(|()| buf.flush()).is_err() {
                self.close("write failed");
                break;
            }
            next = if said_close {
                None
            } else if self.is_closed() {
                // The close message is still to come, or did not fit.
                rx.try_recv().ok().or_else(|| Some(Self::close_frame(self.close_reason.lk().as_deref().unwrap_or("closed"))))
            } else {
                rx.recv().ok()
            };
        }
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
            while out.queued.load(Ordering::Relaxed) != 0 {
                assert!(std::time::Instant::now() < end, "{} bytes counted with nothing queued", out.queued.load(Ordering::Relaxed));
                std::thread::yield_now();
            }
        }
        out.close("done");
        w.join().unwrap();
    }

    /// A viewer whose queue is full still has to hear that it was cut off.
    #[test]
    fn a_full_queue_still_ends_with_the_close_message() {
        let (out, rx) = ConnOut::with_capacity(1, 2);
        for i in 0..3 {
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
