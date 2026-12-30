//! Named keys for `send-keys` (e.g. `Enter`, `C-c`, `M-x`, `Up`, `F5`).

/// Encodes one key name to the bytes a terminal in normal (non-application)
/// cursor mode would send. `app_cursor` selects SS3 arrow sequences.
pub fn encode(name: &str, app_cursor: bool) -> Result<Vec<u8>, String> {
    let (mods, base) = split_mods(name);
    let ctrl = mods.contains(&'C');
    let alt = mods.contains(&'M');
    let shift = mods.contains(&'S');
    // xterm's number for the modifiers, in the sequences that can say them.
    let m = 1 + shift as u8 + 2 * alt as u8 + 4 * ctrl as u8;
    let letter = |c: char| if m > 1 { format!("\x1b[1;{m}{c}") } else if app_cursor { format!("\x1bO{c}") } else { format!("\x1b[{c}") };
    let tilde = |n: u8| if m > 1 { format!("\x1b[{n};{m}~") } else { format!("\x1b[{n}~") };
    let special = match base {
        "Up" => letter('A'),
        "Down" => letter('B'),
        "Right" => letter('C'),
        "Left" => letter('D'),
        "Home" => letter('H'),
        "End" => letter('F'),
        "Insert" => tilde(2),
        "Delete" | "DC" => tilde(3),
        "PageUp" | "PPage" => tilde(5),
        "PageDown" | "NPage" => tilde(6),
        "Tab" if shift => if alt { "\x1b\x1b[Z" } else { "\x1b[Z" }.into(),
        f if f.len() >= 2 && f.starts_with('F') && f[1..].parse::<u8>().is_ok() => match f[1..].parse::<u8>().unwrap() {
            n @ 1..=4 => {
                let c = (b'P' + n - 1) as char;
                if m > 1 { format!("\x1b[1;{m}{c}") } else { format!("\x1bO{c}") }
            }
            5 => tilde(15),
            n @ 6..=10 => tilde(n + 11),
            n @ 11..=12 => tilde(n + 12),
            _ => return Err(format!("unknown key {name}")),
        },
        _ => String::new(),
    };
    if !special.is_empty() {
        return Ok(special.into_bytes());
    }
    let mut out = match base {
        "Enter" | "Return" => b"\r".to_vec(),
        "Tab" => b"\t".to_vec(),
        "Space" => vec![if ctrl { 0 } else { b' ' }],
        "Escape" | "Esc" => b"\x1b".to_vec(),
        "BSpace" | "Backspace" => vec![if ctrl { 8 } else { 0x7f }],
        s if s.chars().count() == 1 => {
            let c = s.chars().next().unwrap();
            if ctrl {
                let lc = c.to_ascii_lowercase();
                let b = match lc {
                    'a'..='z' => lc as u8 - b'a' + 1,
                    '@' | ' ' | '2' => 0,
                    '[' | '3' => 0x1b,
                    '\\' | '4' => 0x1c,
                    ']' | '5' => 0x1d,
                    '^' | '6' => 0x1e,
                    '_' | '7' | '/' => 0x1f,
                    '?' | '8' => 0x7f,
                    _ => return Err(format!("no control code for {name}")),
                };
                vec![b]
            } else if shift {
                s.to_uppercase().into_bytes()
            } else {
                s.as_bytes().to_vec()
            }
        }
        _ => return Err(format!("unknown key '{name}'")),
    };
    if alt {
        out.insert(0, 0x1b);
    }
    Ok(out)
}

fn split_mods(name: &str) -> (Vec<char>, &str) {
    let mut mods = vec![];
    let mut rest = name;
    while rest.len() > 2 && rest.as_bytes()[1] == b'-' && matches!(rest.as_bytes()[0], b'C' | b'M' | b'S') {
        mods.push(rest.as_bytes()[0] as char);
        rest = &rest[2..];
    }
    (mods, rest)
}

/// A parsed key chord such as `ctrl+shift+t`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Chord {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    #[serde(rename = "super")]
    pub sup: bool,
    /// Lowercase key name: a single character or a named key.
    pub key: String,
}

const NAMED: &[&str] = &[
    "return", "enter", "tab", "escape", "space", "backspace", "delete", "insert", "home", "end",
    "pageup", "pagedown", "left", "right", "up", "down", "plus", "minus", "comma", "period",
    "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12",
];

/// Parses one chord. Errors name the bad part.
pub fn parse_chord(s: &str) -> Result<Chord, String> {
    let parts: Vec<&str> = s.split('+').collect();
    let (key, mods) = parts.split_last().ok_or("empty chord")?;
    let mut c = Chord { ctrl: false, shift: false, alt: false, sup: false, key: key.to_lowercase() };
    for m in mods {
        match m.to_lowercase().as_str() {
            "ctrl" | "control" => c.ctrl = true,
            "shift" => c.shift = true,
            "alt" => c.alt = true,
            "super" | "meta" => c.sup = true,
            other => return Err(format!("unknown modifier '{other}' in '{s}'")),
        }
    }
    if c.key.is_empty() || !(c.key.chars().count() == 1 || NAMED.contains(&c.key.as_str())) {
        return Err(format!("unknown key '{key}' in '{s}'"));
    }
    // As the key press is named.
    c.key = match c.key.as_str() {
        "enter" => "return",
        "," => "comma",
        "." => "period",
        "-" => "minus",
        k => k,
    }
    .into();
    let never = || format!("'{s}' never happens: write the character Shift gives, like 'ctrl+!' for Ctrl+Shift+1");
    if let Some(k) = c.key.chars().next().filter(|_| c.key.chars().count() == 1) {
        if k.is_alphabetic() {
            // `H` alone is Shift and h; `Ctrl+C` is how people write ctrl+c.
            c.shift |= mods.is_empty() && key.chars().any(char::is_uppercase);
        } else if c.shift {
            return Err(never());
        }
    } else if c.shift && ["comma", "period", "minus"].contains(&c.key.as_str()) {
        return Err(never());
    }
    // Shift may be needed to type it.
    c.shift &= c.key != "plus";
    Ok(c)
}

/// Parses a space-separated chord sequence (prefix chords then a final one).
pub fn parse_sequence(s: &str) -> Result<Vec<Chord>, String> {
    let v: Result<Vec<Chord>, String> = s.split_whitespace().map(parse_chord).collect();
    match v {
        Ok(v) if v.is_empty() => Err("empty key sequence".into()),
        other => other,
    }
}

/// What a terminal sends by itself to a program that asked for it: that it has
/// the keyboard or not, and where the mouse is with no button held.
pub fn nobody_typed(bytes: &[u8]) -> bool {
    // Shift, Alt and Ctrl may be held.
    let moved = |b: u32| b & !0b1_1100 == 35;
    let button = |r: &[u8]| std::str::from_utf8(r.split(|c| *c == b';').next()?).ok()?.parse().ok();
    // `hearth attach` may read several at once, and a key with them.
    let mut left = bytes;
    while !left.is_empty() {
        left = match left {
            [0x1b, b'[', b'I' | b'O', rest @ ..] => rest,
            [0x1b, b'[', b'<', rest @ ..] if button(rest).is_some_and(moved) => match rest.iter().position(|c| *c == b'M') {
                Some(end) => &rest[end + 1..],
                None => return false,
            },
            [0x1b, b'[', b'M', b, _, _, rest @ ..] if moved(u32::from(*b).wrapping_sub(32)) => rest,
            _ => return false,
        };
    }
    !bytes.is_empty()
}

#[cfg(test)]
mod tests {
    use super::{encode, nobody_typed, parse_sequence};

    #[test]
    fn chords() {
        let s = parse_sequence("ctrl+a shift+c").unwrap();
        assert!(s[0].ctrl && s[0].key == "a" && s[1].shift);
        assert!(parse_sequence("hyper+x").is_err());
        assert!(parse_sequence("ctrl+notakey").is_err());
    }
    #[test]
    fn chords_are_named_like_the_key_press() {
        let one = |s: &str| parse_sequence(s).unwrap().remove(0);
        assert_eq!((one("H").key.as_str(), one("H").shift, one("h").shift, one("Ctrl+C").shift), ("h", true, false, false));
        for (a, b) in [("ctrl+,", "ctrl+comma"), ("ctrl+.", "ctrl+period"), ("ctrl+-", "ctrl+minus"), ("ctrl+shift+plus", "ctrl+plus"), ("Enter", "return")] {
            assert_eq!(one(a), one(b));
        }
        assert!(parse_sequence("ctrl+shift+1").unwrap_err().contains("ctrl+!"));
        for key in ["comma", "period", "minus", ","] {
            assert!(parse_sequence(&format!("ctrl+shift+{key}")).is_err(), "{key}");
        }
    }
    #[test]
    fn reports_that_nobody_typed() {
        for b in [&b"\x1b[I"[..], b"\x1b[O", b"\x1b[<35;4;5M", b"\x1b[<63;140;5M", b"\x1b[MC%&", b"\x1b[I\x1b[<35;4;5M\x1b[<39;5;5M", b"\x1b[MC%&\x1b[MC&&"] {
            assert!(nobody_typed(b), "{}", b.escape_ascii());
        }
        // A key, a click, a drag, a wheel or a paste, also after a report.
        for b in [&b"a"[..], b"", b"\x1b", b"\x1b[A", b"\x1b[<0;4;5M", b"\x1b[<32;4;5M", b"\x1b[<64;4;5M", b"\x1b[M %&", b"\x1b[<35;4;5Ma", b"\x1b[<35;4;5M\x1b[<0;4;5M", b"\x1b[Ia", b"\x1b[MC%&\x1b[200~x"] {
            assert!(!nobody_typed(b), "{}", b.escape_ascii());
        }
    }
    #[test]
    fn keys() {
        assert_eq!(encode("C-c", false).unwrap(), b"\x03");
        assert_eq!(encode("Enter", false).unwrap(), b"\r");
        assert_eq!(encode("M-x", false).unwrap(), b"\x1bx");
        assert_eq!(encode("Up", true).unwrap(), b"\x1bOA");
        assert_eq!(encode("C-Left", false).unwrap(), b"\x1b[1;5D");
        for (key, want) in [
            ("S-Tab", "\x1b[Z"), ("S-Up", "\x1b[1;2A"), ("C-S-Left", "\x1b[1;6D"), ("C-Space", "\0"), ("C-Delete", "\x1b[3;5~"),
            ("F1", "\x1bOP"), ("F4", "\x1bOS"), ("F5", "\x1b[15~"), ("F6", "\x1b[17~"), ("F10", "\x1b[21~"), ("F11", "\x1b[23~"), ("F12", "\x1b[24~"),
            ("S-F3", "\x1b[1;2R"), ("PageUp", "\x1b[5~"), ("Home", "\x1b[H"), ("M-Enter", "\x1b\r"), ("S-a", "A"), ("M-S-Tab", "\x1b\x1b[Z"), ("C-BSpace", "\x08"),
        ] {
            assert_eq!(String::from_utf8(encode(key, false).unwrap()).unwrap(), want, "{key}");
        }
        assert_eq!(encode("Home", true).unwrap(), b"\x1bOH");
        assert!(encode("Nope", false).is_err() && encode("F13", false).is_err());
    }
}
