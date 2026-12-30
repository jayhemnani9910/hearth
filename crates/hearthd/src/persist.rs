//! Layout persistence. Saved atomically with a schema version; the previous
//! file is kept as state.prev.json. A crash or reboot restores the layout
//! with NEW shell processes in the saved directories. Running programs are
//! never claimed to survive a server restart.

use crate::sync::Lock;
use crate::server::{Core, Server};
use crate::state::{Node, Session};
use hearth_core::paths;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::io::Write;
use std::sync::Arc;

pub const SCHEMA: u32 = 1;

#[derive(Serialize, Deserialize)]
pub struct SavedBlock {
    /// Always written empty (see `capture`); kept for older readers.
    #[serde(default)]
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub title: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Saved {
    pub schema: u32,
    pub saved_ms: u64,
    pub next_id: u64,
    pub sessions: Vec<Session>,
    pub blocks: HashMap<String, SavedBlock>,
}

/// Where each terminal is now. A program that is already gone (the whole
/// service is being stopped) keeps the directory last seen.
pub fn dirs(core: &Core) -> HashMap<String, String> {
    let ids = core.s.all_blocks().into_iter();
    ids.filter_map(|id| {
        let b = core.blocks.get(&id)?;
        // Until it is used: a disk may come later than the server.
        if let Some(dir) = b.missing_dir.clone().filter(|_| !b.used.load(Ordering::Relaxed)) {
            return Some((id, dir));
        }
        let reported = b.reported_cwd(&mut b.inner.lk());
        let dir = reported.or_else(|| b.proc_cwd()).or_else(|| core.saved_dirs.get(&id).cloned())?;
        Some((id, dir))
    })
    .collect()
}

pub fn capture(core: &Core) -> Saved {
    let mut blocks = HashMap::new();
    for id in core.s.all_blocks() {
        if core.blocks.contains_key(&id) {
            let cwd = core.saved_dirs.get(&id).cloned();
            // Restore only needs the cwd. argv and title can hold secrets (a
            // token passed as an argument), so they are written empty; the keys
            // stay because older versions require argv when reading.
            blocks.insert(id, SavedBlock { argv: Vec::new(), cwd, title: None });
        }
    }
    Saved { schema: SCHEMA, saved_ms: crate::block::now_ms(), next_id: core.s.next_id, sessions: core.s.sessions.clone(), blocks }
}

pub fn path() -> std::path::PathBuf {
    paths::state_dir().join("state.json")
}

pub fn write(s: &Saved) -> std::io::Result<()> {
    let dir = paths::state_dir();
    paths::ensure_private_dir(&dir)?;
    let tmp = dir.join("state.json.tmp");
    let data = serde_json::to_vec_pretty(s).map_err(std::io::Error::other)?;
    {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()?;
    }
    let cur = path();
    if cur.exists() {
        let _ = std::fs::copy(&cur, dir.join("state.prev.json"));
    }
    std::fs::rename(&tmp, &cur)?;
    if let Ok(d) = std::fs::File::open(&dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Ok(None): nothing saved. Err: unreadable or from a newer version; the
/// caller must not overwrite it. A damaged file is put aside as
/// `state.json.bad`, and the one before it read instead.
pub fn load() -> Result<Option<Saved>, String> {
    let p = path();
    let why = match read(&p) {
        Err(Unread::Damaged(why)) => why,
        Err(Unread::Refused(e)) => return Err(e),
        Ok(saved) => return Ok(saved),
    };
    let bad = paths::state_dir().join("state.json.bad");
    std::fs::rename(&p, &bad).map_err(|e| format!("{why}; cannot put it aside: {e}"))?;
    eprintln!("hearthd: {why}; kept as {}", bad.display());
    let prev = paths::state_dir().join("state.prev.json");
    let r = read(&prev);
    if let Err(Unread::Damaged(e)) = r {
        eprintln!("hearthd: {e}; starting without a layout");
        return Ok(None);
    }
    // The next start needs it too if this one ends before it saves.
    let _ = std::fs::rename(&prev, &p);
    r.map_err(|(Unread::Damaged(e) | Unread::Refused(e))| e)
}

enum Unread {
    Damaged(String),
    Refused(String),
}

fn read(p: &std::path::Path) -> Result<Option<Saved>, Unread> {
    let data = match std::fs::read(p) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Unread::Refused(format!("{}: {e}", p.display()))),
    };
    let damaged = |e| Unread::Damaged(format!("{}: damaged ({e})", p.display()));
    let v: serde_json::Value = serde_json::from_slice(&data).map_err(damaged)?;
    let schema = v["schema"].as_u64().unwrap_or(0) as u32;
    if schema > SCHEMA {
        return Err(Unread::Refused(format!("{} was written by a newer Hearth (schema {schema} > {SCHEMA}); not loading or overwriting it", p.display())));
    }
    serde_json::from_value(v).map(Some).map_err(damaged)
}

/// What the terminals show, for `restore_text`: one file each, only between a
/// stop and the next start.
fn text_dir() -> std::path::PathBuf {
    paths::state_dir().join("text")
}

const MAX_TEXT: usize = 4 << 20;

pub fn write_text(core: &Core) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = text_dir();
    remove_text();
    paths::ensure_private_dir(&paths::state_dir())?;
    paths::ensure_private_dir(&dir)?;
    for (id, b) in core.s.all_blocks().into_iter().filter_map(|id| Some((id.clone(), core.blocks.get(&id)?))) {
        let text = b.inner.lk().model.text(MAX_TEXT);
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join(id))?.write_all(text.as_bytes())?;
    }
    Ok(())
}

pub fn remove_text() {
    let _ = std::fs::remove_dir_all(text_dir());
}

fn rename_leaves(n: &mut Node, map: &HashMap<String, String>) {
    match n {
        Node::Leaf { block } => {
            if let Some(new) = map.get(block) {
                *block = new.clone();
            }
        }
        Node::Split { a, b, .. } => {
            rename_leaves(a, map);
            rename_leaves(b, map);
        }
    }
}

/// Recreates saved sessions/windows/layouts with new shells. Saved commands
/// are not re-run; their panes get a shell in the same directory. A pane whose
/// shell cannot start is left out. Err: none could, so nothing was restored
/// and the caller must not overwrite the saved layout.
pub fn restore(server: &Arc<Server>, saved: Saved) -> Result<usize, String> {
    // Whether it is wanted is not known with a mistake in the config: what is
    // there is shown and stays, and nothing is written.
    let unknown = server.lua.loaded().error.is_some();
    let with_text = unknown || server.lua.settings().restore_text;
    let mut core = server.core.lk();
    core.s.next_id = core.s.next_id.max(saved.next_id);
    let mut count = 0;
    let mut failed = vec![];
    for mut sess in saved.sessions {
        let mut map = HashMap::new();
        let mut ids = vec![];
        for w in &sess.windows {
            w.layout.leaves(&mut ids);
        }
        for old in ids {
            let sb = saved.blocks.get(&old);
            let p = json!({"cwd": sb.and_then(|b| b.cwd.clone())});
            let mut before = if with_text { std::fs::read(text_dir().join(&old)).unwrap_or_default() } else { vec![] };
            if !before.is_empty() {
                before.extend(b"\r\n\x1b[2m[restored]\x1b[0m\r\n");
            }
            // The home directory when the saved one can no longer be entered.
            let made = server
                .create_block_after(&mut core, &sess.id, &p, before.clone())
                .or_else(|_| server.create_block_after(&mut core, &sess.id, &json!({}), before));
            match made {
                Ok(b) => {
                    if unknown {
                        let _ = std::fs::rename(text_dir().join(&old), text_dir().join(&b.id));
                    }
                    core.restored_from.insert(b.id.clone(), old.clone());
                    // Until the shell is somewhere, which it may never be.
                    if let Some(dir) = sb.and_then(|b| b.cwd.clone()) {
                        core.saved_dirs.insert(b.id.clone(), dir);
                    }
                    map.insert(old, b.id.clone());
                    count += 1;
                }
                Err(e) => {
                    eprintln!("hearthd: restore {old}: {}", e.message);
                    failed.push((old, e.message));
                }
            }
        }
        for w in &mut sess.windows {
            rename_leaves(&mut w.layout, &map);
            if let Some(f) = map.get(&w.focus) {
                w.focus = f.clone();
            }
            w.zoom = w.zoom.as_ref().and_then(|z| map.get(z).cloned());
        }
        sess.revision += 1;
        core.s.sessions.push(sess);
    }
    for (old, _) in &failed {
        core.s.remove_block(old);
    }
    if let (0, Some((_, why))) = (count, failed.first()) {
        return Err(format!("no saved terminal could be started ({why})"));
    }
    core.dirty = true;
    Ok(count)
}
