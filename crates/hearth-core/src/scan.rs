//! Byte-level VT stream segmenter.
//!
//! Splits a terminal output stream into plain text and complete escape
//! sequences, and holds back any incomplete UTF-8 character or escape
//! sequence until it is finished. The daemon uses it to feed its terminal
//! model only at parser-safe boundaries (so a snapshot never sits inside a
//! sequence), and to observe OSC 7 / 133 / 7501, scroll regions and alternate
//! screen switches. The client uses it to strip terminal queries so that only
//! the server answers them.

/// Hard cap for bytes held back in an unfinished sequence. A program that
/// opens a string sequence and never terminates it must not grow memory
/// without bound; once exceeded the string is dropped, up to its end, or
/// passed on as it comes (`QueryFilter`). Large enough for a picture or a
/// copied file, and less than what the server keeps of the stream.
pub const MAX_HELD: usize = 3 << 20;
/// Bytes of a CSI/OSC/DCS body kept for interpretation.
const MAX_BODY: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seq {
    /// CSI: `private` is a leading `<`/`=`/`>`/`?`, `params` the parameter
    /// bytes, `inter` intermediate bytes, `fin` the final byte.
    Csi { private: Option<u8>, params: Vec<u8>, inter: Vec<u8>, fin: u8 },
    /// OSC payload without the introducer and terminator.
    Osc { body: Vec<u8>, overflow: bool },
    /// DCS / SOS / PM / APC: `kind` is the introducing byte (P, X, ^, _).
    Str { kind: u8, body: Vec<u8>, overflow: bool },
    /// Plain escape: intermediates and final byte (e.g. `ESC ( B`, `ESC c`).
    Esc { inter: Vec<u8>, fin: u8 },
}

impl Seq {
    /// Numeric CSI parameters (sub-parameters after `:` are dropped).
    pub fn csi_params(&self) -> Vec<u32> {
        match self {
            Seq::Csi { params, .. } => params
                .split(|b| *b == b';')
                .map(|p| {
                    let p = p.split(|b| *b == b':').next().unwrap_or(&[]);
                    std::str::from_utf8(p).ok().and_then(|s| s.parse().ok()).unwrap_or(0)
                })
                .collect(),
            _ => vec![],
        }
    }

    pub fn is_dec_mode(&self, set: bool, mode: u32) -> bool {
        matches!(self, Seq::Csi { private: Some(b'?'), inter, fin, .. }
            if inter.is_empty() && *fin == if set { b'h' } else { b'l' })
            && self.csi_params().contains(&mode)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    /// Text, C0 controls and color changes (SGR), which nobody here looks at.
    Text(Vec<u8>),
    /// A complete escape sequence and its raw bytes.
    Seq(Seq, Vec<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    Ground,
    Utf8 { left: u8 },
    Esc,
    EscInter,
    Csi,
    Osc,
    OscEsc,
    Str,
    StrEsc,
}

#[derive(Debug)]
pub struct Segmenter {
    st: St,
    /// Raw bytes of the sequence (or UTF-8 char) currently being collected.
    held: Vec<u8>,
    private: Option<u8>,
    params: Vec<u8>,
    inter: Vec<u8>,
    body: Vec<u8>,
    overflow: bool,
    str_kind: u8,
    /// In a string over the cap, whose bytes are thrown away.
    dropping: bool,
    /// They go out as text instead.
    pass_long: bool,
    text: Vec<u8>,
}

impl Default for Segmenter {
    fn default() -> Self {
        Self::new()
    }
}

impl Segmenter {
    pub fn new() -> Self {
        Segmenter {
            st: St::Ground,
            held: Vec::new(),
            private: None,
            params: Vec::new(),
            inter: Vec::new(),
            body: Vec::new(),
            overflow: false,
            str_kind: 0,
            dropping: false,
            pass_long: false,
            text: Vec::new(),
        }
    }

    /// Number of bytes currently held back (not yet emitted).
    pub fn held_len(&self) -> usize {
        if self.dropping { 0 } else { self.held.len() }
    }

    /// In a string that is being dropped: bytes that open such a string, for a
    /// terminal that starts here and has to skip the rest too.
    pub fn dropping(&self) -> Option<Vec<u8>> {
        self.dropping.then(|| match self.st {
            St::Osc => b"\x1b]99999;".to_vec(),
            St::OscEsc => b"\x1b]99999;\x1b".to_vec(),
            St::StrEsc => vec![0x1b, self.str_kind, 0x1b],
            _ => vec![0x1b, self.str_kind],
        })
    }

    pub fn at_ground(&self) -> bool {
        self.st == St::Ground
    }

    fn flush_text(&mut self, out: &mut Vec<Piece>) {
        if !self.text.is_empty() {
            out.push(Piece::Text(std::mem::take(&mut self.text)));
        }
    }

    fn reset_seq(&mut self) {
        self.private = None;
        self.params.clear();
        self.inter.clear();
        self.body.clear();
        self.overflow = false;
        self.dropping = false;
    }

    fn emit(&mut self, seq: Seq, out: &mut Vec<Piece>) {
        let held = std::mem::take(&mut self.held);
        if !self.dropping {
            self.flush_text(out);
            out.push(Piece::Seq(seq, held));
        } else if self.pass_long {
            self.text.extend_from_slice(&held);
        }
        self.reset_seq();
        self.st = St::Ground;
    }

    /// Abort the current sequence, releasing its bytes as text.
    fn abort(&mut self) {
        let held = std::mem::take(&mut self.held);
        if !self.dropping || self.pass_long {
            self.text.extend_from_slice(&held);
        }
        self.reset_seq();
        self.st = St::Ground;
    }

    fn push_body(&mut self, b: u8) {
        if self.body.len() < MAX_BODY {
            self.body.push(b);
        } else {
            self.overflow = true;
        }
    }

    /// Process bytes; complete pieces are appended to `out`. Incomplete
    /// trailing data stays held until a later call (or `MAX_HELD`).
    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<Piece>) {
        let mut i = 0;
        while i < bytes.len() {
            if self.st == St::Ground {
                // Most output: copied whole, not byte by byte.
                let n = plain_len(&bytes[i..]);
                self.text.extend_from_slice(&bytes[i..i + n]);
                i += n;
                if i == bytes.len() {
                    break;
                }
            }
            self.step(bytes[i], out);
            i += 1;
            if self.held.len() > MAX_HELD {
                if matches!(self.st, St::Osc | St::OscEsc | St::Str | St::StrEsc) {
                    self.dropping = true;
                    let held = std::mem::take(&mut self.held);
                    if self.pass_long {
                        self.text.extend_from_slice(&held);
                    }
                } else {
                    self.abort();
                }
            }
        }
        // Text bytes are always complete characters; only `held` waits.
        self.flush_text(out);
    }

    /// Release everything held, as text (used on stream end).
    pub fn finish(&mut self, out: &mut Vec<Piece>) {
        if self.st != St::Ground {
            self.abort();
        }
        self.flush_text(out);
    }

    fn step(&mut self, b: u8, out: &mut Vec<Piece>) {
        match self.st {
            St::Ground => match b {
                0x1b => {
                    self.held.push(b);
                    self.st = St::Esc;
                }
                0xc0..=0xdf => self.start_utf8(b, 1),
                0xe0..=0xef => self.start_utf8(b, 2),
                0xf0..=0xf7 => self.start_utf8(b, 3),
                _ => self.text.push(b),
            },
            St::Utf8 { left } => {
                if (0x80..=0xbf).contains(&b) {
                    self.held.push(b);
                    if left == 1 {
                        let held = std::mem::take(&mut self.held);
                        self.text.extend_from_slice(&held);
                        self.st = St::Ground;
                    } else {
                        self.st = St::Utf8 { left: left - 1 };
                    }
                } else {
                    // Invalid continuation: release and reprocess this byte.
                    self.abort();
                    self.step(b, out);
                }
            }
            St::Esc => {
                self.held.push(b);
                match b {
                    b'[' => self.st = St::Csi,
                    b']' => self.st = St::Osc,
                    b'P' | b'X' | b'^' | b'_' => {
                        self.str_kind = b;
                        self.st = St::Str;
                    }
                    0x20..=0x2f => {
                        self.inter.push(b);
                        self.st = St::EscInter;
                    }
                    0x18 | 0x1a => self.abort(),
                    0x1b => {
                        // ESC ESC: the first one is complete (meaningless) text.
                        self.held.pop();
                        self.abort();
                        self.held.push(0x1b);
                        self.st = St::Esc;
                    }
                    0x00..=0x1f => {
                        // C0 inside escape executes; keep collecting.
                    }
                    _ => {
                        let inter = std::mem::take(&mut self.inter);
                        self.emit(Seq::Esc { inter, fin: b }, out);
                    }
                }
            }
            St::EscInter => {
                self.held.push(b);
                match b {
                    0x20..=0x2f => self.inter.push(b),
                    0x18 | 0x1a => self.abort(),
                    0x00..=0x1f => {}
                    _ => {
                        let inter = std::mem::take(&mut self.inter);
                        self.emit(Seq::Esc { inter, fin: b }, out);
                    }
                }
            }
            St::Csi => {
                self.held.push(b);
                match b {
                    b'<' | b'=' | b'>' | b'?'
                        if self.params.is_empty() && self.private.is_none() && self.inter.is_empty() =>
                    {
                        self.private = Some(b)
                    }
                    0x30..=0x3f => {
                        if self.params.len() < MAX_BODY {
                            self.params.push(b)
                        }
                    }
                    0x20..=0x2f => self.inter.push(b),
                    b'm' if self.private.is_none() && self.inter.is_empty() => self.abort(),
                    0x40..=0x7e => {
                        let seq = Seq::Csi {
                            private: self.private,
                            params: std::mem::take(&mut self.params),
                            inter: std::mem::take(&mut self.inter),
                            fin: b,
                        };
                        self.emit(seq, out);
                    }
                    0x18 | 0x1a => self.abort(),
                    0x1b => {
                        self.held.pop();
                        self.abort();
                        self.held.push(0x1b);
                        self.st = St::Esc;
                    }
                    _ => {}
                }
            }
            St::Osc => {
                self.held.push(b);
                match b {
                    0x07 => {
                        let seq = Seq::Osc { body: std::mem::take(&mut self.body), overflow: self.overflow };
                        self.emit(seq, out);
                    }
                    0x1b => self.st = St::OscEsc,
                    0x18 | 0x1a => self.abort(),
                    _ => self.push_body(b),
                }
            }
            St::OscEsc => {
                self.held.push(b);
                if b == b'\\' {
                    let seq = Seq::Osc { body: std::mem::take(&mut self.body), overflow: self.overflow };
                    self.emit(seq, out);
                } else {
                    // ESC aborts the OSC; the ESC begins a new sequence.
                    let last = self.held.pop();
                    self.held.pop();
                    self.abort();
                    self.held.push(0x1b);
                    self.st = St::Esc;
                    if let Some(l) = last {
                        self.step(l, out);
                    }
                }
            }
            St::Str => {
                self.held.push(b);
                match b {
                    0x1b => self.st = St::StrEsc,
                    0x18 | 0x1a => self.abort(),
                    _ => self.push_body(b),
                }
            }
            St::StrEsc => {
                self.held.push(b);
                if b == b'\\' {
                    let seq = Seq::Str {
                        kind: self.str_kind,
                        body: std::mem::take(&mut self.body),
                        overflow: self.overflow,
                    };
                    self.emit(seq, out);
                } else {
                    let last = self.held.pop();
                    self.held.pop();
                    self.abort();
                    self.held.push(0x1b);
                    self.st = St::Esc;
                    if let Some(l) = last {
                        self.step(l, out);
                    }
                }
            }
        }
    }

    fn start_utf8(&mut self, b: u8, left: u8) {
        self.held.push(b);
        self.st = St::Utf8 { left };
    }
}

/// Length of the start of `b` that is only text, C0 controls and complete
/// color changes.
fn plain_len(b: &[u8]) -> usize {
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            0x1b => {
                if b.get(i + 1) != Some(&b'[') {
                    return i;
                }
                let params = b[i + 2..].iter().take_while(|c| matches!(c, b'0'..=b'9' | b';' | b':')).count();
                if b.get(i + 2 + params) != Some(&b'm') {
                    return i;
                }
                i += params + 3;
            }
            c @ 0xc0..=0xf7 => {
                let len = if c < 0xe0 { 2 } else if c < 0xf0 { 3 } else { 4 };
                if b.len() < i + len || !b[i + 1..i + len].iter().all(|c| (0x80..=0xbf).contains(c)) {
                    return i;
                }
                i += len;
            }
            _ => i += 1,
        }
    }
    i
}

/// True when a sequence asks the terminal to reply. Clients drop these so
/// that the server's terminal model is the single reply authority.
pub fn is_query(seq: &Seq) -> bool {
    match seq {
        Seq::Csi { private, params, inter, fin } => match (private, inter.as_slice(), fin) {
            // DA1 / DA2 / DA3
            (None | Some(b'>') | Some(b'='), [], b'c') => true,
            // DSR (5n, 6n) and DEC DSR (?6n etc.)
            (None | Some(b'?'), [], b'n') => true,
            // DECRQM
            (_, [b'$'], b'p') => true,
            // DECREQTPARM
            (None, [], b'x') => true,
            // DECRQTSR, DECRQPSR, DECRQCRA
            (None, [b'$'], b'u' | b'w') | (None, [b'*'], b'y') => true,
            // XTSMGRAPHICS
            (Some(b'?'), [], b'S') => true,
            // XTVERSION
            (Some(b'>'), [], b'q') => true,
            // kitty keyboard query
            (Some(b'?'), [], b'u') => true,
            // Not questions, but they change what keys send, which the server
            // says it cannot do: `hearth attach` would miss its detach key.
            (Some(b'>' | b'<' | b'='), [], b'u') | (Some(b'>'), [], b'm') => true,
            // XTWINOPS reports (13..21 are queries)
            (None, [], b't') => {
                let n: u32 = std::str::from_utf8(params)
                    .ok()
                    .and_then(|s| s.split(';').next().and_then(|v| v.parse().ok()))
                    .unwrap_or(0);
                (11..=21).contains(&n)
            }
            _ => false,
        },
        Seq::Osc { body, .. } => {
            let mut it = body.splitn(2, |b| *b == b';');
            let num = it.next().unwrap_or(&[]);
            let rest = it.next().unwrap_or(&[]);
            match num {
                // One sequence can ask for several colors.
                b"4" | b"5" | b"10" | b"11" | b"12" | b"17" | b"19" => rest.split(|b| *b == b';').any(|p| p == b"?"),
                b"52" => rest.ends_with(b";?"),
                b"7501" => rest == b"?",
                _ => false,
            }
        }
        // DECID
        Seq::Esc { inter, fin: b'Z' } => inter.is_empty(),
        // DECRQSS and XTGETTCAP
        Seq::Str { kind: b'P', body, .. } => body.starts_with(b"$q") || body.starts_with(b"+q"),
        _ => false,
    }
}

/// Client-side stream filter: holds incomplete sequences and drops queries.
pub struct QueryFilter {
    seg: Segmenter,
    pieces: Vec<Piece>,
}

impl QueryFilter {
    pub fn new() -> Self {
        QueryFilter { seg: Segmenter { pass_long: true, ..Segmenter::new() }, pieces: vec![] }
    }

    /// Returns the bytes safe to feed to a local emulator.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.pieces.clear();
        self.seg.push(bytes, &mut self.pieces);
        let mut out = Vec::with_capacity(bytes.len());
        for p in self.pieces.drain(..) {
            match p {
                Piece::Text(t) => out.extend_from_slice(&t),
                Piece::Seq(s, raw) => {
                    if !is_query(&s) {
                        out.extend_from_slice(&raw)
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seeded xorshift: the same "random" input on every run.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        /// Random bytes biased towards escape-sequence syntax.
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            const SPICE: &[u8] = b"\x1b[]P\\;:?0123456789mHJK\x07\x9b\x90\x9d\xe6\x97\xa5\xf0\x9f";
            (0..n).map(|_| { let r = self.next(); if r % 3 == 0 { SPICE[(r >> 8) as usize % SPICE.len()] } else { (r >> 16) as u8 } }).collect()
        }
    }

    #[test]
    fn random_output_in_random_chunks_never_panics_or_grows() {
        let mut rng = Rng(0x2545f4914f6cdd1d);
        for _ in 0..300 {
            let data = rng.bytes(4000);
            let mut seg = Segmenter::new();
            let mut qf = QueryFilter::new();
            let (mut fed, mut out) = (0, vec![]);
            while fed < data.len() {
                let n = (1 + rng.next() as usize % 64).min(data.len() - fed);
                seg.push(&data[fed..fed + n], &mut out);
                let _ = qf.push(&data[fed..fed + n]);
                assert!(seg.held_len() <= MAX_HELD);
                fed += n;
            }
        }
    }

    fn collect(chunks: &[&[u8]]) -> (Vec<Piece>, Segmenter) {
        let mut s = Segmenter::new();
        let mut out = vec![];
        for c in chunks {
            s.push(c, &mut out);
        }
        (out, s)
    }

    fn raw(pieces: &[Piece]) -> Vec<u8> {
        let mut v = vec![];
        for p in pieces {
            match p {
                Piece::Text(t) => v.extend_from_slice(t),
                Piece::Seq(_, r) => v.extend_from_slice(r),
            }
        }
        v
    }

    #[test]
    fn utf8_split_is_held() {
        let e = "é".as_bytes();
        let (out, s) = collect(&[b"a", &e[..1]]);
        assert_eq!(raw(&out), b"a");
        assert!(!s.at_ground());
        let (out, s) = collect(&[b"a", &e[..1], &e[1..]]);
        assert_eq!(raw(&out), "aé".as_bytes());
        assert!(s.at_ground());
    }

    #[test]
    fn every_split_point_roundtrips() {
        let input: &[u8] = b"hi\x1b[1;31mred\x1b]0;title\x07\x1b]7501;state=done\x1b\\\xe2\x9c\x93\x1bP$qm\x1b\\\x1b(B\x1b[?1049h end";
        for i in 0..=input.len() {
            let (out, s) = collect(&[&input[..i], &input[i..]]);
            assert!(s.at_ground(), "split {i}");
            assert_eq!(raw(&out), input, "split {i}");
        }
    }

    #[test]
    fn sequences_are_classified() {
        let (out, _) = collect(&[b"\x1b[?1049h\x1b[6n\x1b]11;?\x07\x1b]2;x\x07"]);
        let seqs: Vec<&Seq> = out
            .iter()
            .filter_map(|p| if let Piece::Seq(s, _) = p { Some(s) } else { None })
            .collect();
        assert!(seqs[0].is_dec_mode(true, 1049));
        assert!(!is_query(seqs[0]));
        assert!(is_query(seqs[1]));
        assert!(is_query(seqs[2]));
        assert!(!is_query(seqs[3]));
    }

    #[test]
    fn every_kind_of_query_is_dropped_and_nothing_else() {
        let mut f = QueryFilter::new();
        for q in ["\x1b[>4;2m", "\x1b[>1u", "\x1b[=1u", "\x1b[<u", "\x1bZ", "\x1b[c", "\x1b[>q", "\x1b[1x", "\x1b[?1;1;0S", "\x1b[1$w", "\x1b[1;1;1;1;2;2*y", "\x1b]10;?;?\x07", "\x1b]4;1;?;2;?\x07", "\x1b]4;1;?;2;#fff\x07"] {
            assert_eq!(f.push(q.as_bytes()), b"", "{q:?}");
        }
        for s in ["\x1b[2S", "\x1b[s", "\x1b[u", "\x1b(Z", "\x1b]10;#ffffff\x07", "\x1b]4;1;#fff\x07", "\x1b[1;1;2;2$z", "\x1b[1;1H"] {
            assert_eq!(f.push(s.as_bytes()), s.as_bytes(), "{s:?}");
        }
    }

    #[test]
    fn query_filter_drops_split_query() {
        let mut f = QueryFilter::new();
        let mut out = f.push(b"a\x1b[");
        out.extend(f.push(b"cb\x1b[0m"));
        assert_eq!(out, b"ab\x1b[0m");
    }

    #[test]
    fn unterminated_string_is_bounded() {
        let mut s = Segmenter::new();
        let mut out = vec![];
        s.push(b"\x1bP", &mut out);
        s.push(&vec![b'x'; MAX_HELD + 10], &mut out);
        assert!(s.held_len() <= MAX_HELD);
    }

    #[test]
    fn a_viewer_gets_very_long_strings_whole() {
        let mut long = b"a\x1b]52;c;".to_vec();
        long.resize(MAX_HELD * 2 + 77, b'x');
        long.extend(b"\x07b\x1b[6nc");
        let mut f = QueryFilter::new();
        let got: Vec<u8> = long.chunks(65536).flat_map(|c| f.push(c)).collect();
        long.truncate(long.len() - 5);
        long.push(b'c');
        assert!(got == long);
    }
}
