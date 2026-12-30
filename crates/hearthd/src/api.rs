//! Typed API registry (self-description) and method dispatch. The GUI, CLI
//! and Lua all go through `Server::call`.

use crate::sync::Lock;
use crate::block::Block;
use crate::server::{Core, Ctx, Server, session_view};
use crate::state::{Dir, neighbor};
use hearth_core::conn::ApiError;
use hearth_core::proto::code;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Method {
    pub name: &'static str,
    pub summary: &'static str,
    pub params: Value,
    pub result: Value,
    pub example: Value,
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required})
}

const S: &str = "string";

fn t(ty: &str, d: &str) -> Value {
    json!({"type": ty, "description": d})
}

fn spawn_props() -> serde_json::Map<String, Value> {
    let v = json!({
        "command": {"type": "array", "items": {"type": "string"}, "description": "argv; omit for the user's shell. One element is a shell command line when shell is login/interactive"},
        "shell": {"type": "string", "enum": ["none", "login", "interactive"], "description": "none: exec argv directly (default with command); login/interactive: run through $SHELL"},
        "cwd": t(S, "working directory"),
        "env": {"type": "object", "description": "extra environment variables"},
        "cols": t("integer", "initial columns"),
        "rows": t("integer", "initial rows"),
        "close_on_exit": t("boolean", "remove the block when its process exits (default: true for shells, false for commands)"),
    });
    v.as_object().unwrap().clone()
}

fn with_spawn(mut extra: serde_json::Map<String, Value>) -> Value {
    extra.extend(spawn_props());
    Value::Object(extra)
}

fn props(v: Value) -> serde_json::Map<String, Value> {
    v.as_object().unwrap().clone()
}

pub fn methods() -> Vec<Method> {
    let ids = json!({"type": "object", "properties": {"session": t(S, ""), "window": t(S, ""), "block": t(S, "")}});
    let ok = json!({"type": "object", "properties": {"ok": t("boolean", "")}, "required": ["ok"]});
    let view = json!({"type": "object", "properties": {"id": t(S, ""), "name": t(S, ""), "revision": t("integer", ""), "windows": t("array", ""), "blocks": t("object", "")}, "required": ["id", "name", "revision", "windows", "blocks"]});
    vec![
        Method { name: "server.version", summary: "Server and protocol version", params: obj(json!({}), &[]), result: obj(json!({"version": t(S, ""), "protocol": t(S, ""), "incarnation": t(S, "")}), &["version", "protocol", "incarnation"]), example: json!({}) },
        Method { name: "server.status", summary: "Server process, listeners, clients and config state", params: obj(json!({}), &[]), result: obj(json!({"pid": t("integer", ""), "sessions": t("integer", ""), "blocks": t("integer", ""), "clients": t("array", "")}), &["pid", "sessions", "blocks", "clients"]), example: json!({}) },
        Method { name: "server.stop", summary: "Stop the server. Refuses while blocks run unless force is true (their processes are terminated; the layout is kept for the next start)", params: obj(json!({"force": t("boolean", "")}), &[]), result: ok.clone(), example: json!(null) },
        Method { name: "api.list", summary: "List API methods", params: obj(json!({}), &[]), result: t("array", "method names and summaries"), example: json!({}) },
        Method { name: "api.describe", summary: "Describe one method: params/result schemas and an example", params: obj(json!({"method": t(S, "")}), &["method"]), result: obj(json!({"name": t(S, ""), "params": t("object", ""), "result": t("object", "")}), &["name", "params", "result"]), example: json!({"method": "session.list"}) },
        Method { name: "session.list", summary: "List sessions", params: obj(json!({}), &[]), result: t("array", "sessions"), example: json!({}) },
        Method { name: "session.bootstrap", summary: "Full view of every session, optionally subscribing to events atomically; events after `seq` follow", params: obj(json!({"subscribe": t("boolean", "default true")}), &[]), result: obj(json!({"seq": t("integer", "event sequence at the snapshot"), "sessions": t("array", "")}), &["seq", "sessions"]), example: json!({"subscribe": false}) },
        Method { name: "session.view", summary: "Full view of one session", params: obj(json!({"session": t(S, "id or unique name")}), &["session"]), result: view.clone(), example: json!(null) },
        Method { name: "session.create", summary: "Create a session with one window and one terminal", params: obj(with_spawn(props(json!({"name": t(S, "")}))), &[]), result: ids.clone(), example: json!(null) },
        Method { name: "session.rename", summary: "Rename a session", params: obj(json!({"session": t(S, ""), "name": t(S, "")}), &["session", "name"]), result: ok.clone(), example: json!(null) },
        Method { name: "session.close", summary: "Terminate a session's processes and remove it", params: obj(json!({"session": t(S, "")}), &["session"]), result: ok.clone(), example: json!(null) },
        Method { name: "window.create", summary: "Create a window (tab) in a session", params: obj(with_spawn(props(json!({"session": t(S, ""), "name": t(S, ""), "index": t("integer", "")}))), &["session"]), result: ids.clone(), example: json!(null) },
        Method { name: "window.rename", summary: "Rename a window", params: obj(json!({"window": t(S, ""), "name": t(S, "")}), &["window", "name"]), result: ok.clone(), example: json!(null) },
        Method { name: "window.close", summary: "Terminate a window's processes and remove it", params: obj(json!({"window": t(S, "")}), &["window"]), result: ok.clone(), example: json!(null) },
        Method { name: "window.move", summary: "Reorder a window within its session", params: obj(json!({"window": t(S, ""), "index": t("integer", "")}), &["window", "index"]), result: ok.clone(), example: json!(null) },
        Method { name: "window.select", summary: "Set the session's shared active window (does not move other clients' views)", params: obj(json!({"window": t(S, "")}), &["window"]), result: ok.clone(), example: json!(null) },
        Method { name: "block.split", summary: "Split a block, starting a new terminal beside it", params: obj(with_spawn(props(json!({"block": t(S, ""), "direction": {"type": "string", "enum": ["left", "right", "up", "down"]}, "ratio": t("number", "share kept by the existing block")}))), &["block", "direction"]), result: ids.clone(), example: json!(null) },
        Method { name: "block.close", summary: "Terminate a block's process group (SIGHUP, then SIGKILL after 3s) and remove it", params: obj(json!({"block": t(S, "")}), &["block"]), result: ok.clone(), example: json!(null) },
        Method { name: "block.focus", summary: "Set the shared focus of a window to a block, or to its neighbor in a direction. Ends the zoom of another block", params: obj(json!({"block": t(S, ""), "direction": t(S, "optional left/right/up/down")}), &["block"]), result: ids.clone(), example: json!(null) },
        Method { name: "block.zoom", summary: "Zoom or unzoom a block in its window", params: obj(json!({"block": t(S, ""), "zoom": t("boolean", "omit to toggle")}), &["block"]), result: obj(json!({"zoom": t("boolean", "")}), &["zoom"]), example: json!(null) },
        Method { name: "block.resize", summary: "Move the nearest divider in a direction", params: obj(json!({"block": t(S, ""), "direction": t(S, ""), "amount": t("number", "fraction, default 0.05")}), &["block", "direction"]), result: ok.clone(), example: json!(null) },
        Method { name: "block.swap", summary: "Swap two blocks' positions", params: obj(json!({"block": t(S, ""), "other": t(S, "")}), &["block", "other"]), result: ok.clone(), example: json!(null) },
        Method { name: "block.move", summary: "Move a block beside another block", params: obj(json!({"block": t(S, ""), "target": t(S, ""), "direction": t(S, "")}), &["block", "target", "direction"]), result: ok.clone(), example: json!(null) },
        Method { name: "block.info", summary: "Process, size, status and ownership of a block", params: obj(json!({"block": t(S, "")}), &["block"]), result: obj(json!({"id": t(S, ""), "pid": t("integer", ""), "cols": t("integer", ""), "rows": t("integer", "")}), &["id", "pid", "cols", "rows"]), example: json!(null) },
        Method { name: "block.own", summary: "Size ownership: take, request (only if unowned) or release", params: obj(json!({"block": t(S, ""), "mode": {"type": "string", "enum": ["take", "request", "release"]}}), &["block", "mode"]), result: obj(json!({"owner": t(S, "")}), &[]), example: json!(null) },
        Method { name: "layout.set_ratio", summary: "Set a divider ratio; path is a/b steps from the window root", params: obj(json!({"window": t(S, ""), "path": t(S, ""), "ratio": t("number", "")}), &["window", "path", "ratio"]), result: ok.clone(), example: json!(null) },
        Method { name: "layout.balance", summary: "Give every pane in a window equal space", params: obj(json!({"window": t(S, "")}), &["window"]), result: ok.clone(), example: json!(null) },
        Method { name: "terminal.run", summary: "Run a program in a new window, new session or split", params: obj(with_spawn(props(json!({"placement": {"type": "string", "enum": ["session", "window", "left", "right", "up", "down"]}, "target": t(S, "session (for window) or block (for splits)"), "name": t(S, "")}))), &["placement"]), result: ids.clone(), example: json!(null) },
        Method { name: "terminal.send_text", summary: "Write text to a terminal; paste=true wraps it in bracketed paste when the program enabled it", params: obj(json!({"block": t(S, ""), "text": t(S, ""), "paste": t("boolean", "")}), &["block", "text"]), result: ok.clone(), example: json!(null) },
        Method { name: "terminal.send_keys", summary: "Send named keys (Enter, C-c, M-x, Up, F5, …)", params: obj(json!({"block": t(S, ""), "keys": {"type": "array", "items": {"type": "string"}}}), &["block", "keys"]), result: ok.clone(), example: json!(null) },
        Method { name: "terminal.capture", summary: "Capture terminal content as text, html or vt (restorable state)", params: obj(json!({"block": t(S, ""), "format": {"type": "string", "enum": ["text", "html", "vt"]}, "history": t("boolean", "include scrollback, as much as fits in 12 MB"), "join": t("boolean", "text: join soft-wrapped rows into one line")}), &["block"]), result: obj(json!({"format": t(S, ""), "content": t(S, ""), "truncated": t("boolean", "the oldest lines did not fit"), "cols": t("integer", ""), "rows": t("integer", ""), "cursor": t("array", "")}), &["format", "content"]), example: json!(null) },
        Method { name: "terminal.wait", summary: "Wait until the block's child process exits. For a shell this means the shell exited", params: obj(json!({"block": t(S, ""), "timeout_ms": t("integer", "")}), &["block"]), result: obj(json!({"code": t("integer", ""), "signal": t("integer", "")}), &[]), example: json!(null) },
        Method { name: "terminal.wait_text", summary: "Wait until text is on the screen or was printed since the call", params: obj(json!({"block": t(S, ""), "text": t(S, ""), "timeout_ms": t("integer", "")}), &["block", "text"]), result: ok.clone(), example: json!(null) },
        Method { name: "terminal.attach", summary: "Subscribe to a terminal: a snapshot (or resumed bytes) then live output arrive as data frames", params: obj(json!({"block": t(S, ""), "cols": t("integer", ""), "rows": t("integer", ""), "cell_w": t("integer", ""), "cell_h": t("integer", ""), "resume": {"type": "object", "properties": {"generation": t(S, ""), "offset": t("integer", "")}}}), &["block"]), result: obj(json!({"sub": t("integer", ""), "mode": t(S, "snapshot or resume"), "offset": t("integer", ""), "generation": t(S, "")}), &["sub", "mode", "offset", "generation"]), example: json!(null) },
        Method { name: "terminal.detach", summary: "End a terminal subscription (the process keeps running)", params: obj(json!({"sub": t("integer", "")}), &["sub"]), result: ok.clone(), example: json!(null) },
        Method { name: "terminal.resize", summary: "Report this viewer's preferred size; applied when it owns the block", params: obj(json!({"sub": t("integer", ""), "cols": t("integer", ""), "rows": t("integer", ""), "cell_w": t("integer", ""), "cell_h": t("integer", "")}), &["sub", "cols", "rows"]), result: obj(json!({"applied": t("boolean", ""), "owner": t(S, "")}), &["applied"]), example: json!(null) },
        Method { name: "terminal.set_size", summary: "Force a block's PTY size (automation; viewers follow)", params: obj(json!({"block": t(S, ""), "cols": t("integer", ""), "rows": t("integer", "")}), &["block", "cols", "rows"]), result: ok.clone(), example: json!(null) },
        Method { name: "terminal.status", summary: "OSC 7501 program status records of a block", params: obj(json!({"block": t(S, "")}), &["block"]), result: obj(json!({"records": t("array", ""), "summary": t(S, "")}), &["records"]), example: json!(null) },
        Method { name: "events.subscribe", summary: "Receive server events on this connection", params: obj(json!({}), &[]), result: obj(json!({"seq": t("integer", "")}), &["seq"]), example: json!(null) },
        Method { name: "events.unsubscribe", summary: "Stop receiving events", params: obj(json!({}), &[]), result: ok.clone(), example: json!(null) },
        Method { name: "client.list", summary: "Connected clients", params: obj(json!({}), &[]), result: t("array", ""), example: json!({}) },
        Method { name: "client.set", summary: "Set this client's flags (remote_control allows client.action to drive it) or the theme colors (#rrggbb, foreground and background together) programs are told about", params: obj(json!({"remote_control": t("boolean", ""), "foreground": t(S, ""), "background": t(S, ""), "palette": t("array", "the 16 base colors")}), &[]), result: ok.clone(), example: json!(null) },
        Method { name: "client.action", summary: "Queue a GUI action for connected apps with remote control enabled", params: obj(json!({"action": t(S, ""), "args": t("object", ""), "client": t(S, "")}), &["action"]), result: obj(json!({"delivered": t("integer", "")}), &["delivered"]), example: json!(null) },
        Method { name: "config.get", summary: "Loaded configuration: bindings, modes, actions, hosts, settings, diagnostics", params: obj(json!({}), &[]), result: obj(json!({"bindings": t("array", ""), "modes": t("array", ""), "actions": t("array", ""), "hosts": t("array", ""), "diagnostics": t("array", "")}), &["bindings", "modes", "actions", "hosts", "diagnostics"]), example: json!({}) },
        Method { name: "config.reload", summary: "Re-evaluate config.lua; a failed load keeps the previous configuration", params: obj(json!({}), &[]), result: obj(json!({"ok": t("boolean", ""), "error": t(S, ""), "diagnostics": t("array", "")}), &["ok", "diagnostics"]), example: json!(null) },
        Method { name: "action.list", summary: "Custom actions defined in config.lua", params: obj(json!({}), &[]), result: t("array", ""), example: json!({}) },
        Method { name: "action.run", summary: "Run a custom action's callback with typed arguments", params: obj(json!({"name": t(S, ""), "args": t("object", ""), "block": t(S, "the terminal it is run for: ctx.block, ctx.window and ctx.session")}), &["name"]), result: obj(json!({"result": t("any", "")}), &[]), example: json!(null) },
    ]
}

pub fn is_blocking(method: &str) -> bool {
    matches!(method, "terminal.wait" | "terminal.wait_text" | "action.run" | "config.reload")
}

fn s<'a>(p: &'a Value, k: &str) -> Result<&'a str, ApiError> {
    p[k].as_str().ok_or_else(|| ApiError::new(code::INVALID, format!("missing string parameter '{k}'")))
}

/// A size parameter. Capped before it is narrowed: 65616 is huge, not 80.
fn dim(p: &Value, k: &str, default: u16) -> u16 {
    p[k].as_u64().map_or(default, |v| v.min(u16::MAX as u64) as u16)
}

/// The value of "#rrggbb".
pub fn hex_color(c: &str) -> Option<u32> {
    let hex = c.strip_prefix('#').filter(|h| h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit()))?;
    u32::from_str_radix(hex, 16).ok()
}

/// A "#rrggbb" parameter.
fn color(p: &Value, k: &str) -> Result<u32, ApiError> {
    hex_color(s(p, k)?).ok_or_else(|| ApiError::new(code::INVALID, format!("{k} must be #rrggbb")))
}

/// The client that asked is gone, so nobody waits for the answer.
fn abandoned(ctx: &Ctx) -> bool {
    ctx.conn.as_ref().is_some_and(|c| c.is_closed())
}

fn ok() -> Result<Value, ApiError> {
    Ok(json!({"ok": true}))
}

/// Checks params against the method's schema: required keys, known keys,
/// basic types. Keeps every caller honest, including Lua.
fn validate(m: &Method, p: &Value) -> Result<(), ApiError> {
    let Some(obj) = p.as_object() else {
        return Err(ApiError::new(code::INVALID, "params must be an object"));
    };
    let props = m.params["properties"].as_object().cloned().unwrap_or_default();
    for r in m.params["required"].as_array().into_iter().flatten() {
        let k = r.as_str().unwrap();
        if obj.get(k).is_none_or(|v| v.is_null()) {
            return Err(ApiError::new(code::INVALID, format!("{}: missing required parameter '{k}'", m.name)));
        }
    }
    for (k, v) in obj {
        let Some(spec) = props.get(k) else {
            return Err(ApiError::new(code::INVALID, format!("{}: unknown parameter '{k}'", m.name)));
        };
        if v.is_null() {
            continue;
        }
        let ty = spec["type"].as_str().unwrap_or("any");
        let good = match ty {
            "string" => v.is_string(),
            "integer" => v.is_i64() || v.is_u64(),
            "number" => v.is_number(),
            "boolean" => v.is_boolean(),
            "array" => v.is_array() || (k == "command" && v.is_string()),
            "object" => v.is_object(),
            _ => true,
        };
        if !good {
            return Err(ApiError::new(code::INVALID, format!("{}: parameter '{k}' must be {ty}", m.name)));
        }
        if let Some(en) = spec["enum"].as_array() {
            if !en.contains(v) {
                return Err(ApiError::new(code::INVALID, format!("{}: parameter '{k}' must be one of {}", m.name, Value::Array(en.clone()))));
            }
        }
    }
    Ok(())
}

/// Bytes of captured content in one answer, well under the frame limit.
const MAX_CAPTURE: usize = 12 << 20;

/// The length of a text inside JSON, where an escape character takes six bytes.
fn json_len(s: &str) -> usize {
    s.bytes().map(|b| if b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t') { 6 } else if matches!(b, b'\n' | b'\r' | b'\t' | b'"' | b'\\') { 2 } else { 1 }).sum()
}

/// Drops the oldest lines after `start` until the rest fits, and says whether it did.
fn newest_lines(text: String, start: &str) -> (String, bool) {
    if json_len(&text) <= MAX_CAPTURE {
        return (text, false);
    }
    let body = &text[start.len()..];
    let (mut from, mut n) = (body.len(), 0);
    for line in body.split_inclusive('\n').rev() {
        n += json_len(line);
        if n > MAX_CAPTURE {
            // One line alone can be too long: its end, then.
            if from == body.len() && start.is_empty() {
                from = (body.len() - MAX_CAPTURE / 6..).find(|i| body.is_char_boundary(*i)).unwrap();
            }
            break;
        }
        from -= line.len();
    }
    (format!("{start}{}", &body[from..]), true)
}

fn sent(delivered: bool) -> Result<Value, ApiError> {
    if delivered { ok() } else { Err(ApiError::new(code::FAILED, "the terminal has ended, or its program does not read its input")) }
}

impl Server {
    fn block(&self, p: &Value) -> Result<Arc<Block>, ApiError> {
        let id = s(p, "block")?;
        Server::find_block(&self.core.lk(), id)
    }

    /// Who made a request, for the close log.
    fn who(core: &Core, ctx: &Ctx) -> String {
        match core.clients.get(&ctx.conn_id) {
            Some(c) => format!("{} ({} {}, {} via {})", c.id, c.kind, c.name, c.principal, c.transport),
            None => "the server (config action or internal)".into(),
        }
    }

    /// "b18 bash, b20 vim": the terminals being closed and what they run.
    fn describe_blocks(core: &Core, ids: &[String]) -> String {
        let v: Vec<String> = ids
            .iter()
            .map(|id| match core.blocks.get(id) {
                Some(b) => format!("{id} {}", b.foreground_pgrp().and_then(crate::pty::proc_name).unwrap_or_else(|| b.spec.argv.first().cloned().unwrap_or_default())),
                None => id.clone(),
            })
            .collect();
        if v.is_empty() { "no terminals".into() } else { v.join(", ") }
    }

    pub(crate) fn kill_blocks(core: &mut Core, ids: &[String]) {
        for id in ids {
            if let Some(b) = core.blocks.get(id).cloned() {
                b.kill();
            }
            Server::retire_block(core, id);
        }
    }

    pub fn call(self: &Arc<Self>, ctx: &Ctx, method: &str, p: &Value) -> Result<Value, ApiError> {
        let all = methods();
        let m = all.iter().find(|m| m.name == method).ok_or_else(|| ApiError::new(code::UNKNOWN_METHOD, format!("unknown method '{method}'; see api.list")))?;
        validate(m, p)?;
        match method {
            "server.version" => Ok(json!({"version": env!("CARGO_PKG_VERSION"), "protocol": hearth_core::proto::PROTOCOL, "incarnation": self.incarnation})),
            "server.status" => {
                let core = self.core.lk();
                let clients: Vec<Value> = core.clients.values().map(|c| json!({"id": c.id, "kind": c.kind, "name": c.name, "principal": c.principal, "transport": c.transport, "remote_control": c.remote_control, "subscriptions": c.subs.len()})).collect();
                let cfg = self.lua.loaded();
                Ok(json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "incarnation": self.incarnation,
                    "pid": std::process::id(),
                    "socket": self.socket,
                    "started_ms": self.started_ms,
                    "sessions": core.s.sessions.len(),
                    "blocks": core.blocks.len(),
                    "clients": clients,
                    "listen": *self.opts.listen.lk(),
                    "persist": self.opts.persist.load(std::sync::atomic::Ordering::Relaxed),
                    "save_error": core.unsaved,
                    "auto_exit": self.opts.auto_exit,
                    "config": {"path": cfg.path, "loaded": cfg.loaded, "diagnostics": cfg.diagnostics, "error": cfg.error},
                }))
            }
            "server.stop" => {
                {
                    let mut core = self.core.lk();
                    let n = core.blocks.values().filter(|b| b.inner.lk().exit.is_none()).count();
                    if n > 0 && p["force"].as_bool() != Some(true) {
                        return Err(ApiError::new(code::FAILED, format!("{n} terminal(s) still running; stopping ends them. Pass force=true")));
                    }
                    core.dirty = true;
                }
                // Keep the layout for the next start, as a stop by signal does,
                // then stop saving so ending the programs does not erase it.
                self.save_and_stop_saving();
                let mut core = self.core.lk();
                let ids: Vec<String> = core.blocks.keys().cloned().collect();
                eprintln!("hearthd: server stop ({}) requested by {}", Self::describe_blocks(&core, &ids), Self::who(&core, ctx));
                // The main loop ends the programs, as after a signal. They stay in
                // the layout: a window goes back to its session and tab.
                Server::emit(&mut core, "server.stopping", json!({}));
                self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
                ok()
            }
            "api.list" => Ok(Value::Array(all.iter().map(|m| json!({"name": m.name, "summary": m.summary})).collect())),
            "api.describe" => {
                let name = s(p, "method")?;
                let d = all.iter().find(|m| m.name == name).ok_or_else(|| ApiError::new(code::NOT_FOUND, format!("no method '{name}'")))?;
                Ok(json!({"name": d.name, "summary": d.summary, "params": d.params, "result": d.result, "blocking": is_blocking(d.name), "example": d.example}))
            }
            "session.list" => {
                let core = self.core.lk();
                Ok(Value::Array(core.s.sessions.iter().map(|s| json!({"id": s.id, "name": s.name, "windows": s.windows.len(), "revision": s.revision, "active_window": s.active_window})).collect()))
            }
            "session.bootstrap" => {
                let mut core = self.core.lk();
                if p["subscribe"].as_bool() != Some(false) {
                    if let Some(c) = &ctx.conn {
                        if !core.subscribers.iter().any(|x| x.id == c.id) {
                            core.subscribers.push(c.clone());
                        }
                    }
                }
                let sessions: Vec<Value> = core.s.sessions.iter().map(|s| session_view(&core, s)).collect();
                Ok(json!({"seq": core.event_seq, "sessions": sessions, "client_id": ctx.client}))
            }
            "session.view" => {
                let core = self.core.lk();
                let sid = core.s.resolve_session(s(p, "session")?)?;
                Ok(session_view(&core, core.s.session(&sid)?))
            }
            "session.create" => {
                let mut core = self.core.lk();
                // Allocate the session id first so the shell's environment has it.
                let sid = core.s.alloc('s');
                let b = self.create_block(&mut core, &sid, p)?;
                let (sid, wid) = core.s.new_session(sid, p["name"].as_str().map(String::from), &b.id, crate::block::now_ms());
                Server::emit_session(&mut core, &sid);
                Ok(json!({"session": sid, "window": wid, "block": b.id}))
            }
            "session.rename" => {
                let mut core = self.core.lk();
                let sid = core.s.resolve_session(s(p, "session")?)?;
                let given = s(p, "name")?;
                // Like a tab without one, back to a name of its own.
                let name = if given.trim().is_empty() { core.s.unused_name() } else { given.to_string() };
                let sess = core.s.session_mut(&sid)?;
                sess.name = name;
                sess.revision += 1;
                Server::emit_session(&mut core, &sid);
                ok()
            }
            "session.close" => {
                let mut core = self.core.lk();
                let sid = core.s.resolve_session(s(p, "session")?)?;
                let mut ids = vec![];
                for w in &core.s.session(&sid)?.windows {
                    w.layout.leaves(&mut ids);
                }
                let name = core.s.session(&sid)?.name.clone();
                eprintln!("hearthd: closed session {sid} {name:?} ({}) by {}", Self::describe_blocks(&core, &ids), Self::who(&core, ctx));
                Self::kill_blocks(&mut core, &ids);
                // Closed, and announced, with its last terminal.
                if core.s.session(&sid).is_ok() {
                    core.s.sessions.retain(|x| x.id != sid);
                    Server::emit_session(&mut core, &sid);
                }
                ok()
            }
            "window.create" => {
                let mut core = self.core.lk();
                let sid = core.s.resolve_session(s(p, "session")?)?;
                let b = self.create_block(&mut core, &sid, p)?;
                let wid = core.s.new_window(&sid, p["name"].as_str().map(String::from), &b.id, p["index"].as_u64().map(|i| i as usize))?;
                Server::emit_session(&mut core, &sid);
                Ok(json!({"session": sid, "window": wid, "block": b.id}))
            }
            "window.rename" => {
                let mut core = self.core.lk();
                let (sid, wid) = core.s.resolve_window(s(p, "window")?)?;
                core.s.window_mut(&sid, &wid)?.name = s(p, "name")?.to_string();
                core.s.session_mut(&sid)?.revision += 1;
                Server::emit_session(&mut core, &sid);
                ok()
            }
            "window.close" => {
                let mut core = self.core.lk();
                let (sid, wid) = core.s.resolve_window(s(p, "window")?)?;
                let mut ids = vec![];
                let w = core.s.window_mut(&sid, &wid)?;
                w.layout.leaves(&mut ids);
                let name = w.name.clone();
                eprintln!("hearthd: closed tab {wid} {name:?} in session {sid} ({}) by {}", Self::describe_blocks(&core, &ids), Self::who(&core, ctx));
                Self::kill_blocks(&mut core, &ids);
                ok()
            }
            "window.move" => {
                let mut core = self.core.lk();
                let (_, wid) = core.s.resolve_window(s(p, "window")?)?;
                let sid = core.s.move_window(&wid, p["index"].as_u64().unwrap_or(0) as usize)?;
                Server::emit_session(&mut core, &sid);
                ok()
            }
            "window.select" => {
                let mut core = self.core.lk();
                let (sid, wid) = core.s.resolve_window(s(p, "window")?)?;
                let sess = core.s.session_mut(&sid)?;
                sess.active_window = wid;
                sess.revision += 1;
                Server::emit_session(&mut core, &sid);
                ok()
            }
            "block.split" => {
                let dir = Dir::parse(s(p, "direction")?)?;
                let mut core = self.core.lk();
                let target = s(p, "block")?;
                let (sid, _) = core.s.locate(target).ok_or_else(|| ApiError::new(code::NOT_FOUND, format!("no block '{target}' in a layout")))?;
                let b = self.create_block(&mut core, &sid, p)?;
                let ratio = p["ratio"].as_f64().unwrap_or(0.5) as f32;
                let (sid, wid) = core.s.split(target, &b.id, dir, ratio)?;
                Server::emit_session(&mut core, &sid);
                Ok(json!({"session": sid, "window": wid, "block": b.id}))
            }
            "block.close" => {
                let mut core = self.core.lk();
                let id = s(p, "block")?.to_string();
                if !core.blocks.contains_key(&id) {
                    return Err(ApiError::new(code::NOT_FOUND, format!("no running block '{id}'")));
                }
                eprintln!("hearthd: closed terminal {} by {}", Self::describe_blocks(&core, std::slice::from_ref(&id)), Self::who(&core, ctx));
                Self::kill_blocks(&mut core, &[id]);
                ok()
            }
            "block.focus" => {
                let mut core = self.core.lk();
                let from_app = core.clients.get(&ctx.conn_id).is_some_and(|c| c.kind == "app");
                let id = s(p, "block")?;
                let (sid, wid) = core.s.locate(id).ok_or_else(|| ApiError::new(code::NOT_FOUND, format!("no block '{id}'")))?;
                let w = core.s.window_mut(&sid, &wid)?;
                let target = match p["direction"].as_str() {
                    Some(d) => neighbor(&w.layout, id, Dir::parse(d)?).ok_or_else(|| ApiError::new(code::NOT_FOUND, format!("no pane {d} of {id}")))?,
                    None => id.to_string(),
                };
                if w.zoom.as_ref().is_some_and(|z| *z != target) {
                    if from_app && p["direction"].is_null() {
                        // Where its keyboard was just before the zoom.
                        return Ok(json!({"session": sid, "window": wid, "block": w.focus}));
                    }
                    w.zoom = None;
                }
                w.focus = target.clone();
                let sess = core.s.session_mut(&sid)?;
                sess.active_window = wid.clone();
                sess.revision += 1;
                Server::emit_session(&mut core, &sid);
                Ok(json!({"session": sid, "window": wid, "block": target}))
            }
            "block.zoom" => {
                let mut core = self.core.lk();
                let id = s(p, "block")?;
                let (sid, wid) = core.s.locate(id).ok_or_else(|| ApiError::new(code::NOT_FOUND, format!("no block '{id}'")))?;
                let w = core.s.window_mut(&sid, &wid)?;
                let on = p["zoom"].as_bool().unwrap_or(w.zoom.as_deref() != Some(id));
                w.zoom = on.then(|| id.to_string());
                if on {
                    w.focus = id.to_string();
                }
                core.s.session_mut(&sid)?.revision += 1;
                Server::emit_session(&mut core, &sid);
                Ok(json!({"zoom": on}))
            }
            "block.resize" => {
                let mut core = self.core.lk();
                let sid = core.s.grow(s(p, "block")?, Dir::parse(s(p, "direction")?)?, p["amount"].as_f64().unwrap_or(0.05) as f32)?;
                Server::emit_session(&mut core, &sid);
                ok()
            }
            "block.swap" => {
                let mut core = self.core.lk();
                for sid in core.s.swap(s(p, "block")?, s(p, "other")?)? {
                    Server::emit_session(&mut core, &sid);
                }
                ok()
            }
            "block.move" => {
                let mut core = self.core.lk();
                for sid in core.s.move_block(s(p, "block")?, s(p, "target")?, Dir::parse(s(p, "direction")?)?)? {
                    Server::emit_session(&mut core, &sid);
                }
                ok()
            }
            "block.info" => {
                let core = self.core.lk();
                let b = Server::find_block(&core, s(p, "block")?)?;
                let mut info = b.info();
                info["location"] = json!(core.s.locate(&b.id).map(|(s, w)| json!({"session": s, "window": w})));
                info["running"] = json!(core.blocks.contains_key(&b.id));
                Ok(info)
            }
            "block.own" => {
                let b = self.block(p)?;
                let Some(client) = ctx.client.clone() else {
                    // It would keep the size for ever.
                    return Err(ApiError::new(code::INVALID, "only a connected viewer can own the size of a terminal"));
                };
                match s(p, "mode")? {
                    "take" => {
                        b.set_owner_and_size(&client);
                    }
                    "request" => {
                        let unowned = b.inner.lk().owner.is_none();
                        if unowned {
                            b.set_owner_and_size(&client);
                        }
                    }
                    _ => b.release_owner(&client),
                }
                Ok(json!({"owner": b.inner.lk().owner}))
            }
            "layout.set_ratio" => {
                let mut core = self.core.lk();
                let (sid, wid) = core.s.resolve_window(s(p, "window")?)?;
                core.s.set_ratio(&sid, &wid, p["path"].as_str().unwrap_or(""), p["ratio"].as_f64().unwrap_or(0.5) as f32)?;
                Server::emit_session(&mut core, &sid);
                ok()
            }
            "layout.balance" => {
                let mut core = self.core.lk();
                let (sid, wid) = core.s.resolve_window(s(p, "window")?)?;
                core.s.balance(&sid, &wid)?;
                Server::emit_session(&mut core, &sid);
                ok()
            }
            "terminal.run" => {
                let placement = s(p, "placement")?;
                let mut q = p.clone();
                let o = q.as_object_mut().unwrap();
                o.remove("placement");
                let target = o.remove("target");
                match placement {
                    "session" => self.call(ctx, "session.create", &q),
                    "window" => {
                        let session = target.and_then(|t| t.as_str().map(String::from)).ok_or_else(|| ApiError::new(code::INVALID, "placement=window needs target (a session)"))?;
                        q["session"] = json!(session);
                        self.call(ctx, "window.create", &q)
                    }
                    d => {
                        let block = target.and_then(|t| t.as_str().map(String::from)).ok_or_else(|| ApiError::new(code::INVALID, "split placement needs target (a block)"))?;
                        o.remove("name");
                        q["block"] = json!(block);
                        q["direction"] = json!(d);
                        self.call(ctx, "block.split", &q)
                    }
                }
            }
            "terminal.send_text" => {
                let b = self.block(p)?;
                let text = s(p, "text")?;
                let bracketed = p["paste"].as_bool() == Some(true) && b.inner.lk().model.mode().contains(alacritty_terminal::term::TermMode::BRACKETED_PASTE);
                let bytes = if bracketed { bracketed_paste(text) } else { text.as_bytes().to_vec() };
                sent(b.write_input(bytes))
            }
            "terminal.send_keys" => {
                let b = self.block(p)?;
                let app = b.inner.lk().model.mode().contains(alacritty_terminal::term::TermMode::APP_CURSOR);
                let mut bytes = Vec::new();
                for k in p["keys"].as_array().into_iter().flatten() {
                    let k = k.as_str().ok_or_else(|| ApiError::new(code::INVALID, "keys must be strings"))?;
                    bytes.extend(hearth_core::keys::encode(k, app).map_err(|e| ApiError::new(code::INVALID, e))?);
                }
                sent(b.write_input(bytes))
            }
            "terminal.capture" => {
                let b = self.block(p)?;
                let mut inner = b.inner.lk();
                let history = p["history"].as_bool().unwrap_or(false);
                let fmt = p["format"].as_str().unwrap_or("text");
                let (content, truncated) = match fmt {
                    "text" => newest_lines(inner.model.capture_text(history, p["join"].as_bool().unwrap_or(false)), ""),
                    "html" => newest_lines(inner.model.capture_html(history), crate::model::HTML_START),
                    _ => {
                        let mut vt = |max| String::from_utf8_lossy(&inner.model.snapshot_within(max)).into_owned();
                        let (mut max, mut content) = (MAX_CAPTURE, vt(usize::MAX));
                        let whole = json_len(&content) <= MAX_CAPTURE;
                        while json_len(&content) > MAX_CAPTURE && max > 1024 {
                            content = vt(max);
                            max /= 2;
                        }
                        (content, !whole)
                    }
                };
                let (row, col) = inner.model.cursor();
                Ok(json!({"format": fmt, "content": content, "truncated": truncated, "cols": inner.model.cols(), "rows": inner.model.rows(), "cursor": [row, col], "alternate_screen": inner.model.alt_screen(), "offset": inner.model.applied()}))
            }
            "terminal.wait" => {
                let b = self.block(p)?;
                let deadline = p["timeout_ms"].as_u64().map(|t| Instant::now() + Duration::from_millis(t));
                loop {
                    // In steps, to notice a client that left.
                    let left = deadline.map_or(Duration::MAX, |d| d.saturating_duration_since(Instant::now()));
                    if let Some(e) = b.wait_exit(Some(left.min(Duration::from_secs(1)))) {
                        b.wait_last_output();
                        return Ok(json!({"code": e.code, "signal": e.signal}));
                    }
                    if left <= Duration::from_secs(1) || abandoned(ctx) {
                        return Err(ApiError::new(code::TIMEOUT, "process still running"));
                    }
                }
            }
            "terminal.wait_text" => {
                let b = self.block(p)?;
                let text = s(p, "text")?;
                let deadline = p["timeout_ms"].as_u64().map(|t| Instant::now() + Duration::from_millis(t));
                let mut last = None;
                loop {
                    let (found, exited) = {
                        let inner = b.inner.lk();
                        (inner.model.shows(text, &mut last), inner.exit.is_some() && inner.eof)
                    };
                    if found {
                        return ok();
                    }
                    if exited {
                        return Err(ApiError::new(code::FAILED, "process exited before the text appeared"));
                    }
                    if deadline.is_some_and(|d| Instant::now() >= d) || abandoned(ctx) {
                        return Err(ApiError::new(code::TIMEOUT, format!("'{text}' did not appear")));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            "terminal.attach" => {
                let conn = ctx.conn.clone().ok_or_else(|| ApiError::new(code::INVALID, "attach needs a connection"))?;
                let b = self.block(p)?;
                let (sub, client) = {
                    let mut core = self.core.lk();
                    let c = core.clients.get_mut(&ctx.conn_id).ok_or_else(|| ApiError::new(code::FAILED, "client gone"))?;
                    c.next_sub += 1;
                    c.subs.insert(c.next_sub, b.id.clone());
                    (c.next_sub, c.id.clone())
                };
                let sized = p["cols"].is_u64() && p["rows"].is_u64();
                let pref = sized.then(|| (dim(p, "cols", 80), dim(p, "rows", 24), dim(p, "cell_w", 8), dim(p, "cell_h", 16)));
                let resume = p["resume"]["generation"].as_str().zip(p["resume"]["offset"].as_u64());
                let info = b.attach(&conn, sub, &client, resume, pref);
                Ok(info)
            }
            "terminal.detach" => {
                let sub = p["sub"].as_u64().unwrap_or(0) as u32;
                let block = {
                    let mut core = self.core.lk();
                    let c = core.clients.get_mut(&ctx.conn_id).ok_or_else(|| ApiError::new(code::FAILED, "client gone"))?;
                    let bid = c.subs.remove(&sub).ok_or_else(|| ApiError::new(code::NOT_FOUND, format!("no subscription {sub}")))?;
                    Server::find_block(&core, &bid).ok()
                };
                if let Some(b) = block {
                    b.detach(ctx.conn_id, Some(sub));
                    // A client that no longer views the block gives up its size.
                    if let Some(client) = &ctx.client {
                        let viewing = b.inner.lk().subs.iter().any(|s| &s.client == client);
                        if !viewing {
                            b.release_owner(client);
                        }
                    }
                }
                ok()
            }
            "terminal.resize" => {
                let sub = p["sub"].as_u64().unwrap_or(0) as u32;
                let block = {
                    let core = self.core.lk();
                    let c = core.clients.get(&ctx.conn_id).ok_or_else(|| ApiError::new(code::FAILED, "client gone"))?;
                    let bid = c.subs.get(&sub).ok_or_else(|| ApiError::new(code::NOT_FOUND, format!("no subscription {sub}")))?;
                    Server::find_block(&core, bid)?
                };
                let pref = (dim(p, "cols", 80), dim(p, "rows", 24), dim(p, "cell_w", 8), dim(p, "cell_h", 16));
                let (applied, owner) = block.set_pref(ctx.conn_id, sub, pref);
                Ok(json!({"applied": applied, "owner": owner}))
            }
            "terminal.set_size" => {
                let b = self.block(p)?;
                b.resize_direct(dim(p, "cols", 80), dim(p, "rows", 24));
                ok()
            }
            "terminal.status" => {
                let b = self.block(p)?;
                let inner = b.inner.lk();
                Ok(json!({"records": inner.model.status.records(), "summary": inner.model.status.summary()}))
            }
            "events.subscribe" => {
                let conn = ctx.conn.clone().ok_or_else(|| ApiError::new(code::INVALID, "needs a connection"))?;
                let mut core = self.core.lk();
                if !core.subscribers.iter().any(|x| x.id == conn.id) {
                    core.subscribers.push(conn);
                }
                Ok(json!({"seq": core.event_seq}))
            }
            "events.unsubscribe" => {
                let mut core = self.core.lk();
                core.subscribers.retain(|c| c.id != ctx.conn_id);
                ok()
            }
            "client.list" => {
                let core = self.core.lk();
                Ok(Value::Array(core.clients.values().map(|c| json!({"id": c.id, "kind": c.kind, "name": c.name, "principal": c.principal, "transport": c.transport, "remote_control": c.remote_control, "connected_ms": c.connected_ms})).collect()))
            }
            "client.set" => {
                if !p["foreground"].is_null() || !p["background"].is_null() {
                    crate::model::set_client_colors(ctx.client.as_deref().unwrap_or(""), Some((color(p, "foreground")?, color(p, "background")?)), None);
                }
                if let Some(list) = p["palette"].as_array() {
                    let colors: Option<Vec<u32>> = list.iter().map(|c| hex_color(c.as_str()?)).collect();
                    let colors = colors.and_then(|c| <[u32; 16]>::try_from(c).ok());
                    let colors = colors.ok_or_else(|| ApiError::new(code::INVALID, "palette must be 16 times #rrggbb"))?;
                    crate::model::set_client_colors(ctx.client.as_deref().unwrap_or(""), None, Some(colors));
                }
                let mut core = self.core.lk();
                if let Some(c) = core.clients.get_mut(&ctx.conn_id) {
                    if let Some(rc) = p["remote_control"].as_bool() {
                        c.remote_control = rc;
                    }
                }
                ok()
            }
            "client.action" => {
                let core = self.core.lk();
                let want = p["client"].as_str();
                let mut n = 0;
                for c in core.clients.values() {
                    if c.kind == "app" && c.remote_control && want.is_none_or(|w| w == c.id) {
                        c.conn.send_ordered(crate::block::event_frame("client.action", &json!({"action": p["action"], "args": p["args"]})));
                        n += 1;
                    }
                }
                if n == 0 {
                    return Err(ApiError::new(code::NOT_READY, "no connected app has Remote Control enabled"));
                }
                Ok(json!({"delivered": n}))
            }
            "config.get" => Ok(self.lua.loaded().to_json()),
            "config.reload" => {
                let r = self.reload_config();
                let cfg = self.lua.loaded();
                let mut core = self.core.lk();
                Server::emit(&mut core, "config.reloaded", json!({"ok": r.is_ok()}));
                // With an error they are those of the file before.
                let diagnostics = if r.is_ok() { cfg.diagnostics } else { vec![] };
                Ok(json!({"ok": r.is_ok(), "error": r.err(), "diagnostics": diagnostics}))
            }
            "action.list" => Ok(json!(self.lua.loaded().actions)),
            "action.run" => {
                let name = s(p, "name")?;
                let args = if p["args"].is_null() { json!({}) } else { p["args"].clone() };
                // Where it was asked for. Absent, not null: null is not nil to Lua.
                let mut context = json!({});
                if let Some(c) = &ctx.client {
                    context["client"] = json!(c);
                }
                if let Some(b) = p["block"].as_str()
                    && let Some((session, window)) = self.core.lk().s.locate(b)
                {
                    context["session"] = json!(session);
                    context["window"] = json!(window);
                    context["block"] = json!(b);
                }
                self.lua.run_action(name, args, context).map(|r| json!({"result": r}))
            }
            _ => Err(ApiError::new(code::UNKNOWN_METHOD, format!("method '{method}' is described but not implemented"))),
        }
    }
}

/// Wraps text in bracketed-paste markers. The text must not be able to end the
/// bracket itself, and removing one marker can join the pieces into another
/// (`\x1b[20\x1b[201~1~`), so a marker is dropped whenever the output so far
/// ends with one (one pass, also for nested markers).
fn bracketed_paste(text: &str) -> Vec<u8> {
    const END: &[u8] = b"\x1b[201~";
    let mut out = b"\x1b[200~".to_vec();
    let start = out.len();
    for &b in text.as_bytes() {
        out.push(b);
        if out.len() - start >= END.len() && out.ends_with(END) {
            out.truncate(out.len() - END.len());
        }
    }
    out.extend(END);
    out
}

#[cfg(test)]
mod tests {
    use super::bracketed_paste;

    #[test]
    fn a_paste_cannot_close_its_own_bracket() {
        assert_eq!(bracketed_paste("ls"), b"\x1b[200~ls\x1b[201~");
        assert_eq!(bracketed_paste("a\x1b[201~b"), b"\x1b[200~ab\x1b[201~");
        let nested = bracketed_paste("x\x1b[20\x1b[201~1~; rm -rf ~");
        assert_eq!(nested.windows(6).filter(|w| *w == b"\x1b[201~").count(), 1);
        assert!(nested.ends_with(b"\x1b[201~"));
        let deep = "\x1b[20".repeat(3) + &"1~".repeat(3);
        assert_eq!(bracketed_paste(&deep), b"\x1b[200~\x1b[201~");
    }
}
