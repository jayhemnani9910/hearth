//! Server-side terminal model: the canonical emulator for one terminal,
//! its reply authority, and the serializer that turns its state into a
//! byte snapshot a fresh emulator can restore exactly.

use crate::sync::Lock;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Grid, Row};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape, CursorStyle, NamedColor, Processor, Rgb};
use hearth_core::osc7501::{self, Store};
use hearth_core::scan::{Piece, Segmenter, Seq};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

pub const DEFAULT_HISTORY: usize = 10_000;

/// Things the model wants the owner to act on after `advance`.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Bytes to write back to the PTY (query replies).
    Reply(Vec<u8>),
    Title(Option<String>),
    Cwd(String),
    StatusChanged,
    Prompt,
    Bell,
    /// OSC 52 clipboard write request from the program.
    Clipboard(String),
    /// A desktop notification asked for with OSC 9 or OSC 777;notify.
    Notify { title: Option<String>, body: String },
}

#[derive(Default)]
struct Shared {
    effects: Vec<Effect>,
    cell_w: u16,
    cell_h: u16,
    cols: u16,
    rows: u16,
    /// Colors set by the program, as of its last query.
    colors: HashMap<usize, Rgb>,
    /// The client the terminal is used from.
    client: Option<String>,
}

#[derive(Clone)]
pub struct Listener(Arc<Mutex<Shared>>);

/// Default palette used to answer color queries (OSC 4/10/11).
pub const HTML_START: &str = "<pre class=\"hearth-capture\">";

pub fn default_color(i: usize) -> Rgb {
    const BASE: [(u8, u8, u8); 16] = [
        (0x1d, 0x1f, 0x21), (0xcc, 0x66, 0x66), (0xb5, 0xbd, 0x68), (0xf0, 0xc6, 0x74),
        (0x81, 0xa2, 0xbe), (0xb2, 0x94, 0xbb), (0x8a, 0xbe, 0xb7), (0xc5, 0xc8, 0xc6),
        (0x66, 0x66, 0x66), (0xd5, 0x4e, 0x53), (0xb9, 0xca, 0x4a), (0xe7, 0xc5, 0x47),
        (0x7a, 0xa6, 0xda), (0xc3, 0x97, 0xd8), (0x70, 0xc0, 0xb1), (0xea, 0xea, 0xea),
    ];
    let (r, g, b) = match i {
        0..=15 => BASE[i],
        16..=231 => {
            let n = i - 16;
            let v = |x: usize| if x == 0 { 0 } else { (x * 40 + 55) as u8 };
            (v(n / 36), v((n / 6) % 6), v(n % 6))
        }
        232..=255 => {
            let v = (8 + (i - 232) * 10) as u8;
            (v, v, v)
        }
        256 => (0xc5, 0xc8, 0xc6), // foreground
        257 => (0x1d, 0x1f, 0x21), // background
        _ => (0xc5, 0xc8, 0xc6),   // cursor
    };
    Rgb { r, g, b }
}

/// What a client told about its colors (`client.set`), each 0xRRGGBB.
/// Programs ask for them, to choose light or dark ones.
#[derive(Clone, Copy)]
struct Colors {
    foreground: u32,
    background: u32,
    base: Option<[u32; 16]>,
    /// Its client left; kept only until another one says its colors.
    gone: bool,
}

/// By client, the one that spoke last at the end.
static COLORS: Mutex<Vec<(String, Colors)>> = Mutex::new(Vec::new());

pub fn set_client_colors(client: &str, theme: Option<(u32, u32)>, base: Option<[u32; 16]>) {
    let mut all = COLORS.lk();
    let old = all.iter().position(|(c, _)| c == client).map(|i| all.remove(i).1);
    let mut colors = old.unwrap_or(Colors { foreground: 0xc5c8c6, background: 0x1d1f21, base: None, gone: false });
    if let Some((f, b)) = theme {
        (colors.foreground, colors.background) = (f, b);
    }
    colors.base = base.or(colors.base);
    all.retain(|(_, c)| !c.gone);
    all.push((client.to_string(), colors));
}

pub fn forget_client_colors(client: &str) {
    let mut all = COLORS.lk();
    if all.len() > 1 {
        all.retain(|(c, _)| c != client);
    } else if let Some((_, c)) = all.first_mut().filter(|(c, _)| c == client) {
        c.gone = true;
    }
}

/// The answer to a color query, unless a program set that color itself: the
/// colors of the client the terminal is used from, or else of the latest one.
fn theme_color(i: usize, client: Option<&str>) -> Rgb {
    let all = COLORS.lk();
    let theirs = all.iter().find(|(c, _)| Some(c.as_str()) == client).or(all.last()).map(|(_, c)| *c);
    let c = match (i, theirs) {
        (257, t) => t.map_or(0x1d1f21, |t| t.background),
        (256 | 258, t) => t.map_or(0xc5c8c6, |t| t.foreground),
        (_, t) => match t.and_then(|t| t.base).and_then(|p| p.get(i).copied()) {
            Some(c) => c,
            None => return default_color(i),
        },
    };
    Rgb { r: (c >> 16) as u8, g: (c >> 8) as u8, b: c as u8 }
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let mut s = self.0.lk();
        let fx = match event {
            Event::PtyWrite(text) => Effect::Reply(text.into_bytes()),
            Event::Title(t) => Effect::Title(Some(t)),
            Event::ResetTitle => Effect::Title(None),
            Event::Bell => Effect::Bell,
            Event::ClipboardStore(_, text) => Effect::Clipboard(text),
            Event::ColorRequest(i, f) => Effect::Reply(f(s.colors.get(&i).copied().unwrap_or_else(|| theme_color(i, s.client.as_deref()))).into_bytes()),
            Event::TextAreaSizeRequest(f) => {
                let ws = WindowSize { num_lines: s.rows, num_cols: s.cols, cell_width: s.cell_w, cell_height: s.cell_h };
                Effect::Reply(f(ws).into_bytes())
            }
            // Clipboard reads from programs are denied: no reply.
            _ => return,
        };
        s.effects.push(fx);
    }
}

/// Accents and joiners one character can carry; real text needs a handful, and
/// the emulator keeps any number.
const MAX_MARKS: usize = 32;

/// Characters drawn over the one before: the general blocks, and Cyrillic,
/// Hebrew and Arabic ones.
fn is_mark(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}' | '\u{483}'..='\u{489}' | '\u{591}'..='\u{5bd}' | '\u{610}'..='\u{61a}' | '\u{64b}'..='\u{65f}'
        | '\u{1ab0}'..='\u{1aff}' | '\u{1dc0}'..='\u{1dff}' | '\u{200b}'..='\u{200f}' | '\u{20d0}'..='\u{20ff}'
        | '\u{fe00}'..='\u{fe0f}' | '\u{fe20}'..='\u{fe2f}' | '\u{e0100}'..='\u{e01ef}')
}

/// The soft hyphen and the vowel signs of Indian and Indonesian scripts that
/// stand beside their letter.
fn takes_a_cell(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{9be}' | '\u{9d7}' | '\u{b3e}' | '\u{b57}' | '\u{bbe}' | '\u{bd7}' | '\u{cc0}' | '\u{cc2}' | '\u{cc7}' | '\u{cc8}' | '\u{cca}' | '\u{ccb}'
        | '\u{cd5}' | '\u{cd6}' | '\u{d3e}' | '\u{d57}' | '\u{dcf}' | '\u{ddf}' | '\u{1b35}' | '\u{1b3b}' | '\u{1b3d}' | '\u{1b43}' | '\u{1b44}'
        | '\u{1baa}' | '\u{1bf2}' | '\u{1bf3}' | '\u{a9c0}')
}

/// `text` without the marks over the limit; `run` counts those in a row and
/// goes on in the next text.
fn limit_marks(mut text: Vec<u8>, run: &mut usize) -> Vec<u8> {
    if text.is_ascii() {
        *run = 0;
        return text;
    }
    let mut over = vec![];
    let mut at = 0;
    for chunk in text.utf8_chunks() {
        for c in chunk.valid().chars() {
            *run = if is_mark(c) { *run + 1 } else { 0 };
            if *run > MAX_MARKS {
                over.push(at..at + c.len_utf8());
            }
            at += c.len_utf8();
        }
        at += chunk.invalid().len();
    }
    if !over.is_empty() {
        let mut over = over.into_iter().peekable();
        let mut i = 0;
        text.retain(|_| {
            let here = i;
            i += 1;
            while over.next_if(|r| r.end <= here).is_some() {}
            !over.peek().is_some_and(|r| r.contains(&here))
        });
    }
    text
}

/// Bytes of a title that are kept.
const MAX_TITLE: usize = 4096;

/// Stands for a blank while lines are wrapped again: a program cannot print it.
const MARK: char = '\0';

/// How many of the newest rows of the history take up to `room` bytes.
fn newest_rows(grid: &Grid<Cell>, room: usize) -> usize {
    let (mut used, mut row) = (0, String::new());
    (1..=grid.history_size())
        .take_while(|n| {
            row.clear();
            // On its own, from its first color or link to the end of its last,
            // a row takes at least what it does among others.
            let mut pen = Pen::default();
            write_row(grid, -(*n as i32), true, false, None, &mut row, &mut pen);
            pen.reset(&mut row);
            used += row.len() + "\r\n".len();
            used <= room
        })
        .count()
}

/// Gives the primary screen `t` another size the way VTE does, which the
/// viewers use: lines are wrapped again, and when not all rows fit, some at the
/// bottom go so that the cursor's line stays where it is, if it can. The
/// emulator alone pushes the first rows out, also when there are empty ones.
/// `made`: rows that exist also when nothing is in them (see `Model::made`).
/// Returns how many there are now.
fn resize_primary(t: &mut Term<Listener>, cols: usize, rows: usize, made: usize) -> usize {
    let old = t.screen_lines();
    let cursor = t.grid().cursor.point;
    let text = filled(t.grid(), cursor.line.0);
    let blanks = written_to(t.grid(), cursor.line.0) - text;
    // They wrap like text. The emulator needs to see something.
    for c in text..text + blanks {
        t.grid_mut()[cursor.line][Column(c)].c = MARK;
    }
    let grid = t.grid();
    let unused = if grid.history_size() == 0 { old - (old - empty_at_the_end(grid)).max(made).max(cursor.line.0 as usize + 1).min(old) } else { 0 };
    let at = rewrapped(grid, cursor.line.0, cursor.column.0 + grid.cursor.input_needs_wrap as usize, cols);
    let saved = rewrapped(grid, grid.saved_cursor.point.line.0, grid.saved_cursor.point.column.0, cols);
    let mut line_end = cursor.line.0 as usize + 1;
    while line_end < old && wraps(grid, line_end as i32 - 1) {
        line_end += 1;
    }

    // Else it makes rows for the empty columns before the cursor, and keeps
    // the row it is in when that becomes part of the one above.
    let first = (0..=cursor.line.0).rev().find(|l| *l == -(t.grid().history_size() as i32) || !wraps(t.grid(), l - 1));
    t.grid_mut().cursor.point = Point::new(Line(first.unwrap_or(line_end as i32).min(old as i32 - 1)), Column(0));
    t.grid_mut().cursor.input_needs_wrap = false;
    let mut all = t.grid().history_size() + old;
    if cols != t.columns() {
        let empty = empty_at_the_end(t.grid());
        t.resize(TermSize::new(cols, old));
        // Counted from the first in the history, and without the empty ones
        // that the emulator added at the end, or with those it lost there.
        all = t.grid().history_size() + old + empty - empty_at_the_end(t.grid());
    }
    let in_grid = t.grid().history_size() + old;

    let used = all.saturating_sub(unused).max(1);
    let top = if used <= rows {
        0
    } else {
        let below = at.below - unused.min(at.below);
        let moved_up = (line_end + below).saturating_sub(rows);
        used - rows - (used - rows).min(below).min(moved_up)
    };
    // Rows after the last one to show go. Fewer rows drops them from the
    // bottom while the cursor is at the top, more takes from the history.
    let mut drop = in_grid.saturating_sub(top + rows);
    let dropped = drop > 0;
    while drop > 0 {
        t.grid_mut().cursor.point.line = Line(0);
        let n = drop.min(t.screen_lines() - 1);
        if n == 0 {
            let more = t.grid().history_size().min(old);
            if more == 0 {
                break;
            }
            t.resize(TermSize::new(cols, 1 + more));
            continue;
        }
        t.resize(TermSize::new(cols, t.screen_lines() - n));
        drop -= n;
    }
    // From the bottom, fewer rows pushes the first ones into the history.
    t.grid_mut().cursor.point.line = Line(t.screen_lines() as i32 - 1);
    t.resize(TermSize::new(cols, rows));
    if dropped {
        // It may have gone on in one that is no more.
        t.grid_mut()[Line(rows as i32 - 1)][Column(cols - 1)].flags.remove(Flags::WRAPLINE);
    }

    let place = |p: &Rewrapped| {
        let line = (all as i32 - 1 - p.up as i32 - top as i32).clamp(0, rows as i32 - 1);
        Point::new(Line(line), Column(p.column.min(cols - 1)))
    };
    let grid = t.grid_mut();
    grid.cursor.point = place(&at);
    grid.cursor.input_needs_wrap = at.column >= cols;
    grid.saved_cursor.point = place(&saved);
    if blanks > 0 {
        let first = -(grid.history_size().min(old + blanks) as i32);
        for l in first..rows as i32 {
            grid[Line(l)][..].iter_mut().filter(|c| c.c == MARK).for_each(|c| c.c = ' ');
        }
    }
    (used - top).min(rows)
}

/// Rows without text after the last one with some, or that goes on.
fn empty_at_the_end(grid: &Grid<Cell>) -> usize {
    let first = -(grid.history_size() as i32);
    (first..grid.screen_lines() as i32).rev().take_while(|l| filled(grid, *l) == 0 && (*l == first || !wraps(grid, l - 1))).count()
}

/// Where a place on the screen goes when lines are wrapped at another width.
struct Rewrapped {
    /// Rows from the bottom of the screen.
    up: usize,
    column: usize,
    /// Rows below the line the place is in.
    below: usize,
}

fn rewrapped(grid: &Grid<Cell>, line: i32, column: usize, cols: usize) -> Rewrapped {
    if cols == grid.columns() {
        let below = (line..grid.screen_lines() as i32 - 1).find(|l| !wraps(grid, *l)).unwrap_or(grid.screen_lines() as i32 - 1);
        return Rewrapped { up: (grid.screen_lines() as i32 - 1 - line) as usize, column, below: (grid.screen_lines() as i32 - 1 - below) as usize };
    }
    let mut first = line;
    while first > -(grid.history_size() as i32) && wraps(grid, first - 1) {
        first -= 1;
    }
    let (rows, mut next, (row, column)) = rewrap_line(grid, first, cols, Some((line, column)));
    let mut below = 0;
    while next < grid.screen_lines() as i32 {
        let (n, after, _) = rewrap_line(grid, next, cols, None);
        below += n;
        next = after;
    }
    Rewrapped { up: below + rows - 1 - row, column, below }
}

/// For the line that starts in row `l`: the rows it takes in `cols` columns,
/// the row after it now, and the new row and column of `place`.
fn rewrap_line(grid: &Grid<Cell>, mut l: i32, cols: usize, place: Option<(i32, usize)>) -> (usize, i32, (usize, usize)) {
    let (mut row, mut col, mut found) = (0, 0, (0, 0));
    loop {
        let more = l + 1 < grid.screen_lines() as i32 && wraps(grid, l);
        let text = filled(grid, l);
        for c in 0..text {
            let flags = grid[Line(l)][Column(c)].flags;
            let width = if flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
            let skip = flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER);
            if !skip && col + width > cols {
                row += 1;
                col = 0;
            }
            if place == Some((l, c)) {
                found = (row, col);
            }
            if !skip {
                col += width;
            }
        }
        if let Some((_, c)) = place.filter(|p| p.0 == l && p.1 >= text) {
            found = (row, (col + c - text).min(cols));
        }
        l += 1;
        if !more {
            return (row + 1, l, found);
        }
    }
}

fn wraps(grid: &Grid<Cell>, l: i32) -> bool {
    grid[Line(l)][Column(grid.columns() - 1)].flags.contains(Flags::WRAPLINE)
}

/// Columns of a row that hold something.
fn filled(grid: &Grid<Cell>, l: i32) -> usize {
    let cols = grid.columns();
    if wraps(grid, l) { cols } else { (0..cols).rev().find(|c| !is_blank(&grid[Line(l)][Column(*c)])).map_or(0, |c| c + 1) }
}

/// The same, with the blanks between a line's text and the cursor: they were
/// written, like the one after a prompt.
fn written_to(grid: &Grid<Cell>, l: i32) -> usize {
    let (text, cursor) = (filled(grid, l), grid.cursor.point);
    let goes_on = text > 0 || l > -(grid.history_size() as i32) && wraps(grid, l - 1);
    let before = cursor.column.0 + grid.cursor.input_needs_wrap as usize;
    if l == cursor.line.0 && goes_on { text.max(before) } else { text }
}

/// Contents (with up to `keep` history lines), saved cursor and cursor
/// of a grid. `made`: rows that exist also when they are empty (see `Model::made`).
fn screen_state(grid: &Grid<Cell>, keep: usize, max: usize, tabs: bool, made: usize) -> String {
    let mut out = String::new();
    out.push_str("\x1b[0m");
    let mut pen = Pen::default();
    write_grid(grid, keep, max, tabs, &mut out, &mut pen);
    pen.reset(&mut out);
    let made = made.min(grid.screen_lines());
    if made > 0 && filled(grid, made as i32 - 1) == 0 {
        let _ = write!(out, "\x1b[{made};1H\x1b[K");
    }
    // Saved cursor (DECSC slot), with its rendition.
    let sc = &grid.saved_cursor;
    let _ = write!(out, "\x1b[{};{}H", sc.point.line.0 + 1, sc.point.column.0 + 1);
    Pen::from_cell(&sc.template).set(&mut out);
    out.push_str("\x1b7\x1b[0m");
    cursor_bytes(grid, 0, &mut out);
    out
}

pub struct Model {
    term: Term<Listener>,
    /// The most lines of scrollback.
    pub history: usize,
    parser: Processor,
    shared: Arc<Mutex<Shared>>,
    seg: Segmenter,
    pieces: Vec<Piece>,
    /// Stream bytes consumed by the segmenter (applied + held).
    consumed: u64,
    scroll_region: Option<(u16, u16)>,
    /// Tab stops by column once a program changed them (the emulator keeps
    /// its own copy private); None while they are the usual every 8.
    tabs: Option<Vec<bool>>,
    /// Rows of the primary screen that exist in VTE even if they are empty: a
    /// new screen has none, clearing and scroll regions make them.
    made: usize,
    /// Marks in a row so far (`limit_marks`).
    marks: usize,
    pub cwd: Option<String>,
    /// This computer's name. A directory reported from another host (a shell
    /// inside ssh) means nothing here and is ignored.
    pub hostname: Option<String>,
    pub title: Option<String>,
    pub status: Store,
    stop_9_4: bool,
}

fn size(cols: u16, rows: u16) -> TermSize {
    TermSize::new(cols.max(2) as usize, rows.max(1) as usize)
}

impl Model {
    pub fn new(cols: u16, rows: u16, history: usize) -> Model {
        let shared = Arc::new(Mutex::new(Shared { cols, rows, cell_w: 8, cell_h: 16, ..Default::default() }));
        // No kitty keyboard: VTE, which turns keys into bytes in the app, cannot
        // encode them, so answering CSI ? u would promise keys that never come.
        // A shape no program can ask for: the one the user's terminal has.
        let default_cursor_style = CursorStyle { shape: CursorShape::HollowBlock, blinking: false };
        let config = Config { scrolling_history: history, kitty_keyboard: false, default_cursor_style, ..Default::default() };
        let term = Term::new(config, &size(cols, rows), Listener(shared.clone()));
        Model {
            term,
            history,
            parser: Processor::new(),
            shared,
            seg: Segmenter::new(),
            pieces: Vec::new(),
            consumed: 0,
            scroll_region: None,
            tabs: None,
            made: 0,
            marks: 0,
            cwd: None,
            hostname: None,
            title: None,
            status: Store::default(),
            stop_9_4: false,
        }
    }

    pub fn cols(&self) -> u16 {
        self.term.columns() as u16
    }

    pub fn rows(&self) -> u16 {
        self.term.screen_lines() as u16
    }

    /// Stream offset up to which the model state is exact (excludes bytes
    /// held in an unfinished sequence). Snapshots are valid at this offset,
    /// followed by `unfinished()`.
    pub fn applied(&self) -> u64 {
        self.consumed - self.seg.held_len() as u64
    }

    /// Opens the over-long string the stream is in, if it is in one: its
    /// beginning is gone, and the rest must not be taken for text.
    pub fn unfinished(&self) -> Option<Vec<u8>> {
        self.seg.dropping()
    }

    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    pub fn set_client(&mut self, client: Option<&str>) {
        let mut s = self.shared.lk();
        if s.client.as_deref() != client {
            s.client = client.map(String::from);
        }
    }

    pub fn set_cell_size(&mut self, w: u16, h: u16) {
        let mut s = self.shared.lk();
        s.cell_w = w;
        s.cell_h = h;
    }

    /// Drops the scrollback, keeping the screen (for retired terminals). The
    /// emulator is replaced: it holds on to the memory of its rows.
    pub fn drop_history(&mut self) {
        self.with_primary(|t| t.grid_mut().clear_history());
        let mut m = Model::new(self.cols(), self.rows(), 0);
        m.advance(&self.snapshot());
        {
            let old = self.shared.lk();
            m.set_cell_size(old.cell_w, old.cell_h);
        }
        self.term = m.term;
        self.shared = m.shared;
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let made = self.made;
        self.made = self.with_primary(|t| resize_primary(t, cols.max(2) as usize, rows.max(1) as usize, made));
        let cursor = &self.term.grid().cursor;
        let column = cursor.point.column.0 + cursor.input_needs_wrap as usize;
        self.term.resize(size(cols, rows));
        if self.alt_screen() {
            // Lines are not wrapped again here, but the next character still
            // goes where it would have gone, or to the next line.
            let cursor = &mut self.term.grid_mut().cursor;
            cursor.point.column = Column(column.min(cols as usize - 1));
            cursor.input_needs_wrap = column >= cols as usize;
        }
        self.scroll_region = None;
        if let Some(t) = &mut self.tabs {
            t.truncate(self.term.columns());
            t.extend((t.len()..self.term.columns()).map(|c| c % 8 == 0));
        }
        let mut s = self.shared.lk();
        s.cols = cols;
        s.rows = rows;
    }

    /// Drains pending effects. Call after every `advance`.
    pub fn take_effects(&mut self) -> Vec<Effect> {
        let mut fx = std::mem::take(&mut self.shared.lk().effects);
        for e in &mut fx {
            if let Effect::Title(t) = e {
                if let Some(t) = t {
                    t.truncate(t.floor_char_boundary(MAX_TITLE));
                }
                self.title = t.clone();
            }
        }
        fx
    }

    fn push_effect(&self, e: Effect) {
        self.shared.lk().effects.push(e);
    }

    pub fn advance(&mut self, bytes: &[u8]) {
        self.consumed += bytes.len() as u64;
        let mut pieces = std::mem::take(&mut self.pieces);
        self.seg.push(bytes, &mut pieces);
        for p in pieces.drain(..) {
            match p {
                Piece::Text(t) => {
                    let t = limit_marks(t, &mut self.marks);
                    self.write_text(&t);
                }
                Piece::Seq(seq, raw) => self.apply_seq(&seq, &raw),
            }
        }
        self.pieces = pieces;
    }

    /// Text with characters that take a cell of their own in VTE and by
    /// `wcwidth`, and none in the emulator: a stand-in takes the cell.
    fn write_text(&mut self, text: &[u8]) {
        let mut from = 0;
        let mut at = 0;
        let ascii = text.is_ascii();
        for chunk in text.utf8_chunks().take_while(|_| !ascii) {
            for c in chunk.valid().chars() {
                if takes_a_cell(c) {
                    self.write(&text[from..at]);
                    self.write(b"x");
                    let g = self.term.grid_mut();
                    let p = g.cursor.point;
                    let col = if g.cursor.input_needs_wrap { p.column } else { Column(p.column.0.saturating_sub(1)) };
                    g[p.line][col].c = c;
                    from = at + c.len_utf8();
                }
                at += c.len_utf8();
            }
            at += chunk.invalid().len();
        }
        self.write(&text[from..]);
    }

    /// Text and its colors. A row that a line feed scrolls in has the background
    /// color of the text, one that a wrap scrolls in has not: here it has.
    fn write(&mut self, mut text: &[u8]) {
        let plain = Color::Named(NamedColor::Background);
        while !text.is_empty() {
            let at = &self.term.grid().cursor;
            let painted = at.template.bg != plain;
            let n = if painted {
                // What cannot reach the end of the row, or one character.
                let room = if at.input_needs_wrap { 0 } else { self.term.columns() - 1 - at.point.column.0 };
                let run = text.iter().take(room).take_while(|b| (b' '..=b'~').contains(*b)).count();
                run.max(1 + text[1..].iter().take_while(|b| **b & 0xc0 == 0x80).count())
            } else {
                // To the end of the next color.
                let esc = text.iter().position(|b| *b == 0x1b).unwrap_or(text.len());
                text[esc..].iter().position(|b| *b == b'm').map_or(text.len(), |m| esc + m + 1)
            };
            let last = self.scroll_region.map_or(self.rows(), |r| r.1) as i32 - 1;
            let bottom = painted && text[0] >= b' ' && at.point.line == Line(last);
            let before = (at.point.column, at.input_needs_wrap);
            self.parser.advance(&mut self.term, &text[..n]);
            text = &text[n..];
            let at = &self.term.grid().cursor;
            if bottom && (at.point.column, at.input_needs_wrap) < before {
                let (line, from) = (at.point.line, at.point.column.0);
                let row = &mut self.term.grid_mut()[line];
                (from..row.len()).for_each(|c| row[Column(c)].bg = plain);
            }
        }
    }

    /// Runs `f` on the emulator showing its primary screen. The emulator keeps
    /// the one not shown to itself, and wipes the alternate one on the way back
    /// to it: a stand-in takes that.
    fn with_primary<R>(&mut self, f: impl FnOnce(&mut Term<Listener>) -> R) -> R {
        if !self.alt_screen() {
            return f(&mut self.term);
        }
        let stand_in = Grid::new(self.term.screen_lines(), self.term.columns(), 0);
        let alt = std::mem::replace(self.term.grid_mut(), stand_in);
        self.term.swap_alt();
        let r = f(&mut self.term);
        self.term.swap_alt();
        *self.term.grid_mut() = alt;
        r
    }

    /// End of stream: apply anything still held.
    pub fn finish(&mut self) {
        let mut pieces = Vec::new();
        self.seg.finish(&mut pieces);
        for p in pieces {
            if let Piece::Text(t) = p {
                self.parser.advance(&mut self.term, &t);
            }
        }
    }

    fn apply_seq(&mut self, seq: &Seq, raw: &[u8]) {
        if let Seq::Csi { private: Some(b'?'), params, inter, fin: fin @ (b'h' | b'l') } = seq
            && inter.is_empty()
            && params.contains(&b';')
        {
            // Each mode for itself, in order.
            for p in params.split(|b| *b == b';') {
                let one = Seq::Csi { private: Some(b'?'), params: p.to_vec(), inter: vec![], fin: *fin };
                self.apply_seq(&one, &[b"\x1b[?", p, &[*fin]].concat());
            }
            return;
        }
        // VTE knows neither. In the first message of `tput init` the emulator
        // would take the one for 80 columns as "clear the screen".
        if [3, 12].iter().any(|m| seq.is_dec_mode(true, *m) || seq.is_dec_mode(false, *m)) {
            return;
        }
        match seq {
            Seq::Csi { private: None, inter, fin: b'r', .. } if inter.is_empty() => {
                let p = seq.csi_params();
                let rows = self.rows();
                let top = p.first().copied().filter(|v| *v > 0).unwrap_or(1) as u16;
                let bot = p.get(1).copied().filter(|v| *v > 0).unwrap_or(rows as u32) as u16;
                // One without two rows is ignored.
                if top < bot {
                    self.scroll_region = (top > 1 || bot < rows).then_some((top, bot.min(rows)));
                    if self.scroll_region.is_some() && !self.alt_screen() {
                        self.made = usize::MAX;
                    }
                }
            }
            Seq::Csi { private: None, inter, fin: b'g', .. } if inter.is_empty() => match seq.csi_params()[0] {
                0 => self.set_tab(false),
                3 => self.tabs = Some(vec![false; self.term.columns()]),
                _ => {}
            },
            Seq::Esc { inter, fin: b'H' } if inter.is_empty() => self.set_tab(true),
            Seq::Csi { private: None, inter, fin: b'J', .. } if inter.is_empty() && matches!(seq.csi_params()[0], 0 | 2) && !self.alt_screen() => self.made = usize::MAX,
            Seq::Csi { private: None, inter, fin: b'K', .. } if inter.is_empty() && !self.alt_screen() => {
                self.made = self.made.max(self.term.grid().cursor.point.line.0 as usize + 1);
            }
            Seq::Csi { private: Some(b'?'), params, fin: b'h' | b'l', .. } if params.as_slice() == b"2026" => {
                // Synchronized output only affects rendering timing; the
                // model applies updates immediately so snapshots stay exact.
                return;
            }
            Seq::Osc { body, overflow } => {
                let mut it = body.splitn(2, |b| *b == b';');
                let num = it.next().unwrap_or(&[]);
                let rest = it.next().unwrap_or(&[]);
                match num {
                    b"4" | b"10" | b"11" | b"12" if rest.contains(&b'?') => {
                        let set = self.term.colors();
                        self.shared.lk().colors = (0..259).filter_map(|i| Some((i, set[i]?))).collect();
                    }
                    b"7501" => {
                        if *overflow {
                            return;
                        }
                        match self.status.apply(rest, raw.len()) {
                            osc7501::Outcome::Query => self.push_effect(Effect::Reply(osc7501::REPLY.to_vec())),
                            osc7501::Outcome::Changed => {
                                self.stop_9_4 = true;
                                self.push_effect(Effect::StatusChanged)
                            }
                            osc7501::Outcome::Ignored => {}
                        }
                        return;
                    }
                    b"7" => {
                        if let Some(p) = parse_osc7(rest).filter(|_| self.is_local(rest)) {
                            self.cwd = Some(p.clone());
                            self.push_effect(Effect::Cwd(p));
                        }
                    }
                    b"133" => {
                        if rest.first() == Some(&b'A') && self.status.on_prompt_or_exit() {
                            self.push_effect(Effect::StatusChanged);
                        }
                        if rest.first() == Some(&b'A') {
                            self.push_effect(Effect::Prompt);
                        }
                    }
                    // The prompt as systemd's profile for bash tells it (Ubuntu
                    // 26.04), where nothing sends the one above.
                    b"3008" if rest.starts_with(b"start=") && rest.split(|b| *b == b';').any(|f| f == b"type=shell") => {
                        if self.status.on_prompt_or_exit() {
                            self.push_effect(Effect::StatusChanged);
                        }
                    }
                    b"9" if rest.starts_with(b"4;") && !self.stop_9_4 => {
                        // OSC 9;4 progress mapped to the root record.
                        let parts: Vec<&[u8]> = rest.split(|b| *b == b';').collect();
                        let st = parts.get(1).copied().unwrap_or(b"0");
                        let pr = parts.get(2).and_then(|p| std::str::from_utf8(p).ok()).unwrap_or("");
                        let body = match st {
                            b"0" => "state=clear".to_string(),
                            b"2" => "state=error".to_string(),
                            _ => format!("state=working:progress={pr}"),
                        };
                        if self.status.apply(body.as_bytes(), body.len()) == osc7501::Outcome::Changed {
                            self.push_effect(Effect::StatusChanged);
                        }
                    }
                    b"9" | b"777" if !*overflow => {
                        if let Some((title, body)) = parse_notify(num, rest) {
                            self.push_effect(Effect::Notify { title, body });
                        }
                    }
                    _ => {}
                }
            }
            Seq::Esc { inter, fin: b'c' } if inter.is_empty() => {
                self.scroll_region = None;
                self.made = 0;
                self.tabs = None;
                self.stop_9_4 = false;
                if self.status.reset() {
                    self.push_effect(Effect::StatusChanged);
                }
            }
            _ => {}
        }
        let was_alt = self.alt_screen();
        // The older ways to the alternate screen, which the emulator does not
        // know: the cursor is not saved, but goes along both ways.
        let old_alt = |on| seq.is_dec_mode(on, 47) || seq.is_dec_mode(on, 1047);
        if was_alt && (seq.is_dec_mode(false, 1049) || old_alt(false)) {
            // VTE takes the cursor along before it puts it back, and has all
            // rows down to there from then on.
            self.made = self.made.max(self.term.grid().cursor.point.line.0 as usize + 1);
        }
        match seq {
            _ if old_alt(true) && !was_alt => self.term.swap_alt(),
            _ if old_alt(false) && was_alt => {
                let cursor = self.term.grid().cursor.clone();
                self.term.swap_alt();
                self.term.grid_mut().cursor = cursor;
            }
            // Up and down stop at the end of the scroll region.
            Seq::Csi { private: None, inter, fin: fin @ (b'A' | b'B' | b'E' | b'F'), .. } if inter.is_empty() && self.scroll_region.is_some() => {
                let (top, bottom) = self.scroll_region.unwrap();
                let line = self.term.grid().cursor.point.line.0 as u32 + 1;
                let down = matches!(fin, b'B' | b'E');
                let (inside, room) = if down { (line <= bottom as u32, (bottom as u32).saturating_sub(line)) } else { (line >= top as u32, line.saturating_sub(top as u32)) };
                let n = seq.csi_params()[0].max(1).min(if inside { room } else { self.rows() as u32 }) as i32;
                let last = self.rows() as i32 - 1;
                let cursor = &mut self.term.grid_mut().cursor;
                cursor.point.line = Line((cursor.point.line.0 + if down { n } else { -n }).clamp(0, last));
                cursor.input_needs_wrap = false;
                if matches!(fin, b'E' | b'F') {
                    self.parser.advance(&mut self.term, b"\r");
                }
            }
            _ => self.parser.advance(&mut self.term, raw),
        }
        // Where the emulator does less than xterm and VTE, which the viewers
        // have on screen: the cursor would be somewhere else here.
        let more: &[u8] = match seq {
            // Leaving it twice restores the cursor again.
            _ if seq.is_dec_mode(false, 1049) && !was_alt => b"\x1b8",
            // Entering it twice saves the cursor and clears it again.
            _ if seq.is_dec_mode(true, 1049) && was_alt => b"\x1b7\x1b[2J",
            _ if seq.is_dec_mode(false, 6) => b"\x1b[H",
            Seq::Csi { private: None, inter, fin: b'L' | b'M', .. } if inter.is_empty() && self.in_scroll_region() => b"\r",
            _ => b"",
        };
        self.parser.advance(&mut self.term, more);
        if matches!(seq, Seq::Csi { private: None, inter, fin: b'J', .. } if inter.is_empty()) && seq.csi_params()[0] == 1 && self.term.grid().cursor.point.line == Line(1) {
            // Clearing up to the cursor leaves the first line in this one case.
            self.term.grid_mut().reset_region(..Line(1));
        }
        if seq.is_dec_mode(true, 2026) {
            // Along with other modes; as above, updates apply at once.
            self.parser.stop_sync(&mut self.term);
        }
    }

    fn in_scroll_region(&self) -> bool {
        let line = self.term.grid().cursor.point.line.0 + 1;
        self.scroll_region.is_none_or(|(top, bottom)| (top as i32..=bottom as i32).contains(&line))
    }

    /// Whether an OSC 7 URL names this computer (or none).
    fn is_local(&self, url: &[u8]) -> bool {
        let Some(me) = &self.hostname else { return true };
        let host = url.strip_prefix(b"file://").and_then(|r| r.split(|b| *b == b'/').next()).unwrap_or(&[]);
        host.is_empty() || host.eq_ignore_ascii_case(b"localhost") || host.eq_ignore_ascii_case(me.as_bytes())
    }

    /// Sets or clears the tab stop in the cursor's column.
    fn set_tab(&mut self, on: bool) {
        let col = self.term.grid().cursor.point.column.0;
        let cols = self.term.columns();
        self.tabs.get_or_insert_with(|| (0..cols).map(|c| c % 8 == 0).collect())[col] = on;
    }

    /// Tab stops first, since setting them moves the cursor.
    fn tab_bytes(&self) -> String {
        let mut out = String::new();
        if let Some(t) = &self.tabs {
            out.push_str("\x1b[3g");
            for (c, _) in t.iter().enumerate().filter(|(_, on)| **on) {
                let _ = write!(out, "\x1b[{}G\x1bH", c + 1);
            }
            out.push_str("\x1b[H");
        }
        out
    }

    pub fn on_child_exit(&mut self) -> bool {
        self.status.on_prompt_or_exit()
    }

    /// Terminal state as bytes, valid at `applied()`. Feeding these bytes to
    /// a fresh emulator of the same size reproduces screen contents (both
    /// screens), history, cursor, saved cursor, tab stops, modes and title.
    pub fn snapshot(&mut self) -> Vec<u8> {
        self.snapshot_within(usize::MAX)
    }

    /// What `write` makes of the newest history, as much of it as fits in `max`.
    /// It gets how many rows to keep, and the size after which it may stop.
    fn newest_within(&mut self, max: usize, write: impl Fn(&mut Self, usize, usize) -> String) -> String {
        let all = write(self, usize::MAX, max);
        if all.len() <= max {
            return all;
        }
        drop(all);
        let screen = write(self, 0, usize::MAX);
        let keep = self.with_primary(|t| newest_rows(t.grid(), max.saturating_sub(screen.len())));
        write(self, keep, usize::MAX)
    }

    /// The snapshot, at most `max` bytes where possible: the oldest history
    /// is dropped until it fits. A frame over the protocol limit
    /// would end the viewer's connection on every attach.
    pub fn snapshot_within(&mut self, max: usize) -> Vec<u8> {
        let tabs = self.tabs.is_none();
        let alt = self.alt_screen().then(|| {
            // The cursor stays where it was in the primary screen.
            String::from("\x1b[?1049h\x1b[H") + &screen_state(self.term.grid(), 0, usize::MAX, tabs, 0)
        });
        let made = self.made;
        self.newest_within(max, |m, keep, max| {
            let mut out = m.tab_bytes() + &m.with_primary(|t| screen_state(t.grid(), keep, max, tabs, if t.grid().history_size() > 0 { usize::MAX } else { made }));
            out.push_str(alt.as_deref().unwrap_or(""));
            m.modes(&mut out);
            out
        })
        .into_bytes()
    }

    /// Colored text of the primary screen and its history, without cursor or
    /// modes; the oldest lines are dropped until it fits in `max`.
    pub fn text(&mut self, max: usize) -> String {
        let tabs = self.tabs.is_none();
        let mut out = self.newest_within(max, |m, keep, max| {
            let (mut out, mut pen) = (String::new(), Pen::default());
            m.with_primary(|t| write_grid(t.grid(), keep, max, tabs, &mut out, &mut pen));
            pen.reset(&mut out);
            out
        });
        out.truncate(out.trim_end_matches("\r\n").len());
        out
    }

    fn modes(&self, out: &mut String) {
        let m = *self.term.mode();
        let grid = self.term.grid();
        if let Some((t, b)) = self.scroll_region {
            let _ = write!(out, "\x1b[{t};{b}r");
        }
        if self.scroll_region.is_some() || m.contains(TermMode::ORIGIN) {
            // DECSTBM and DECOM home the cursor; position it again.
            let top = if m.contains(TermMode::ORIGIN) {
                out.push_str("\x1b[?6h");
                self.scroll_region.map(|r| r.0 - 1).unwrap_or(0)
            } else {
                0
            };
            cursor_bytes(grid, top, out);
        }
        let set = |out: &mut String, on: bool, n: u32| {
            if on {
                let _ = write!(out, "\x1b[?{n}h");
            }
        };
        set(out, m.contains(TermMode::APP_CURSOR), 1);
        if m.contains(TermMode::APP_KEYPAD) {
            out.push_str("\x1b=");
        }
        set(out, m.contains(TermMode::MOUSE_REPORT_CLICK), 1000);
        set(out, m.contains(TermMode::MOUSE_DRAG), 1002);
        set(out, m.contains(TermMode::MOUSE_MOTION), 1003);
        set(out, m.contains(TermMode::FOCUS_IN_OUT), 1004);
        set(out, m.contains(TermMode::UTF8_MOUSE), 1005);
        set(out, m.contains(TermMode::SGR_MOUSE), 1006);
        set(out, m.contains(TermMode::BRACKETED_PASTE), 2004);
        if !m.contains(TermMode::ALTERNATE_SCROLL) {
            out.push_str("\x1b[?1007l");
        }
        if !m.contains(TermMode::SHOW_CURSOR) {
            out.push_str("\x1b[?25l");
        }
        if !m.contains(TermMode::LINE_WRAP) {
            out.push_str("\x1b[?7l");
        }
        if m.contains(TermMode::INSERT) {
            out.push_str("\x1b[4h");
        }
        if m.contains(TermMode::LINE_FEED_NEW_LINE) {
            out.push_str("\x1b[20h");
        }
        let style = self.term.cursor_style();
        let n = match (style.shape, style.blinking) {
            (CursorShape::Block, false) => 2,
            (CursorShape::Block, true) => 1,
            (CursorShape::Underline, true) => 3,
            (CursorShape::Underline, false) => 4,
            (CursorShape::Beam, true) => 5,
            (CursorShape::Beam, false) => 6,
            _ => 0,
        };
        if n != 0 {
            let _ = write!(out, "\x1b[{n} q");
        }
        let colors = self.term.colors();
        for i in 0..259usize {
            if let Some(c) = colors[i] {
                let hex = format!("rgb:{:02x}/{:02x}/{:02x}", c.r, c.g, c.b);
                let _ = match i {
                    0..=255 => write!(out, "\x1b]4;{i};{hex}\x1b\\"),
                    256 => write!(out, "\x1b]10;{hex}\x1b\\"),
                    257 => write!(out, "\x1b]11;{hex}\x1b\\"),
                    _ => write!(out, "\x1b]12;{hex}\x1b\\"),
                };
            }
        }
        if let Some(t) = &self.title {
            let clean: String = t.chars().filter(|c| !c.is_control()).collect();
            let _ = write!(out, "\x1b]2;{clean}\x1b\\");
        }
        if let Some(cwd) = &self.cwd {
            let enc: String = cwd.chars().filter(|c| !c.is_control()).collect();
            let _ = write!(out, "\x1b]7;file://localhost{enc}\x1b\\");
        }
        let pen = Pen::from_cell(&grid.cursor.template);
        pen.set(out);
        if let Some((id, uri)) = &pen.link {
            let _ = write!(out, "\x1b]8;id={id};{uri}\x1b\\");
        }
    }

    /// Plain-text capture of visible screen (and optionally history).
    /// Screen text, one line per row; `join` puts soft-wrapped rows back
    /// together into the line the program wrote.
    pub fn capture_text(&self, history: bool, join: bool) -> String {
        self.text_of(line_range(self.term.grid(), history), join)
    }

    fn text_of(&self, lines: std::ops::Range<i32>, join: bool) -> String {
        let grid = self.term.grid();
        let (mut out, mut s) = (String::new(), String::new());
        for l in lines {
            let row = &grid[Line(l)];
            s.clear();
            for c in 0..grid.columns() {
                let cell = &row[Column(c)];
                if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                push_cell_text(&mut s, cell);
            }
            if join && row[Column(grid.columns() - 1)].flags.contains(Flags::WRAPLINE) {
                out.push_str(&s);
                continue;
            }
            out.push_str(s.trim_end());
            out.push('\n');
        }
        while out.ends_with("\n\n") {
            out.pop();
        }
        out
    }

    /// True when `text` is on the screen, also where a long line wraps, or in
    /// what has gone into the scrollback since the last look. That is not known
    /// when the width has changed.
    pub fn shows(&self, text: &str, last: &mut Option<Seen>) -> bool {
        let grid = self.term.grid();
        let history = grid.history_size();
        let line = |back: usize| &grid[Line(-1 - back as i32)];
        let gone = |was: &Seen| {
            let more = history.saturating_sub(was.history);
            // The newest lines of the last look, `back` lines further up, as
            // many as a full scrollback still has.
            let there = |back: usize| (back < history || was.newest.is_empty()) && was.newest.iter().enumerate().all(|(i, l)| back + i >= history || line(back + i) == l);
            if was.rows != grid.screen_lines() || history >= was.history && there(more) {
                more
            } else if history < self.history {
                // Not where they must be: `clear` has emptied the scrollback.
                history
            } else {
                // Full: it moves on without growing. Not in it: all is new.
                (more..history).find(|b| there(*b)).unwrap_or(history)
            }
        };
        // A full-screen program has no scrollback; the shell's is as it was.
        let gone = if self.alt_screen() { 0 } else { last.as_ref().filter(|l| l.cols == grid.columns()).map_or(0, gone) };
        if !self.alt_screen() {
            *last = Some(Seen { cols: grid.columns(), rows: grid.screen_lines(), history, newest: (0..history.min(3)).map(|i| line(i).clone()).collect() });
        }
        let top = -(gone as i32);
        let lines = top..grid.screen_lines() as i32;
        // A line put together again has all that its rows have, but for the
        // ends of rows that were asked for.
        self.text_of(lines.clone(), true).contains(text) || text.contains('\n') && self.text_of(lines, false).contains(text)
    }

    pub fn capture_html(&self, history: bool) -> String {
        let grid = self.term.grid();
        let mut out = String::from(HTML_START);
        for l in line_range(grid, history) {
            let row = &grid[Line(l)];
            let mut c = 0;
            let last = (0..grid.columns()).rev().find(|i| !is_blank(&row[Column(*i)])).map(|i| i + 1).unwrap_or(0);
            while c < last {
                let cell = &row[Column(c)];
                let style = css(cell);
                let mut text = String::new();
                while c < last && css(&row[Column(c)]) == style {
                    let cl = &row[Column(c)];
                    if !cl.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                        push_cell_text(&mut text, cl);
                    }
                    c += 1;
                }
                let esc = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
                if style.is_empty() {
                    out.push_str(&esc);
                } else {
                    let _ = write!(out, "<span style=\"{style}\">{esc}</span>");
                }
            }
            out.push('\n');
        }
        out.push_str("</pre>\n");
        out
    }

    pub fn cursor(&self) -> (u16, u16) {
        let p = self.term.grid().cursor.point;
        (p.line.0 as u16, p.column.0 as u16)
    }

    #[cfg(test)]
    pub fn term(&self) -> &Term<Listener> {
        &self.term
    }
}

/// Positions the cursor (row offset by `top` for origin mode) and recreates
/// a pending wrap by re-printing the last cell.
fn cursor_bytes(grid: &Grid<Cell>, top: u16, out: &mut String) {
    let cur = &grid.cursor;
    let row = (cur.point.line.0 as u16 + 1).saturating_sub(top).max(1);
    let col = cur.point.column.0 as u16 + 1;
    let _ = write!(out, "\x1b[{row};{col}H");
    if cur.input_needs_wrap {
        let line = &grid[cur.point.line];
        let last = cur.point.column.0;
        let cell = &line[Column(last)];
        let (cell, at) = if cell.flags.contains(Flags::WIDE_CHAR_SPACER) && last > 0 {
            (&line[Column(last - 1)], last - 1)
        } else {
            (cell, last)
        };
        let _ = write!(out, "\x1b[{};{}H", row, at + 1);
        Pen::from_cell(cell).set(out);
        push_cell_text(out, cell);
        out.push_str("\x1b[0m");
    }
}

/// What `Model::shows` saw, to know what is new the next time.
pub struct Seen {
    cols: usize,
    rows: usize,
    history: usize,
    /// The newest lines of the scrollback, the last one first.
    newest: Vec<Row<Cell>>,
}

fn line_range(grid: &Grid<Cell>, history: bool) -> std::ops::Range<i32> {
    let top = if history { -(grid.history_size() as i32) } else { 0 };
    top..grid.screen_lines() as i32
}

/// `OSC 9 ; text` (iTerm2) and `OSC 777 ; notify ; title ; body` (urxvt).
/// `OSC 9 ; <number> ; ...` is ConEmu's family (9;4 is progress), not text.
fn parse_notify(num: &[u8], rest: &[u8]) -> Option<(Option<String>, String)> {
    let text = |b: &[u8]| String::from_utf8_lossy(b).chars().filter(|c| !c.is_control()).take(500).collect::<String>();
    if num == b"9" {
        let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 && rest.get(digits).is_none_or(|b| *b == b';') {
            return None;
        }
        let body = text(rest);
        return (!body.trim().is_empty()).then_some((None, body));
    }
    let mut parts = rest.splitn(3, |b| *b == b';');
    if parts.next() != Some(b"notify") {
        return None;
    }
    let title = parts.next().map(text).filter(|t| !t.trim().is_empty());
    let body = parts.next().map(text).unwrap_or_default();
    (title.is_some() || !body.trim().is_empty()).then_some((title, body))
}

fn parse_osc7(rest: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(rest).ok()?;
    let path = s.strip_prefix("file://")?;
    let path = &path[path.find('/')?..];
    let bytes = path.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        // Slice the bytes, not the str: a multi-byte char after % is not a boundary
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(v) = std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok().filter(|p| !p.chars().any(|c| c.is_control()))
}

fn is_blank(cell: &Cell) -> bool {
    matches!(cell.c, ' ' | '\t') && is_plain(cell, Color::Named(NamedColor::Background))
}

/// Nothing but this background.
fn is_painted(cell: &Cell, bg: Color) -> bool {
    cell.c == ' ' && is_plain(cell, bg)
}

fn is_plain(cell: &Cell, bg: Color) -> bool {
    cell.bg == bg
        && cell.fg == Color::Named(NamedColor::Foreground)
        && (cell.flags - Flags::WRAPLINE).is_empty()
        && cell.underline_color().is_none()
        && cell.zerowidth().is_none()
        && cell.hyperlink().is_none()
}

fn push_cell_text(s: &mut String, cell: &Cell) {
    // The emulator marks where a tab was typed and leaves the cells it skipped
    // blank: written out as a tab, the blanks after it would come on top.
    s.push(if matches!(cell.c, '\0' | '\t') { ' ' } else { cell.c });
    if let Some(z) = cell.zerowidth() {
        s.extend(z.iter());
    }
}

/// Current SGR + hyperlink state while writing cells.
#[derive(Clone, PartialEq)]
struct Pen {
    fg: Option<Color>,
    bg: Option<Color>,
    ul: Option<Color>,
    flags: Flags,
    link: Option<(String, String)>,
}

fn color_sgr(c: &Color, base: u8, out: &mut String) {
    match c {
        Color::Named(n) => {
            let n = *n as usize;
            match n {
                0..=7 => {
                    let _ = write!(out, ";{}", base as usize + n);
                }
                8..=15 => {
                    let _ = write!(out, ";{}", base as usize + 60 + n - 8);
                }
                _ => {}
            }
        }
        Color::Indexed(i) => {
            let _ = write!(out, ";{};5;{}", base + 8, i);
        }
        Color::Spec(Rgb { r, g, b }) => {
            let _ = write!(out, ";{};2;{};{};{}", base + 8, r, g, b);
        }
    }
}

impl Default for Pen {
    fn default() -> Pen {
        Pen { fg: None, bg: None, ul: None, flags: Flags::empty(), link: None }
    }
}

impl Pen {
    fn from_cell(cell: &Cell) -> Pen {
        let fg = (cell.fg != Color::Named(NamedColor::Foreground)).then_some(cell.fg);
        let bg = (cell.bg != Color::Named(NamedColor::Background)).then_some(cell.bg);
        let attrs = Flags::BOLD | Flags::DIM | Flags::ITALIC | Flags::ALL_UNDERLINES | Flags::INVERSE | Flags::HIDDEN | Flags::STRIKEOUT;
        Pen {
            fg,
            bg,
            ul: cell.underline_color(),
            flags: cell.flags & attrs,
            link: cell.hyperlink().map(|h| (h.id().to_string(), h.uri().to_string())),
        }
    }

    fn set(&self, out: &mut String) {
        out.push_str("\x1b[0");
        let f = self.flags;
        for (flag, code) in [
            (Flags::BOLD, "1"),
            (Flags::DIM, "2"),
            (Flags::ITALIC, "3"),
            (Flags::UNDERLINE, "4"),
            (Flags::DOUBLE_UNDERLINE, "4:2"),
            (Flags::UNDERCURL, "4:3"),
            (Flags::DOTTED_UNDERLINE, "4:4"),
            (Flags::DASHED_UNDERLINE, "4:5"),
            (Flags::INVERSE, "7"),
            (Flags::HIDDEN, "8"),
            (Flags::STRIKEOUT, "9"),
        ] {
            if f.contains(flag) {
                out.push(';');
                out.push_str(code);
            }
        }
        if let Some(c) = &self.fg {
            color_sgr(c, 30, out);
        }
        if let Some(c) = &self.bg {
            color_sgr(c, 40, out);
        }
        if let Some(c) = &self.ul {
            match c {
                Color::Indexed(i) => {
                    let _ = write!(out, ";58;5;{i}");
                }
                Color::Spec(Rgb { r, g, b }) => {
                    let _ = write!(out, ";58;2;{r};{g};{b}");
                }
                Color::Named(n) if (*n as usize) < 16 => {
                    let _ = write!(out, ";58;5;{}", *n as usize);
                }
                _ => {}
            }
        }
        out.push('m');
    }

    /// Switch the pen to a cell's rendition, writing only on change.
    fn cell(&mut self, cell: &Cell, out: &mut String) {
        self.change(Pen::from_cell(cell), out);
    }

    fn change(&mut self, next: Pen, out: &mut String) {
        if next.link != self.link {
            match &next.link {
                Some((id, uri)) => {
                    let _ = write!(out, "\x1b]8;id={id};{uri}\x1b\\");
                }
                None => out.push_str("\x1b]8;;\x1b\\"),
            }
        }
        if next.fg != self.fg || next.bg != self.bg || next.ul != self.ul || next.flags != self.flags {
            next.set(out);
        }
        *self = next;
    }

    fn reset(&mut self, out: &mut String) {
        if self.link.is_some() {
            out.push_str("\x1b]8;;\x1b\\");
        }
        if *self != Pen::default() {
            out.push_str("\x1b[0m");
        }
        *self = Pen::default();
    }
}

/// Stops once there is more than `max`: it is of no use then.
fn write_grid(grid: &Grid<Cell>, keep: usize, max: usize, tabs: bool, out: &mut String, pen: &mut Pen) {
    let last = grid.screen_lines() as i32 - 1;
    let ink = ink_at_cursor(grid);
    for l in -(grid.history_size().min(keep) as i32)..=last {
        if out.len() > max {
            return;
        }
        if !write_row(grid, l, l < last, tabs, ink, out, pen) && l < last {
            pen.reset(out);
            out.push_str("\r\n");
        }
    }
}

/// The background at the cursor, if a program painted it, and the color of
/// the text on it.
fn ink_at_cursor(grid: &Grid<Cell>) -> Option<(Color, Color)> {
    let bg = Some(grid[grid.cursor.point].bg).filter(|bg| *bg != Color::Named(NamedColor::Background))?;
    let text = |c: &&Cell| c.bg == bg && c.c != ' ' && c.fg != Color::Named(NamedColor::Foreground) && !c.flags.intersects(Flags::INVERSE | Flags::HIDDEN);
    (0..grid.screen_lines() as i32).find_map(|l| grid[Line(l)].into_iter().find(text)).map(|c| (bg, c.fg))
}

/// One row; true when it goes on in the next one, if there is one (`more`).
/// `tabs`: with the usual tab stops, a tab stays one and is copied as such.
fn write_row(grid: &Grid<Cell>, l: i32, more: bool, tabs: bool, ink: Option<(Color, Color)>, out: &mut String, pen: &mut Pen) -> bool {
    let cols = grid.columns();
    let row = &grid[Line(l)];
    // A terminal wraps when the next character comes: not into an empty row.
    let next = Some(l + 1).filter(|l| more && written_to(grid, *l) > 0);
    // A tab where a row has just wrapped goes to its start and no further.
    let mut skip = 0;
    let wrapped = l > -(grid.history_size() as i32) && wraps(grid, l - 1);
    for c in 0..written_to(grid, l) {
        if c < skip {
            continue;
        }
        let cell = &row[Column(c)];
        let wide = |c: usize| row[Column(c)].flags.contains(Flags::WIDE_CHAR);
        let spacer = |c: usize| c < cols && row[Column(c)].flags.contains(Flags::WIDE_CHAR_SPACER);
        let leads = cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER);
        if spacer(c) && c > 0 && wide(c - 1) || leads && c == cols - 1 && next.is_some_and(|l| grid[Line(l)][Column(0)].flags.contains(Flags::WIDE_CHAR)) {
            continue;
        }
        // Erased, not blanks: a viewer then keeps the color of the text there
        // too, and shows its cursor in it. In the usual color it may not be seen.
        if let Some((bg, fg)) = ink && is_painted(cell, bg) {
            let end = (c..cols).find(|c| !is_painted(&row[Column(*c)], bg)).unwrap_or(cols);
            if end < cols || !wraps(grid, l) {
                pen.change(Pen { fg: Some(fg), bg: Some(bg), ..Pen::default() }, out);
                let _ = write!(out, "\x1b[{}X", end - c);
                if end < cols {
                    let _ = write!(out, "\x1b[{}C", end - c);
                }
                skip = end;
                continue;
            }
        }
        pen.cell(cell, out);
        if wide(c) && !spacer(c + 1) || spacer(c) || leads {
            // Half of a wide character, the rest was overwritten.
            out.push(' ');
        } else if let stop = (c / 8 + 1) * 8 && tabs && cell.c == '\t' && !(c == 0 && wrapped) && stop < cols && (c..stop).all(|c| is_blank(&row[Column(c)])) {
            out.push('\t');
            skip = stop;
        } else {
            push_cell_text(out, cell);
        }
    }
    wraps(grid, l) && next.is_some()
}

fn css(cell: &Cell) -> String {
    let mut s = String::new();
    let rgb = |c: &Color| -> Option<Rgb> {
        match c {
            Color::Spec(rgb) => Some(*rgb),
            Color::Indexed(i) => Some(default_color(*i as usize)),
            Color::Named(n) if (*n as usize) < 16 => Some(default_color(*n as usize)),
            Color::Named(_) => None,
        }
    };
    let (mut fg, mut bg) = (rgb(&cell.fg), rgb(&cell.bg));
    if cell.flags.contains(Flags::INVERSE) {
        let f = fg.unwrap_or(default_color(256));
        let b = bg.unwrap_or(default_color(257));
        fg = Some(b);
        bg = Some(f);
    }
    if let Some(c) = fg {
        let _ = write!(s, "color:#{:02x}{:02x}{:02x};", c.r, c.g, c.b);
    }
    if let Some(c) = bg {
        let _ = write!(s, "background:#{:02x}{:02x}{:02x};", c.r, c.g, c.b);
    }
    if cell.flags.contains(Flags::BOLD) {
        s.push_str("font-weight:bold;");
    }
    if cell.flags.contains(Flags::ITALIC) {
        s.push_str("font-style:italic;");
    }
    // One declaration: a second text-decoration would replace the first
    match (cell.flags.intersects(Flags::ALL_UNDERLINES), cell.flags.contains(Flags::STRIKEOUT)) {
        (true, true) => s.push_str("text-decoration:underline line-through;"),
        (true, false) => s.push_str("text-decoration:underline;"),
        (false, true) => s.push_str("text-decoration:line-through;"),
        (false, false) => {}
    }
    s
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;
