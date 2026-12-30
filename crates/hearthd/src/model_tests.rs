//! Snapshot fidelity: restore a snapshot into a fresh model, continue both
//! with the same bytes, and require identical emulator state.

use super::*;
use alacritty_terminal::term::cell::Flags;

fn dump(m: &Model) -> String {
    let t = m.term();
    let g = t.grid();
    let mut s = String::new();
    let _ = writeln!(s, "size {}x{} hist {}", g.columns(), g.screen_lines(), g.history_size());
    let _ = writeln!(s, "mode {:?}", *t.mode() & !TermMode::empty());
    let _ = writeln!(s, "cursor {:?} wrap {} tmpl {:?}/{:?}/{:?}", g.cursor.point, g.cursor.input_needs_wrap, g.cursor.template.fg, g.cursor.template.bg, g.cursor.template.flags);
    let _ = writeln!(s, "saved {:?}", g.saved_cursor.point);
    let _ = writeln!(s, "title {:?} cwd {:?}", m.title, m.cwd);
    for l in line_range(g, true) {
        let row = &g[Line(l)];
        let _ = write!(s, "{l:>4}|");
        for c in 0..g.columns() {
            let cell = &row[Column(c)];
            push_cell_text(&mut s, cell);
            if cell.fg != Color::Named(NamedColor::Foreground) || cell.bg != Color::Named(NamedColor::Background) || !(cell.flags - Flags::WRAPLINE).is_empty() {
                let _ = write!(s, "{{{:?},{:?},{:?}}}", cell.fg, cell.bg, cell.flags - Flags::WRAPLINE);
            }
            if let Some(h) = cell.hyperlink() {
                let _ = write!(s, "<{}>", h.uri());
            }
        }
        let _ = writeln!(s, "|{}", row[Column(g.columns() - 1)].flags.contains(Flags::WRAPLINE));
    }
    s
}

fn feed(m: &mut Model, b: &[u8]) {
    m.advance(b);
    m.take_effects();
}

/// Attach at every split point of `prefix`, then continue with `suffix`.
fn check(name: &str, cols: u16, rows: u16, prefix: &[u8], suffix: &[u8], step: usize) {
    let points: Vec<usize> = (0..=prefix.len()).step_by(step).collect();
    check_at(name, cols, rows, prefix, suffix, &points);
}

/// Attach at each of `points` in `prefix`, then continue with `suffix`.
fn check_at(name: &str, cols: u16, rows: u16, prefix: &[u8], suffix: &[u8], points: &[usize]) {
    for &i in points {
        let mut a = Model::new(cols, rows, 1000);
        feed(&mut a, &prefix[..i]);
        let at = a.applied() as usize;
        let snap = a.snapshot();
        let mut b = Model::new(cols, rows, 1000);
        feed(&mut b, &snap);
        feed(&mut b, &prefix[at..]);
        feed(&mut b, suffix);
        feed(&mut a, &prefix[i..]);
        feed(&mut a, suffix);
        let (da, db) = (dump(&a), dump(&b));
        if da != db {
            panic!("{name}: split {i} (applied {at}) differs\n--- original\n{da}\n--- restored\n{db}\nsnapshot: {:?}", String::from_utf8_lossy(&snap));
        }
    }
}

/// Output recorded from real programs (tests/corpus/record.sh), attached
/// at seeded random points.
#[test]
fn recorded_programs_restore_exactly_at_random_points() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/corpus");
    let mut n = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        let path = e.unwrap().path();
        if path.extension().is_none_or(|x| x != "vt") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let mut seed = bytes.len() as u64 | 1;
        let mut points: Vec<usize> = (0..150)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed % (bytes.len() as u64 + 1)) as usize
            })
            .collect();
        points.extend([0, bytes.len()]);
        check_at(&path.display().to_string(), 80, 24, &bytes, b"", &points);
        n += 1;
    }
    assert!(n >= 6, "corpus missing: {n} recordings");
}

#[test]
fn plain_colored_history() {
    let mut p = Vec::new();
    for n in 0..40 {
        p.extend(format!("\x1b[3{}mline {n}\x1b[0m tail\r\n", n % 8).as_bytes());
    }
    p.extend(b"\x1b[1;4;38;2;10;20;30;48;5;200mstyled\x1b[0m prompt$ ");
    check("plain", 20, 5, &p, b"more\r\nnext", 7);
}

#[test]
fn wrapping_and_pending_wrap() {
    let p = b"abcdefghijklmnopqrstuvwxyz0123456789\r\n12345678901234567890";
    check("wrap", 20, 4, p, b"X\r\n", 1);
}

#[test]
fn unicode_wide_combining() {
    let p = "日本語テキスト e\u{301} 👍 ok 中文中文中文中文中文\r\n".as_bytes();
    check("unicode", 12, 4, p, "続き".as_bytes(), 1);
}

#[test]
fn alternate_screen_and_back() {
    let mut p = Vec::new();
    p.extend(b"primary 1\r\nprimary 2\r\n$ vim\r\n");
    p.extend(b"\x1b[?1049h\x1b[2J\x1b[H\x1b[7mALT TOP\x1b[0m\x1b[3;5Hmiddle\x1b[?1h\x1b=");
    check("alt", 16, 5, &p, b"\x1b[5;1Hbottom\x1b[?1049l\x1b[?1l\x1b>back$ ", 3);
}

/// The window is resized while vim is open; what is under it must fit too.
#[test]
fn a_resize_in_the_alternate_screen_reaches_the_primary_one() {
    let mut before = Vec::new();
    for i in 0..60 {
        before.extend(format!("\x1b[3{}mline {i} {}\x1b[0m\r\n", i % 8, "wrap ".repeat(i % 25)).into_bytes());
    }
    before.extend(b"$ vim\x1b7");
    let many: Vec<(u16, u16)> = (0..100).map(|i| (60 + i % 50, 20 + i % 13)).collect();
    for sizes in [&[(120, 40)][..], &[(37, 9)], &[(37, 9), (120, 40), (80, 24)], &many] {
        let mut a = Model::new(80, 24, 1000);
        feed(&mut a, &before);
        feed(&mut a, b"\x1b[?1049h\x1b[2J\x1b[Hin the editor");
        for (c, r) in sizes {
            a.resize(*c, *r);
        }
        let (cols, rows) = sizes[sizes.len() - 1];
        let mut b = Model::new(cols, rows, 1000);
        feed(&mut b, &a.snapshot());
        assert_eq!(dump(&a), dump(&b), "in the alternate screen, {sizes:?}");
        for m in [&mut a, &mut b] {
            feed(m, b"\x1b[?1049l\r\nback");
        }
        assert_eq!(dump(&a), dump(&b), "after leaving it, {sizes:?}");
    }
}

#[test]
fn scroll_region_origin_saved_cursor() {
    let p = b"head\r\n\x1b[2;4r\x1b[2;1Hin region 1\r\nr2\r\nr3\r\nr4 scrolls\x1b[1m\x1b7\x1b[0m\x1b[?6h\x1b[2;3H";
    check("region", 16, 6, p, b"X\r\nY\r\nZ\x1b8!\x1b[r\x1b[?6l\x1b[6;1Hend", 1);
}

#[test]
fn tabs_keep_their_columns() {
    check("tabs", 40, 5, b"\tmodified: x\r\na\tb\t\r\n\x1b[44m\tc\x1b[0m\r\n", b"\td", 1);
    let mut m = Model::new(40, 5, 100);
    feed(&mut m, b"\tmodified\r\na\tb\t\r\n");
    assert_eq!(m.capture_text(false, false), "        modified\na       b\n");
}

#[test]
fn a_directory_on_another_host_is_ignored() {
    let mut m = Model::new(40, 5, 100);
    m.hostname = Some("desk".into());
    feed(&mut m, b"\x1b]7;file://desk/home/a\x07\x1b]7;file://server/srv\x07");
    assert_eq!(m.cwd.as_deref(), Some("/home/a"));
    feed(&mut m, b"\x1b]7;file:///b\x07");
    assert_eq!(m.cwd.as_deref(), Some("/b"));
}

#[test]
fn tab_stops() {
    // Cleared one by one, all at once, set by hand; used after the attach.
    check("one", 40, 5, b"a\x1b[9G\x1b[g\x1b[13G\x1bH\x1b[1;1H", b"\tX\tY\r\n\tZ", 1);
    check("all", 40, 5, b"x\ty\x1b[3g\x1b[5G\x1bH\x1b[20G\x1bH\r\n\tp", b"\tX\tY\x1b[ZQ", 1);
    check("alt", 40, 5, b"\x1b[3g\x1b[5G\x1bH\rmain\x1b[?1049h\x1b[11G\x1bH\r", b"\tX\tY\x1b[?1049l\r\n\tZ", 1);
    check("reset", 40, 5, b"\x1b[3g\x1bcz", b"\tX", 1);
    // Resized in between: new columns get the usual stops.
    let mut a = Model::new(20, 5, 100);
    feed(&mut a, b"\x1b[3g\x1b[5G\x1bH\r");
    a.resize(12, 5);
    a.resize(40, 5);
    let mut b = Model::new(40, 5, 100);
    feed(&mut b, &a.snapshot());
    for m in [&mut a, &mut b] {
        feed(m, b"\tA\tB\tC");
    }
    assert_eq!(dump(&a), dump(&b));
}

/// Copied from a window that was opened again, a Makefile must still work.
#[test]
fn a_tab_is_still_a_tab() {
    let mut m = Model::new(40, 5, 100);
    feed(&mut m, b"all:\r\n\techo a\tb");
    let (snap, text) = (String::from_utf8(m.snapshot()).unwrap(), m.text(usize::MAX));
    assert!(snap.contains("\techo a\tb") && text.contains("\techo a\tb"), "{snap:?} {text:?}");
    // Written over, colored, at the edge, and wrapped at another width.
    check("over", 40, 5, b"\tone\ttwo\rab\x1b[4Gc\r\n\t\x1b[3Gx", b"!", 1);
    check("color", 40, 5, b"\x1b[41m\ta\tb\x1b[0m\tc\x1b[44m\x1b[K\r\n\x1b[4m\td", b"\te", 1);
    check("edge", 20, 5, b"a\tb\tc\td\r\n0123456789012345\t\tz", b"\r\n\tf", 1);
    check_at("after a wrap", 16, 5, b"0123456789012345 \x08\tx\r\n", b"!", &[22]);
    for cols in 5..45 {
        for text in ["ab\tcd\tef gh\r\n\tx\ty\r\nend", "0123456789012345\tx\r\n0123456789\t\tyy\r\nend"] {
            let mut a = Model::new(30, 5, 100);
            feed(&mut a, text.as_bytes());
            a.resize(cols, 5);
            let mut b = Model::new(cols, 5, 100);
            feed(&mut b, &a.snapshot());
            assert_eq!(dump(&a), dump(&b), "{cols}");
        }
    }
}

#[test]
fn modes_title_cwd_links() {
    let p = b"\x1b]2;my title\x07\x1b]7;file://host/home/u%20x\x07\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[?25l\x1b[4h\x1b]8;;https://e.x\x1b\\link\x1b]8;;\x1b\\ text\x1b[5 q";
    check("modes", 20, 4, p, b"\x1b[1;1Hins", 1);
}

/// What `tput init` and `tset` send first is no reason to clear the screen.
#[test]
fn the_first_message_of_tput_init_leaves_the_screen_alone() {
    let mut m = Model::new(20, 4, 50);
    feed(&mut m, b"one\r\ntwo\x1b[!p\x1b[?3;4l\x1b[4l\x1b>\x1b[?3h!");
    assert_eq!(m.capture_text(false, false).trim_end(), "one\ntwo!");
}

#[test]
fn the_cursor_has_the_shape_a_program_chose() {
    // None chosen, also after a program gave it back: the user's own.
    for (seq, want) in [("", None), ("\x1b[2 q\x1b[0 q", None), ("\x1b[2 q", Some("\x1b[2 q")), ("\x1b[1 q", Some("\x1b[1 q")), ("\x1b[5 q\x1b[?12l", Some("\x1b[5 q")), ("\x1b[4 q", Some("\x1b[4 q"))] {
        let mut m = Model::new(20, 4, 50);
        feed(&mut m, seq.as_bytes());
        let snap = String::from_utf8(m.snapshot()).unwrap();
        assert_eq!(snap.find(" q").map(|i| &snap[i - 3..i + 2]), want, "{seq:?}");
    }
}

/// An editor with colors of its own: a viewer shows its cursor on an empty line
/// in the color of the text, as the cells there are erased with that one set.
#[test]
fn a_cursor_on_a_painted_empty_line_can_be_seen() {
    let screen = b"\x1b[?1049h\x1b[38;2;192;202;245;48;2;26;27;38m\x1b[2J\x1b[H\r\n\r\n  let x\x1b[K\r\n\x1b[44mstatus   \x1b[1;1H";
    let mut m = Model::new(20, 4, 50);
    feed(&mut m, screen);
    let snap = String::from_utf8(m.snapshot()).unwrap();
    assert!(snap.contains("38;2;192;202;245;48;2;26;27;38m\x1b[20X"), "{snap:?}");
    check("painted", 20, 4, screen, b"ab\x1b[3;1Hc\x1b[?1049l", 1);
}

#[test]
fn a_history_of_uneven_lines_is_cut_where_it_has_to_be() {
    let colored = |n: usize| (0..n).map(|i| format!("\x1b[38;2;{};9;{}mx", i % 256, i % 7)).collect::<String>() + "\x1b[0m";
    let max = 200_000;
    for (name, old, new) in [
        ("colored, then plain", (colored(78) + "\r\n").repeat(1000), "plain\r\n".repeat(2000)),
        ("empty, then just too much", "\r\n".repeat(20_000), (colored(78) + "\r\n").repeat(180)),
        ("wrapped and colored", "\x1b[31m".to_string() + &"red and long ".repeat(4000), (colored(500) + "\r\n").repeat(30)),
        ("links", (0..20_000).map(|i| format!("\x1b]8;id={i};a\x1b\\x\r\n")).collect(), String::new()),
        ("links that wrap", (0..3_000).map(|i| format!("\x1b]8;id={i};a\x1b\\{}\x1b]8;;\x1b\\", "x".repeat(81))).collect(), String::new()),
        ("wide", "日本語のテキスト".repeat(9000), String::new()),
    ] {
        let mut m = Model::new(80, 5, 30_000);
        feed(&mut m, (old + &new).as_bytes());
        assert!(m.snapshot().len() > max, "{name}");
        for out in [m.snapshot_within(max), m.text(max).into_bytes()] {
            assert!(out.len() <= max && out.len() > max * 3 / 4, "{name}: {}", out.len());
        }
        let mut again = Model::new(80, 5, 30_000);
        again.advance(&m.snapshot_within(max));
        let (all, kept) = (m.capture_text(true, false), again.capture_text(true, false));
        assert_eq!(again.capture_text(false, false), m.capture_text(false, false), "{name}");
        // The first row kept may be the middle of a line.
        let kept = kept.split_once('\n').map_or("", |k| k.1);
        assert!(all.ends_with(kept), "{name}");
    }
}

#[test]
fn an_oversized_snapshot_drops_the_oldest_history() {
    let mut m = Model::new(30, 5, 1000);
    for i in 0..600 {
        feed(&mut m, format!("\x1b[38;2;{};9;9mline {i}\x1b[0m\r\n", i % 256).as_bytes());
    }
    let full = m.snapshot();
    assert_eq!(m.snapshot_within(full.len()), full, "a snapshot that fits is unchanged");
    let max = full.len() / 3;
    let small = m.snapshot_within(max);
    assert!(small.len() <= max && small.len() > max * 3 / 4, "{} of {max}", small.len());
    let mut v = Model::new(30, 5, 1000);
    feed(&mut v, &small);
    // Same screen, and the newest history is kept.
    let screen = |m: &Model| m.capture_text(false, false);
    assert_eq!(screen(&v), screen(&m));
    let hist = v.capture_text(true, false);
    assert!(hist.contains("line 590") && !hist.contains("line 10\n"), "{hist}");
    // The same under a full-screen program.
    let before = screen(&m);
    feed(&mut m, b"\x1b[?1049hfull screen app");
    let alt = m.snapshot_within(max);
    assert!(alt.len() <= max);
    let mut v = Model::new(30, 5, 1000);
    feed(&mut v, &alt);
    assert_eq!(screen(&v), screen(&m));
    feed(&mut v, b"\x1b[?1049l");
    assert_eq!(screen(&v), before);
    assert!(v.capture_text(true, false).contains("line 590"));
}

#[test]
fn html_keeps_underline_and_strike_together() {
    let mut m = Model::new(20, 2, 10);
    feed(&mut m, b"\x1b[4;9mx\x1b[0m \x1b[9my\x1b[0m");
    let h = m.capture_html(false);
    assert!(h.contains("text-decoration:underline line-through;"), "{h}");
    assert!(h.contains("text-decoration:line-through;"), "{h}");
}

#[test]
fn osc7_percent_before_multibyte_char_does_not_panic() {
    let mut m = Model::new(80, 24, 100);
    feed(&mut m, "\x1b]7;file://h/%a\u{e9}\x07".as_bytes());
    assert_eq!(m.cwd.as_deref(), Some("/%a\u{e9}"));
    feed(&mut m, b"\x1b]7;file://h/a%20b\x07");
    assert_eq!(m.cwd.as_deref(), Some("/a b"));
}

#[test]
fn vowel_signs_beside_their_letter_and_soft_hyphens_take_a_cell() {
    // As VTE and `wcwidth` have it, in cells.
    for (text, cells) in [("আমার", 4), ("நான்", 3), ("മലയാളം", 6), ("Donau\u{ad}dampf", 11), ("नमस्ते", 4), ("ꦱ\u{a9c0}", 2), ("ᬓ\u{1b44}", 2)] {
        for split in 0..=text.len() {
            let mut m = Model::new(40, 5, 100);
            m.advance(&text.as_bytes()[..split]);
            m.advance(&text.as_bytes()[split..]);
            assert_eq!(m.term.grid().cursor.point.column.0, cells, "{text}, split at {split}");
            assert_eq!(m.text(usize::MAX).trim_end(), text, "split at {split}");
        }
    }
    // At the edge the next one goes to the next row.
    let mut m = Model::new(4, 5, 100);
    m.advance("abc\u{9be}\u{9be}".as_bytes());
    assert_eq!((m.term.grid().cursor.point.line.0, m.term.grid().cursor.point.column.0), (1, 1));
}

#[test]
fn split_inside_utf8_and_sequences_is_exact() {
    let p = "\x1b[38;5;196mr\u{e9}d\x1b]0;t\u{e9}tle\x1b\\ \u{1f600}\x1bP$qm\x1b\\ ok".as_bytes();
    check("splits", 20, 3, p, b" done", 1);
}

#[test]
fn queries_are_answered_once_by_model() {
    let mut m = Model::new(80, 24, 100);
    m.advance(b"\x1b[5;7H\x1b[6n\x1b[c\x1b]7501;?\x1b\\");
    let replies: Vec<Vec<u8>> = m.take_effects().into_iter().filter_map(|e| if let Effect::Reply(r) = e { Some(r) } else { None }).collect();
    assert_eq!(replies[0], b"\x1b[5;7R");
    assert!(replies[1].starts_with(b"\x1b[?"));
    assert_eq!(replies[2], hearth_core::osc7501::REPLY);
}

#[test]
fn osc_9_and_777_ask_for_a_notification() {
    let notes = |input: &[u8]| -> Vec<(Option<String>, String)> {
        let mut m = Model::new(80, 24, 100);
        m.advance(input);
        m.take_effects().into_iter().filter_map(|e| if let Effect::Notify { title, body } = e { Some((title, body)) } else { None }).collect()
    };
    assert_eq!(notes(b"\x1b]9;build finished\x07"), [(None, "build finished".to_string())]);
    assert_eq!(notes(b"\x1b]9;3 tests failed\x1b\\"), [(None, "3 tests failed".to_string())]);
    assert_eq!(notes(b"\x1b]777;notify;CI;all green\x07"), [(Some("CI".to_string()), "all green".to_string())]);
    // ConEmu's numbered OSC 9 forms (9;4 is progress) and other 777 verbs are not text.
    assert!(notes(b"\x1b]9;4;1;50\x07\x1b]9;1;100\x07\x1b]9;9;/tmp\x07\x1b]777;preexec\x07\x1b]9;\x07").is_empty());
    let mut m = Model::new(80, 24, 100);
    m.advance(b"\x1b]9;4;1;50\x07");
    assert!(m.take_effects().iter().any(|e| matches!(e, Effect::StatusChanged)), "9;4 progress still works");
}

#[test]
fn kitty_keyboard_is_not_offered() {
    let mut m = Model::new(80, 24, 100);
    m.advance(b"\x1b[?u\x1b[>1u");
    let replies: Vec<Effect> = m.take_effects().into_iter().filter(|e| matches!(e, Effect::Reply(_))).collect();
    assert!(replies.is_empty(), "the app cannot send kitty keys, so the query must go unanswered");
    assert!(!String::from_utf8_lossy(&m.snapshot()).contains("\x1b[>"));
}

#[test]
fn osc7501_and_prompt_lifecycle() {
    let mut m = Model::new(80, 24, 100);
    m.advance(b"\x1b]7501;state=working:app=x\x1b\\\x1b]7501;state=done:id=a\x07");
    assert_eq!(m.status.records().len(), 2);
    // The prompt of shells with integration, and that of systemd's profile
    // for bash. The latter says too when a command starts.
    for prompt in [&b"\x1b]133;A\x07"[..], b"\x1b]3008;start=1f-2;type=shell;user=me\x1b\\"] {
        m.advance(b"\x1b]7501;state=working:app=x\x1b\\\x1b]3008;start=3a;type=command;cwd=/\x1b\\");
        assert_eq!(m.status.records().len(), 2);
        m.advance(prompt);
        let r = m.status.records();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].id, "a");
    }
}

#[test]
fn capture_formats() {
    let mut m = Model::new(20, 3, 100);
    m.advance(b"a<b>\r\n\x1b[31mred\x1b[0m");
    assert_eq!(m.capture_text(false, false), "a<b>\nred\n");
    let h = m.capture_html(false);
    assert!(h.contains("a&lt;b&gt;"));
    assert!(h.contains("color:#cc6666"));
}


/// Random output: the model and its snapshots must not panic, and a restored
/// snapshot must itself be restorable.
#[test]
fn random_output_never_panics_the_model() {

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

    let mut rng = Rng(0xdeadbeefcafef00d);
    for _ in 0..60 {
        let mut a = Model::new(40, 10, 100);
        let data = rng.bytes(3000);
        let mut fed = 0;
        while fed < data.len() {
            let n = (1 + rng.next() as usize % 200).min(data.len() - fed);
            feed(&mut a, &data[fed..fed + n]);
            fed += n;
            if rng.next() % 5 == 0 {
                let mut b = Model::new(40, 10, 100);
                feed(&mut b, &a.snapshot());
                let _ = b.snapshot();
            }
            if rng.next() % 17 == 0 {
                a.resize(20 + (rng.next() % 60) as u16, 3 + (rng.next() % 20) as u16);
            }
        }
    }
}

#[test]
fn capture_can_join_soft_wrapped_rows() {
    let mut m = Model::new(10, 4, 100);
    feed(&mut m, b"0123456789abcdef\r\nshort  \r\n");
    assert_eq!(m.capture_text(false, false), "0123456789\nabcdef\nshort\n");
    assert_eq!(m.capture_text(false, true), "0123456789abcdef\nshort\n");
}

#[test]
fn dropping_the_history_keeps_the_screen() {
    let lines: String = (0..100).map(|i| format!("\x1b[3{}mline {i}\x1b[0m\r\n", i % 8)).collect();
    for tail in ["prompt$ ", "\x1b[?1049h\x1b[5;3H\x1b[1mfull screen\x1b[0m"] {
        let mut m = Model::new(40, 10, 1000);
        feed(&mut m, lines.as_bytes());
        feed(&mut m, tail.as_bytes());
        let screen = |m: &Model| (m.capture_text(false, false), m.capture_html(false), m.cursor(), m.alt_screen());
        let before = screen(&m);
        m.drop_history();
        assert_eq!(screen(&m), before);
        assert_eq!(m.term().grid().history_size(), 0);
        assert!(m.snapshot().len() < 2000);
    }
}

#[test]
fn entering_the_alternate_screen_costs_nothing_with_a_long_history() {
    let mut m = Model::new(80, 24, 100_000);
    for i in 0..20_000 {
        feed(&mut m, format!("line {i}\r\n").as_bytes());
    }
    let t = std::time::Instant::now();
    feed(&mut m, &b"\x1b[?1049h\x1b[?1049l".repeat(1000));
    assert!(t.elapsed() < std::time::Duration::from_secs(3), "{:?}", t.elapsed());
}

#[test]
fn an_endless_string_or_accent_takes_no_memory() {
    let mut m = Model::new(20, 3, 10);
    feed(&mut m, b"before\r\n\x1b]");
    for _ in 0..80 {
        feed(&mut m, &[b'x'; 65536]);
    }
    assert_eq!(m.applied(), 80 * 65536 + 10);
    // Who comes now skips the rest as well.
    let mut v = Model::new(20, 3, 10);
    let mut bytes = m.snapshot();
    bytes.extend(m.unfinished().unwrap());
    feed(&mut v, &bytes);
    for m in [&mut m, &mut v] {
        feed(m, b"xx\x07after");
        assert_eq!(m.capture_text(false, false).trim_end(), "before\nafter");
        assert!(m.unfinished().is_none());
    }
    for _ in 0..100 {
        feed(&mut m, "\u{301}".repeat(1000).as_bytes());
    }
    assert!(m.snapshot().len() < 1000);
    // Also when the text goes on after them.
    feed(&mut m, format!("a{}bcé\r\n", "\u{301}".repeat(5000)).as_bytes());
    assert!(m.snapshot().len() < 1000);
    assert!(m.capture_text(false, false).contains("bcé"));
    assert!(m.capture_text(false, false).contains("after\u{301}"));
}

#[test]
fn synchronized_updates_apply_at_once_among_other_modes_too() {
    let mut m = Model::new(20, 3, 10);
    feed(&mut m, b"\x1b[?25;2026hhidden");
    assert!(m.capture_text(false, false).contains("hidden"));
    feed(&mut m, b"\x1b[?2026l more");
    assert!(m.capture_text(false, false).contains("hidden more"));
}

#[test]
fn rows_stay_where_they_are_after_a_full_one_and_half_characters() {
    for (s, rows) in [
        // As wide as the terminal, and the cursor in the empty row after it.
        ("top\r\n\r\n0123456789a\x08 ", ["top", "", "0123456789", ""]),
        ("top\r\n0123456789a\x1b[2Kb\x1b[2K\r\nend", ["top", "0123456789", "", "end"]),
        ("\x1b[2;10H日本\x1b[1L", ["", "", "", "日本"]),
        ("😀e\x08\x08\x1b[44m\x1b[0J\r\nend", ["", "end", "", ""]),
        ("日本\x1b[1;2Hx\r\nend", [" x本", "end", "", ""]),
    ] {
        let mut a = Model::new(10, 4, 50);
        feed(&mut a, s.as_bytes());
        let mut b = Model::new(10, 4, 50);
        feed(&mut b, &a.snapshot());
        let text = b.capture_text(false, false);
        let shown: Vec<&str> = text.split('\n').map(str::trim_end).chain([""; 4]).take(4).collect();
        assert_eq!(shown, rows, "{s:?}");
        assert_eq!(b.term.grid().history_size(), 0, "{s:?}");
    }
}

/// Where xterm and VTE put the cursor, and the emulator by itself does not.
#[test]
fn the_cursor_goes_where_viewers_put_it() {
    for (s, at) in [
        // Leaving the full-screen view twice, or without having entered it.
        ("ab\x1b[?1049h\x1b[?1049l\r\n\r\nc\x1b[?1049l", (0, 2)),
        ("ab\r\n\x1b[?1049l", (0, 0)),
        ("a\x1b[?1049hbc\x1b[?1049h", (0, 3)),
        ("abc\r\nd\x1b[?6l", (0, 0)),
        ("abc\x1b[2L", (0, 0)),
        ("abc\x1b[M", (0, 0)),
        ("\x1b[2;4r\x1b[6;3H\x1b[L", (5, 2)),
        // Up and down stay in the scroll region they start in.
        ("\x1b[2;4r\x1b[3;3H\x1b[9B", (3, 2)),
        ("\x1b[2;4r\x1b[3;3H\x1b[9A", (1, 2)),
        ("\x1b[2;4r\x1b[3;3H\x1b[9E", (3, 0)),
        ("\x1b[2;4r\x1b[5;3H\x1b[9B", (5, 2)),
    ] {
        let mut m = Model::new(10, 6, 50);
        feed(&mut m, s.as_bytes());
        let p = m.term.grid().cursor.point;
        assert_eq!((p.line.0, p.column.0), at, "{s:?}");
    }
    let mut m = Model::new(10, 6, 50);
    feed(&mut m, b"\x1b[?1049hold\x1b[?1049h");
    assert_eq!(m.capture_text(false, false).trim(), "");
    let mut m = Model::new(10, 6, 50);
    feed(&mut m, b"one\r\ntwo\x1b[1J\r\nthree");
    assert_eq!(m.capture_text(false, false).trim(), "three");
}

/// As VTE does, which is what the user sees while resizing.
#[test]
fn narrowing_keeps_the_first_rows_on_the_screen() {
    let prompt = "0123456789abcdefgh\r\n$ ";
    for (before, first) in [
        // Nothing scrolled off yet: everything that fits stays.
        ("", "0123456789"),
        // After `clear` the rows above the cursor's line stay as many.
        ("old\r\n\x1b[H\x1b[2J\x1b[3J", "abcdefgh"),
    ] {
        for (enter, leave) in [("", ""), ("\x1b[?1049h", "\x1b[?1049l")] {
            let mut m = Model::new(20, 6, 50);
            feed(&mut m, format!("{before}{prompt}{enter}").as_bytes());
            m.resize(10, 6);
            feed(&mut m, format!("{leave}x").as_bytes());
            let text = m.capture_text(false, false);
            assert_eq!(text.lines().next(), Some(first), "{before:?} {enter:?} {text:?}");
            assert!(text.contains("$ x"), "{text:?}");
        }
    }
}

#[test]
fn a_resize_leaves_the_rows_and_the_cursor_where_viewers_have_them() {
    let text = "0123456789abcdefgh";
    // (before, new size, after): the first row, and what `X` typed next is after.
    for (before, (cols, rows), leave, first, typed) in [
        // zsh clears below its prompt, which makes the empty rows count.
        (format!("{text}\r\n$ \x1b[J"), (10, 6), "", "abcdefgh", "$ X"),
        // The cursor in the middle of a wrapped command.
        (format!("$ {text}{text}\x1b[A\r"), (10, 6), "", "$ 01234567", "X"),
        // A menu below the cursor's line goes, not the line.
        (format!("\x1b[2J\x1b[H$ cmd\r\n{text}\r\n{text}\r\n{text}\r\n{text}\r\n{text}\x1b[1;6H"), (10, 6), "", "$ cmdX", "$ cmdX"),
        // The blank after the prompt goes to the next row.
        (format!("{text}\r\n123456789$ "), (10, 6), "", "0123456789", " X"),
        // The saved cursor stays with its text.
        (format!("{text}\r\n$ \x1b7\r\nmore"), (10, 6), "\x1b8", "0123456789", "$ X"),
        // Narrower and lower at once.
        (format!("{text}\r\n{text}\r\n$ "), (10, 3), "", "0123456789", "$ X"),
        // Wider: wrapped rows become one again.
        (format!("{text}{text}{text}\r\n$ "), (60, 6), "", &*[text; 3].concat(), "$ X"),
    ] {
        for (enter, exit) in [("", ""), ("\x1b[?1049h", "\x1b[?1049l")] {
            if !enter.is_empty() && !leave.is_empty() {
                continue; // It saves the cursor itself.
            }
            let mut m = Model::new(20, 6, 50);
            feed(&mut m, format!("{before}{enter}").as_bytes());
            m.resize(cols, rows);
            feed(&mut m, format!("{exit}{leave}X").as_bytes());
            let shown = m.capture_text(false, false);
            assert!(shown.lines().any(|l| l.starts_with(typed)), "{before:?} {enter:?}: {shown:?}");
            if rows == 6 {
                assert!(shown.starts_with(first) || typed == "X" && shown.starts_with('X'), "{before:?} {enter:?}: {shown:?}");
            }
        }
    }
}

#[test]
fn a_line_is_one_row_again_after_narrow_and_wide() {
    let mut m = Model::new(20, 6, 50);
    feed(&mut m, b"\x1b[2J\x1b[H\x1b[3J0123456789abcdef$");
    for cols in [10, 30] {
        m.resize(cols, 6);
    }
    assert_eq!((m.term.grid().history_size(), m.term.grid().cursor.point), (0, Point::new(Line(0), Column(17))));
    assert!(!wraps(m.term.grid(), 0));
}

/// As VTE 0.84 has it.
#[test]
fn a_resize_near_a_full_row_keeps_the_cursor() {
    // Size, output, new size, cursor. bash prints " \r" when its line fills the row.
    for (from, text, to, at) in [
        ((20, 6), "out\r\nuser@host:~$ abcdefg \r", (24, 6), (1, 20)),
        ((20, 6), "out\r\nuser@host:~$ abcdefg \r", (19, 6), (2, 1)),
        ((11, 14), "日cx bbb \r\nabéééa\r\n$ ", (11, 15), (2, 2)),
    ] {
        let mut m = Model::new(from.0, from.1, 50);
        feed(&mut m, text.as_bytes());
        m.resize(to.0, to.1);
        assert_eq!(m.term.grid().cursor.point, Point::new(Line(at.0), Column(at.1)), "{text:?} to {to:?}");
        assert!(!m.capture_text(true, false).contains(MARK));
    }
}

#[test]
fn blanks_that_wrapped_are_no_trouble_on_a_resize() {
    for cols in [20, 11, 9, 4] {
        let mut m = Model::new(10, 6, 50);
        feed(&mut m, b"           \x1b[H");
        m.resize(cols, 6);
        m.resize(cols + 7, 9);
        assert_eq!(m.term.grid().cursor.point, Point::new(Line(0), Column(0)));
    }
}

#[test]
fn the_rows_a_full_screen_program_used_are_there_after_it() {
    for mode in [47, 1047, 1049] {
        let mut m = Model::new(20, 6, 50);
        // Around the older two programs save the cursor themselves.
        feed(&mut m, format!("0123456789abcdefghi\x1b7\x1b[?{mode}h\x1b[2J\x1b[6;1Hstatus").as_bytes());
        assert!(m.alt_screen() && !m.capture_text(false, false).contains("abc"), "{mode}");
        let mut during = Model::new(20, 6, 50);
        during.advance(&m.snapshot());
        for m in [&mut m, &mut during] {
            feed(m, format!("\x1b[?{mode}l").as_bytes());
            assert_eq!(m.cursor().0, if mode == 1049 { 0 } else { 5 }, "{mode}");
            feed(m, b"\x1b8");
            assert_eq!(m.capture_text(false, false).trim_end(), "0123456789abcdefghi", "{mode}");
        }
        m.resize(10, 6);
        assert_eq!(m.capture_text(false, false).trim_end(), "abcdefghi", "{mode}");
        let mut again = Model::new(10, 6, 50);
        again.advance(&m.snapshot());
        assert_eq!(again.capture_text(true, false).trim_end(), m.capture_text(true, false).trim_end(), "{mode}");
    }
}

/// Only some of the empty rows exist: a viewer that attaches gets those.
#[test]
fn a_snapshot_has_as_many_rows_as_there_are() {
    let mut m = Model::new(26, 13, 50);
    feed(&mut m, b"\x1b[H\x1b[2J\x1b[3Jone\r\ntwo\r\nthree\r\n$ ");
    m.resize(70, 11);
    m.resize(70, 13);
    assert_eq!(m.made, 11);
    let mut viewer = Model::new(70, 13, 50);
    viewer.advance(&m.snapshot());
    assert_eq!(viewer.made, 11);
}

#[test]
fn a_prompt_is_whole_again_after_a_slow_drag() {
    for reattach in [false, true] {
        let mut m = Model::new(20, 6, 50);
        feed(&mut m, b"some output\r\nuser@host:~$ ");
        for cols in [13, 12, 11, 12, 13, 14, 20] {
            m.resize(cols, 6);
            if reattach {
                let mut viewer = Model::new(cols, 6, 50);
                viewer.advance(&m.snapshot());
                assert_eq!(viewer.term.grid().cursor.point, m.term.grid().cursor.point);
                m = viewer;
            }
        }
        feed(&mut m, b"X");
        assert_eq!(m.capture_text(false, false).trim_end(), "some output\nuser@host:~$ X", "{reattach}");
    }
}

#[test]
fn the_cursor_stays_on_its_character_through_resizes() {
    let mut r = 1u32;
    let mut next = |n: u32| {
        r = r.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (r >> 16) % n
    };
    let mut checked = 0;
    for case in 0..1500 {
        let mut m = Model::new(40, 12, 200);
        let mut text = ["", "\x1b[2J\x1b[H", "old\r\nrows\r\n\x1b[H\x1b[2J\x1b[3J"][next(3) as usize].to_string();
        let lines = 1 + next(20);
        // One that is on the screen, whatever wraps before it.
        let marked = lines - 1 - next(lines.min(4));
        for l in 0..lines {
            for _ in 0..next(70) {
                text.push_str(["a", "b", "é", "c ", "日"][next(5) as usize]);
            }
            if l == marked {
                text.push_str("\x1b7M");
            }
            for _ in 0..next(20) {
                text.push('d');
            }
            if l + 1 < lines {
                text.push_str("\r\n");
            }
        }
        feed(&mut m, format!("{text}\x1b8").as_bytes());
        let under = |m: &Model| m.term.grid()[m.term.grid().cursor.point].c;
        if under(&m) != 'M' {
            continue;
        }
        let mut sizes = vec![];
        for _ in 0..5 {
            sizes.push((8 + next(60) as u16, 4 + next(16) as u16));
            let (cols, rows) = *sizes.last().unwrap();
            m.resize(cols, rows);
            if !m.capture_text(false, false).contains('M') {
                break; // Scrolled out, as the end of its line stays in view.
            }
            checked += 1;
            assert_eq!(under(&m), 'M', "case {case}, {sizes:?}, {text:?}\n{}", m.capture_text(false, false));
        }
    }
    assert!(checked > 2000, "{checked}");
}

#[test]
fn a_resize_of_any_screen_keeps_the_cursor_in_it() {
    for (n, start) in ["", "a\r\nb", "\x1b[?1049h", "\x1b[2;3r\x1b[?6h", "日本日本日本日本日本日本"].iter().enumerate() {
        let mut m = Model::new(20, 6, 30);
        feed(&mut m, start.as_bytes());
        let mut r = n as u32 + 7;
        for _ in 0..400 {
            r = r.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let (cols, rows) = (1 + (r >> 8) % 45, 1 + (r >> 16) % 14);
            m.resize(cols as u16, rows as u16);
            let bytes = [&b"word "[..], "é──".as_bytes(), b"\r\n", b"\x1b[A", b"\x1b[J", b"\x1b7", b"\x1b8", b"\x1b[30;40H", b"           ", b"\x1b[H", b"\r\n\r\n\r\n"];
            feed(&mut m, bytes[(r >> 24) as usize % bytes.len()]);
            let mut again = Model::new(m.cols(), m.rows(), 30);
            again.advance(&m.snapshot());
            assert_eq!(again.capture_text(false, false), m.capture_text(false, false));
        }
    }
}

#[test]
fn modes_in_one_sequence_apply_in_order() {
    let mut m = Model::new(10, 6, 50);
    feed(&mut m, b"ab\r\ncd\x1b[?1049h\x1b[?6;1049lX");
    assert_eq!(m.capture_text(false, false).trim_end(), "ab\ncdX");
    // Up and down in a scroll region, with the cursor counted from its top.
    let mut m = Model::new(10, 6, 50);
    feed(&mut m, b"\x1b[2;4r\x1b[?6h\x1b[BX");
    assert_eq!(m.capture_text(false, false).trim_end(), "\n\nX");
    // A region of one row is ignored.
    let mut m = Model::new(10, 6, 50);
    feed(&mut m, b"\x1b[2;4r\x1b[5;5r\x1b[3;1H\x1b[9BX");
    assert_eq!(m.capture_text(false, false).trim_end(), "\n\n\nX");
}

/// Waiting for a text: what was there before is never found, also when the
/// scrollback fills up meanwhile, and what is new is, however fast it goes by.
#[test]
fn only_new_text_is_waited_for() {
    let lines = |m: &mut Model, word: &str, n: usize| (0..n).for_each(|i| feed(m, format!("{word} {i}\r\n").as_bytes()));
    // A scrollback of three lines: the old ones leave it one at a time.
    let mut m = Model::new(40, 3, 3);
    feed(&mut m, b"A\r\nB\r\nMARK\r\n1\r\n2\r\n");
    let mut last = None;
    for i in 3..9 {
        assert!(!m.shows("MARK", &mut last), "before line {i}");
        feed(&mut m, format!("{i}\r\n").as_bytes());
    }
    for r in (1..41u32).map(|i| i.wrapping_mul(2654435761) >> 7) {
        let (a, b, c) = (r as usize % 300, (r >> 9) as usize % 100, 1 + (r >> 16) as usize % 50);
        let mut m = Model::new(40, 10, 500);
        lines(&mut m, "line", a);
        feed(&mut m, b"MARK\r\n");
        lines(&mut m, "then", 20 + b);
        let mut last = None;
        assert!(!m.shows("MARK", &mut last));
        let mut n = 0;
        while m.capture_text(true, false).contains("MARK") {
            lines(&mut m, &format!("new {n}"), c);
            assert!(!m.shows("MARK", &mut last), "{a} {b} {c}, look {n}");
            n += 1;
        }
        // Full by now, or empty after a clear.
        if b % 2 == 0 {
            feed(&mut m, b"\x1b[H\x1b[2J\x1b[3J");
        }
        feed(&mut m, b"MARK\r\n");
        lines(&mut m, "after", 20 + a);
        assert!(m.shows("MARK", &mut last), "{a} {b} {c}, new");
        assert!(!m.shows("MARK", &mut last), "{a} {b} {c}, again");
    }
}

/// Checked with VTE: a wrap at the bottom brings a plain row, a line feed one
/// in the background color of the text.
#[test]
fn a_wrap_at_the_bottom_does_not_paint_the_new_row() {
    let painted = |m: &Model, line: i32| (0..20).filter(|c| m.term().grid()[Line(line)][Column(*c)].bg != Color::Named(NamedColor::Background)).count();
    for (text, want) in [
        ("\x1b[41m0123456789012345678901234", 5),
        ("0123456789012345678\x1b[42mtmp\x1b[0m\tusr", 2),
        ("\x1b[41m012345678901234567字字字", 4),
        ("\x1b[41m0123456789012345678字字", 4),
        ("\x1b[41m01234567890123456789\r\n", 20),
        // The last row but one of the screen, the last of the part that scrolls.
        ("\x1b[1;3r\x1b[3H\x1b[41m0123456789012345678901234", 5),
    ] {
        // In one piece, and a byte at a time.
        for step in [usize::MAX, 1] {
            let mut m = Model::new(20, 4, 100);
            (0..10).for_each(|i| feed(&mut m, format!("line {i}\r\n").as_bytes()));
            text.as_bytes().chunks(step).for_each(|b| feed(&mut m, b));
            let line = m.term().grid().cursor.point.line.0;
            assert_eq!(painted(&m, line), want, "{text:?} by {step}");
            let mut again = Model::new(20, 4, 100);
            feed(&mut again, &m.snapshot());
            assert_eq!(dump(&again), dump(&m), "{text:?} by {step}");
        }
    }
}
