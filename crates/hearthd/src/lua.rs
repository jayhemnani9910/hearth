//! Lua configuration and custom actions.
//!
//! config.lua runs on a dedicated thread. Loading only *declares* things
//! (bindings, modes, actions, hosts, settings); live API calls are refused
//! during load and allowed inside action callbacks. A load that fails keeps
//! the previous configuration. Invalid individual declarations are skipped
//! and reported as diagnostics.

use crate::sync::Lock;
use crate::server::{Ctx, Server};
use hearth_core::conn::ApiError;
use hearth_core::proto::code;
use mlua::{Function, HookTriggers, Lua, LuaSerdeExt, Table, Value as LV, VmState};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

static SERVER: OnceLock<Weak<Server>> = OnceLock::new();

pub fn bind_server(s: &Arc<Server>) {
    let _ = SERVER.set(Arc::downgrade(s));
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub history: usize,
    pub default_cwd: Option<String>,
    pub listen: Vec<String>,
    pub allow: Vec<String>,
    pub whois: String,
    pub restore: bool,
    pub restore_text: bool,
    pub action_timeout_ms: u64,
    /// `font`, `foreground`, `background` and `palette`, for the app.
    pub look: serde_json::Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            history: crate::model::DEFAULT_HISTORY,
            default_cwd: None,
            listen: vec![],
            allow: vec![],
            whois: "tailscale".into(),
            restore: true,
            restore_text: false,
            action_timeout_ms: 10_000,
            look: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Loaded {
    pub path: Option<PathBuf>,
    pub loaded: bool,
    pub error: Option<String>,
    pub diagnostics: Vec<String>,
    pub bindings: Vec<Value>,
    pub modes: Vec<Value>,
    pub actions: Vec<Value>,
    pub hosts: Vec<Value>,
    pub settings: Settings,
}

impl Loaded {
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "loaded": self.loaded,
            "error": self.error,
            "diagnostics": self.diagnostics,
            "bindings": self.bindings,
            "modes": self.modes,
            "actions": self.actions,
            "hosts": self.hosts,
            "settings": {
                "history": self.settings.history,
                "default_cwd": self.settings.default_cwd,
                "listen": self.settings.listen,
                "allow": self.settings.allow,
                "restore": self.settings.restore,
                "restore_text": self.settings.restore_text,
                "action_timeout_ms": self.settings.action_timeout_ms,
                "whois": self.settings.whois,
                "look": self.settings.look,
            },
        })
    }
}

enum Req {
    Load(PathBuf, Sender<Result<(), String>>),
    Run(String, Value, Value, Sender<Result<Value, ApiError>>),
}

/// A request, and where to say that its turn has come. Nobody there any more:
/// it is not done.
type Turn = (std::sync::mpsc::SyncSender<()>, Req);

pub struct Engine {
    tx: Mutex<Sender<Turn>>,
    loaded: Arc<Mutex<Loaded>>,
    cancel: Arc<AtomicBool>,
}

pub fn config_path() -> PathBuf {
    hearth_core::paths::config_dir().join("config.lua")
}

impl Engine {
    pub fn start() -> Engine {
        let (tx, rx) = mpsc::channel::<Turn>();
        let loaded = Arc::new(Mutex::new(Loaded::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let l2 = loaded.clone();
        let c2 = cancel.clone();
        std::thread::Builder::new()
            .name("lua".into())
            .spawn(move || {
                let mut current: Option<Lua> = None;
                for (turn, req) in rx {
                    if turn.send(()).is_err() {
                        continue;
                    }
                    match req {
                        Req::Load(path, reply) => {
                            let r = load(&path);
                            let res = match r {
                                Ok((lua, decl)) => {
                                    current = Some(lua);
                                    *l2.lk() = decl;
                                    Ok(())
                                }
                                Err(e) => {
                                    let mut l = l2.lk();
                                    l.error = Some(e.clone());
                                    l.path = Some(path);
                                    Err(e)
                                }
                            };
                            let _ = reply.send(res);
                        }
                        Req::Run(name, args, context, reply) => {
                            let timeout = l2.lk().settings.action_timeout_ms;
                            c2.store(false, Ordering::Relaxed);
                            let r = match &current {
                                Some(lua) => run(lua, &name, args, context, Duration::from_millis(timeout), &c2),
                                None => Err(ApiError::new(code::NOT_FOUND, "no configuration loaded")),
                            };
                            let _ = reply.send(r);
                        }
                    }
                }
            })
            .expect("lua thread");
        Engine { tx: Mutex::new(tx), loaded, cancel }
    }

    pub fn loaded(&self) -> Loaded {
        self.loaded.lk().clone()
    }

    pub fn settings(&self) -> Settings {
        self.loaded.lk().settings.clone()
    }

    /// Whether its turn came in time. An action that waits for a `hearth action
    /// run` or `hearth config reload` of its own would never end otherwise.
    fn queue(&self, req: Req, limit: Duration) -> bool {
        let (tx, turn) = mpsc::sync_channel(0);
        let _ = self.tx.lk().send((tx, req));
        turn.recv_timeout(limit).is_ok()
    }

    /// As long as the action before it may take.
    fn patience(&self) -> Duration {
        Duration::from_millis(self.settings().action_timeout_ms)
    }

    pub fn load_file(&self, path: PathBuf) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        if !self.queue(Req::Load(path, tx), self.patience()) {
            return Err("an action is still running".into());
        }
        rx.recv().unwrap_or(Err("lua thread gone".into()))
    }

    pub fn reload(&self) -> Result<(), String> {
        let path = self.loaded.lk().path.clone().unwrap_or_else(config_path);
        self.load_file(path)
    }

    /// For the end of the server, which an action can ask for, and which does
    /// not wait for one that runs.
    pub fn reload_at_once(&self) -> Result<(), String> {
        if std::thread::current().name() == Some("lua") {
            return Err("an action runs".into());
        }
        let path = self.loaded.lk().path.clone().unwrap_or_else(config_path);
        let (tx, rx) = mpsc::channel();
        let limit = Duration::from_secs(3);
        if !self.queue(Req::Load(path, tx), limit) {
            return Err("lua is busy".into());
        }
        rx.recv_timeout(limit).unwrap_or(Err("lua is busy".into()))
    }

    pub fn run_action(&self, name: &str, args: Value, context: Value) -> Result<Value, ApiError> {
        let (tx, rx) = mpsc::channel();
        if !self.queue(Req::Run(name.into(), args, context, tx), self.patience()) {
            return Err(ApiError::new(code::TIMEOUT, "another action is still running"));
        }
        rx.recv().unwrap_or(Err(ApiError::new(code::FAILED, "lua thread gone")))
    }

    #[allow(dead_code)]
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// When the running action must end; blocking `hearth.call`s are capped to it.
struct ActionDeadline(Instant);

/// JSON null is nil: the null value of mlua would count as true.
fn to_lua(lua: &Lua, v: &Value) -> mlua::Result<LV> {
    lua.to_value_with(v, mlua::serde::SerializeOptions::new().serialize_none_to_null(false).serialize_unit_to_null(false))
}

fn lerr(e: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(e.to_string())
}

struct Decl {
    bindings: Vec<Value>,
    modes: Vec<Value>,
    actions: Vec<Value>,
    hosts: Vec<Value>,
    settings: Settings,
    diagnostics: Vec<String>,
}

fn check_bind(keys: &str, action: &str) -> Result<(), String> {
    hearth_core::keys::parse_sequence(keys)?;
    if action.is_empty() {
        return Err(format!("binding '{keys}' has no action"));
    }
    Ok(())
}

fn install_api(lua: &Lua, decl: Arc<Mutex<Decl>>, in_config: Arc<AtomicBool>) -> mlua::Result<()> {
    let hearth = lua.create_table()?;
    let d = decl.clone();
    hearth.set(
        "bind",
        lua.create_function(move |lua, (keys, action, opts): (String, String, Option<Table>)| {
            let (mut mode, mut args) = (None, json!({}));
            let mut d = d.lk();
            for pair in opts.iter().flat_map(|o| o.pairs::<LV, LV>()) {
                match pair? {
                    (LV::String(k), LV::String(m)) if k == "mode" => mode = Some(m.to_str()?.to_string()),
                    (LV::String(k), v @ LV::Table(_)) if k == "args" => args = lua.from_value(v)?,
                    (k, _) => d.diagnostics.push(format!("bind: '{keys}': unknown option or bad value for '{}' (known: mode = \"name\", args = {{ ... }})", k.to_string()?)),
                }
            }
            match check_bind(&keys, &action) {
                Ok(()) => d.bindings.push(json!({"keys": keys, "action": action, "args": args, "mode": mode})),
                Err(e) => d.diagnostics.push(format!("bind: {e}")),
            }
            Ok(())
        })?,
    )?;
    let d = decl.clone();
    hearth.set(
        "mode",
        lua.create_function(move |_, t: Table| {
            let name: Option<String> = t.get("name")?;
            let mut d = d.lk();
            let Some(name) = name else {
                d.diagnostics.push("mode: missing name".into());
                return Ok(());
            };
            let exclusive: bool = t.get::<Option<bool>>("exclusive")?.unwrap_or(false);
            let mut binds = vec![];
            if let Some(b) = t.get::<Option<Table>>("bindings")? {
                for pair in b.pairs::<String, String>() {
                    let (k, a) = pair?;
                    match check_bind(&k, &a) {
                        Ok(()) => binds.push(json!({"keys": k, "action": a})),
                        Err(e) => d.diagnostics.push(format!("mode {name}: {e}")),
                    }
                }
            }
            d.modes.push(json!({"name": name, "exclusive": exclusive, "bindings": binds}));
            Ok(())
        })?,
    )?;
    let d = decl.clone();
    hearth.set(
        "action",
        lua.create_function(move |lua, t: Table| {
            let name: Option<String> = t.get("name")?;
            let run: Option<Function> = t.get("run")?;
            let mut dd = d.lk();
            let (Some(name), Some(run)) = (name, run) else {
                dd.diagnostics.push("action: needs name and run=function".into());
                return Ok(());
            };
            if dd.actions.iter().any(|a| a["name"] == name) {
                dd.diagnostics.push(format!("action {name}: defined twice; keeping the first"));
                return Ok(());
            }
            if hearth_core::actions::BUILTIN.iter().any(|(b, _)| *b == name) {
                dd.diagnostics.push(format!("action {name}: the app has one of that name and runs its own"));
            }
            let mut args = vec![];
            if let Some(a) = t.get::<Option<Table>>("args")? {
                for spec in a.sequence_values::<Table>() {
                    let spec = spec?;
                    let an: Option<String> = spec.get("name")?;
                    let ty: String = spec.get::<Option<String>>("type")?.unwrap_or("string".into());
                    let req: bool = spec.get::<Option<bool>>("required")?.unwrap_or(false);
                    match an {
                        Some(an) if matches!(ty.as_str(), "string" | "number" | "integer" | "boolean") => {
                            args.push(json!({"name": an, "type": ty, "required": req}))
                        }
                        _ => {
                            dd.diagnostics.push(format!("action {name}: argument needs a name and type string/number/integer/boolean"));
                            return Ok(());
                        }
                    }
                }
            }
            let title: String = t.get::<Option<String>>("title")?.unwrap_or_else(|| name.clone());
            let registry: Table = lua.named_registry_value("hearth_actions")?;
            registry.set(name.as_str(), run)?;
            dd.actions.push(json!({"name": name, "title": title, "args": args}));
            Ok(())
        })?,
    )?;
    let d = decl.clone();
    hearth.set(
        "host",
        lua.create_function(move |_, t: Table| {
            let name: Option<String> = t.get("name")?;
            let address: Option<String> = t.get("address")?;
            let mut d = d.lk();
            match (name, address) {
                (Some(n), Some(a)) => match hearth_core::conn::Target::parse(&a) {
                    Ok(_) => d.hosts.push(json!({"name": n, "address": a})),
                    Err(e) => d.diagnostics.push(format!("host {n}: {e}")),
                },
                _ => d.diagnostics.push("host: needs name and address".into()),
            }
            Ok(())
        })?,
    )?;
    let d = decl.clone();
    hearth.set(
        "set",
        lua.create_function(move |_, t: Table| {
            let mut d = d.lk();
            for pair in t.pairs::<String, LV>() {
                let (k, mut v) = pair?;
                // 1e5 is a float to Lua.
                if let LV::Number(n) = v && n.fract() == 0.0 && n.abs() < 1e15 {
                    v = LV::Integer(n as i64);
                }
                let s = &mut d.settings;
                let res: Result<(), String> = match (k.as_str(), &v) {
                    ("history", LV::Integer(n)) if *n >= 0 && *n <= 1_000_000 => {
                        s.history = *n as usize;
                        Ok(())
                    }
                    ("default_cwd", LV::String(x)) => {
                        let x = x.to_str().map_err(lerr)?.to_string();
                        let dir = crate::pty::expand_home(&x);
                        // One that is missing now may be there later (a drive).
                        s.default_cwd = dir.is_absolute().then(|| dir.to_string_lossy().into_owned());
                        if dir.is_absolute() && crate::pty::reachable_dir(&dir) {
                            Ok(())
                        } else {
                            Err(format!("set: default_cwd: '{x}' is not a directory (give a full path, or one from ~/); new terminals start in your home"))
                        }
                    }
                    ("restore", LV::Boolean(b)) => {
                        s.restore = *b;
                        Ok(())
                    }
                    ("restore_text", LV::Boolean(b)) => {
                        s.restore_text = *b;
                        Ok(())
                    }
                    ("whois", LV::String(x)) => {
                        s.whois = x.to_str().map_err(lerr)?.to_string();
                        Ok(())
                    }
                    ("action_timeout_ms", LV::Integer(n)) if *n > 0 => {
                        s.action_timeout_ms = *n as u64;
                        Ok(())
                    }
                    ("font", LV::String(x)) => {
                        s.look.insert(k.clone(), json!(x.to_str().map_err(lerr)?.to_string()));
                        Ok(())
                    }
                    ("foreground" | "background", LV::String(x)) => match crate::api::hex_color(&x.to_str().map_err(lerr)?) {
                        Some(_) => {
                            s.look.insert(k.clone(), json!(x.to_str().map_err(lerr)?.to_string()));
                            Ok(())
                        }
                        None => Err(format!("set: {k} must be \"#rrggbb\"")),
                    },
                    ("palette", LV::Table(tt)) => {
                        let list: Vec<String> = tt.sequence_values::<String>().collect::<Result<_, _>>()?;
                        if list.len() == 16 && list.iter().all(|c| crate::api::hex_color(c).is_some()) {
                            s.look.insert(k.clone(), json!(list));
                            Ok(())
                        } else {
                            Err("set: palette must be 16 colors like \"#rrggbb\"".into())
                        }
                    }
                    ("listen" | "allow", LV::Table(tt)) => {
                        let mut list = vec![];
                        for x in tt.sequence_values::<String>() {
                            list.push(x?);
                        }
                        if k == "listen" {
                            let port = |a: &str| {
                                let a = a.strip_prefix("tcp:").unwrap_or(a);
                                let named = a.rsplit_once(':').is_some_and(|(h, p)| !h.is_empty() && (!h.contains(':') || h.parse::<std::net::Ipv6Addr>().is_ok()) && p.parse::<u16>().is_ok());
                                named || a.parse::<std::net::SocketAddr>().is_ok()
                            };
                            let bad = list.iter().find(|a| !port(a)).cloned();
                            s.listen = list;
                            bad.map_or(Ok(()), |a| Err(format!("set: listen: '{a}' is not an address with a port, as in \"tcp:100.64.0.1:7701\" or \"tcp:[fd7a::1]:7701\"")))
                        } else {
                            s.allow = list;
                            Ok(())
                        }
                    }
                    _ => Err(format!("set: unknown setting or bad value for '{k}'")),
                };
                if let Err(e) = res {
                    d.diagnostics.push(e);
                }
            }
            Ok(())
        })?,
    )?;
    let ic = in_config.clone();
    hearth.set(
        "call",
        lua.create_function(move |lua, (method, params): (String, Option<LV>)| {
            if ic.load(Ordering::Relaxed) {
                return Err(lerr("hearth.call is not available while config.lua loads; call it inside an action's run function"));
            }
            if method == "action.run" || method == "config.reload" {
                return Err(lerr(format!("{method} cannot be called from Lua")));
            }
            let mut params: Value = match params {
                Some(v) if !v.is_nil() => lua.from_value(v)?,
                _ => json!({}),
            };
            // The action's timeout only fires between Lua instructions, so a
            // blocking method must not wait past it.
            let deadline = lua.app_data_ref::<ActionDeadline>().map(|d| d.0);
            let mut capped = false;
            if let (Some(d), true) = (deadline, crate::api::is_blocking(&method)) {
                let left = d.saturating_duration_since(Instant::now()).as_millis().max(1) as u64;
                // A timeout_ms of the wrong type is left for the API to refuse.
                let asked = match &params["timeout_ms"] {
                    Value::Null => Some(u64::MAX),
                    v => v.as_u64(),
                };
                if let (Some(asked), true) = (asked, params.is_object()) {
                    capped = left < asked;
                    params["timeout_ms"] = json!(asked.min(left));
                }
            }
            let server = SERVER.get().and_then(|w| w.upgrade()).ok_or_else(|| lerr("server gone"))?;
            match server.call(&Ctx::internal(), &method, &params) {
                Ok(v) => to_lua(lua, &v),
                Err(e) if capped && e.code == code::TIMEOUT => Err(lerr("action timed out")),
                Err(e) => Err(lerr(format!("{}: {}", e.code, e.message))),
            }
        })?,
    )?;
    let ic = in_config.clone();
    hearth.set(
        "client_action",
        lua.create_function(move |lua, (action, args): (String, Option<LV>)| {
            if ic.load(Ordering::Relaxed) {
                return Err(lerr("client_action is only available inside action callbacks"));
            }
            let args: Value = match args {
                Some(v) if !v.is_nil() => lua.from_value(v)?,
                _ => json!({}),
            };
            let server = SERVER.get().and_then(|w| w.upgrade()).ok_or_else(|| lerr("server gone"))?;
            match server.call(&Ctx::internal(), "client.action", &json!({"action": action, "args": args})) {
                Ok(v) => to_lua(lua, &v),
                Err(e) => Err(lerr(format!("{}: {}", e.code, e.message))),
            }
        })?,
    )?;
    hearth.set(
        "log",
        lua.create_function(|_, msg: String| {
            eprintln!("hearthd[lua]: {msg}");
            Ok(())
        })?,
    )?;
    // hearth.api.session_create{...} == hearth.call("session.create", {...})
    let api = lua.create_table()?;
    let call: Function = hearth.get("call")?;
    for m in crate::api::methods() {
        let name = m.name.to_string();
        let c = call.clone();
        api.set(m.name.replace('.', "_"), lua.create_function(move |_, params: Option<LV>| c.call::<LV>((name.clone(), params)))?)?;
    }
    hearth.set("api", api)?;
    lua.globals().set("hearth", hearth)?;
    // Lua's own would end the server, and every terminal with it.
    let exit = lua.create_function(|_, _: mlua::MultiValue| Err::<(), _>(lerr("os.exit would end the server and all terminals; use return")))?;
    lua.globals().get::<Table>("os")?.set("exit", exit)?;
    lua.set_named_registry_value("hearth_actions", lua.create_table()?)?;
    Ok(())
}

fn load(path: &PathBuf) -> Result<(Lua, Loaded), String> {
    let lua = Lua::new();
    let decl = Arc::new(Mutex::new(Decl {
        bindings: vec![],
        modes: vec![],
        actions: vec![],
        hosts: vec![],
        settings: Settings::default(),
        diagnostics: vec![],
    }));
    let in_config = Arc::new(AtomicBool::new(true));
    install_api(&lua, decl.clone(), in_config.clone()).map_err(|e| e.to_string())?;
    let src = match std::fs::read_to_string(path) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if let Some(src) = &src {
        // Bound the load too, so a loop in config.lua cannot hang the server.
        let deadline = Instant::now() + Duration::from_secs(5);
        lua.set_global_hook(HookTriggers::new().every_nth_instruction(10_000), move |lua, _| {
            if Instant::now() > deadline {
                return end_script(lua, "config.lua took longer than 5s to load");
            }
            Ok(VmState::Continue)
        })
        .map_err(|e| e.to_string())?;
        lua.load(src.as_str()).set_name(format!("@{}", path.display())).exec().map_err(|e| e.to_string())?;
        lua.remove_global_hook();
    }
    in_config.store(false, Ordering::Relaxed);
    // What they are told from now on would be read by nobody.
    let too_late = || -> mlua::Result<()> {
        let hearth: Table = lua.globals().get("hearth")?;
        for name in ["bind", "mode", "action", "host", "set"] {
            hearth.set(name, lua.create_function(move |_, _: mlua::MultiValue| Err::<(), _>(lerr(format!("hearth.{name} only works while config.lua loads, not inside an action"))))?)?;
        }
        Ok(())
    };
    too_late().map_err(|e| e.to_string())?;
    let mut d = decl.lk();
    let clashes = clashes(&d.bindings);
    d.diagnostics.extend(clashes);
    Ok((
        lua,
        Loaded {
            path: Some(path.clone()),
            loaded: src.is_some(),
            error: None,
            diagnostics: d.diagnostics.clone(),
            bindings: d.bindings.clone(),
            modes: d.modes.clone(),
            actions: d.actions.clone(),
            hosts: d.hosts.clone(),
            settings: d.settings.clone(),
        },
    ))
}

/// Bindings of which one is the start of another: only one of them can work.
fn clashes(bindings: &[Value]) -> Vec<String> {
    let seq = |b: &Value| hearth_core::keys::parse_sequence(b["keys"].as_str().unwrap_or("")).unwrap_or_default();
    let all: Vec<_> = bindings.iter().map(|b| (b, seq(b))).collect();
    let mut out = vec![];
    for (a, first) in &all {
        for (b, _) in all.iter().filter(|(b, s)| s.len() > first.len() && s.starts_with(first) && b["mode"] == a["mode"]) {
            out.push(format!("bind: '{}' and '{}' cannot both work; the later one does", a["keys"].as_str().unwrap_or(""), b["keys"].as_str().unwrap_or("")));
        }
    }
    out
}

fn check_args(spec: &Value, args: &Value) -> Result<(), ApiError> {
    let obj = args.as_object().ok_or_else(|| ApiError::new(code::INVALID, "args must be an object"))?;
    let specs = spec["args"].as_array().cloned().unwrap_or_default();
    for s in &specs {
        let name = s["name"].as_str().unwrap_or("");
        match obj.get(name) {
            None | Some(Value::Null) if s["required"] == true => {
                return Err(ApiError::new(code::INVALID, format!("missing required argument '{name}'")));
            }
            None | Some(Value::Null) => {}
            Some(v) => {
                let good = match s["type"].as_str().unwrap_or("string") {
                    "string" => v.is_string(),
                    "number" => v.is_number(),
                    "integer" => v.is_i64() || v.is_u64(),
                    "boolean" => v.is_boolean(),
                    _ => false,
                };
                if !good {
                    return Err(ApiError::new(code::INVALID, format!("argument '{name}' must be {}", s["type"].as_str().unwrap_or("string"))));
                }
            }
        }
    }
    for k in obj.keys() {
        if !specs.iter().any(|s| s["name"] == k.as_str()) {
            return Err(ApiError::new(code::INVALID, format!("unknown argument '{k}'")));
        }
    }
    Ok(())
}

/// Ends the running script, also when it catches errors: each instruction from
/// here on fails, so those after a `pcall` do too. The hooks are global ones:
/// others do not count in a coroutine.
fn end_script(lua: &Lua, why: &'static str) -> mlua::Result<VmState> {
    lua.set_global_hook(HookTriggers::new().every_nth_instruction(1), move |_, _| Err(lerr(why)))?;
    Err(lerr(why))
}

fn run(lua: &Lua, name: &str, args: Value, context: Value, timeout: Duration, cancel: &Arc<AtomicBool>) -> Result<Value, ApiError> {
    let spec = {
        let server = SERVER.get().and_then(|w| w.upgrade());
        let actions = server.map(|s| s.lua.loaded().actions).unwrap_or_default();
        actions.into_iter().find(|a| a["name"] == name)
    }
    .ok_or_else(|| ApiError::new(code::NOT_FOUND, format!("no action '{name}'")))?;
    check_args(&spec, &args)?;
    let registry: Table = lua.named_registry_value("hearth_actions").map_err(|e| ApiError::new(code::FAILED, e.to_string()))?;
    let f: Function = registry.get(name).map_err(|e| ApiError::new(code::FAILED, e.to_string()))?;
    let deadline = Instant::now() + timeout;
    let c = cancel.clone();
    let _ = lua.set_global_hook(HookTriggers::new().every_nth_instruction(1_000), move |lua, _| {
        if c.load(Ordering::Relaxed) {
            return end_script(lua, "action cancelled");
        }
        if Instant::now() > deadline {
            return end_script(lua, "action timed out");
        }
        Ok(VmState::Continue)
    });
    let largs = to_lua(lua, &args).map_err(|e| ApiError::new(code::FAILED, e.to_string()))?;
    let ctx = to_lua(lua, &context).map_err(|e| ApiError::new(code::FAILED, e.to_string()))?;
    lua.set_app_data(ActionDeadline(deadline));
    let r = f.call::<LV>((largs, ctx));
    lua.remove_global_hook();
    lua.remove_app_data::<ActionDeadline>();
    match r {
        Ok(v) => lua.from_value::<Value>(v).map_err(|e| ApiError::new(code::FAILED, e.to_string())),
        Err(e) => {
            let msg = e.to_string();
            let c = if msg.contains("timed out") { code::TIMEOUT } else { code::FAILED };
            Err(ApiError::new(c, format!("action '{name}' failed: {msg}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = include_str!("../../../docs/CONFIG.md");

    #[test]
    fn the_examples_in_the_config_reference_load() {
        let file = std::env::temp_dir().join(format!("hearth-doc-{}.lua", std::process::id()));
        let blocks: Vec<&str> = DOC.split("```lua\n").skip(1).map(|b| b.split("```").next().unwrap()).collect();
        assert!(blocks.len() >= 5);
        std::fs::write(&file, blocks.concat()).unwrap();
        let r = load(&file);
        let _ = std::fs::remove_file(&file);
        let l = r.map(|(_, l)| l).unwrap();
        assert!(l.diagnostics.is_empty(), "{:?}", l.diagnostics);
        assert_eq!((l.actions.len(), l.hosts.len(), l.modes.len()), (2, 1, 1));
    }

    #[test]
    fn bindings_and_actions_that_cannot_work_are_told() {
        let file = std::env::temp_dir().join(format!("hearth-clash-{}.lua", std::process::id()));
        let src = r#"
            hearth.bind("ctrl+a", "zoom") hearth.bind("ctrl+a c", "new-tab") hearth.bind("ctrl+b c", "new-tab")
            hearth.bind("ctrl+shift+1", "zoom")
            hearth.action{ name = "find", run = function() end }
        "#;
        std::fs::write(&file, src).unwrap();
        let r = load(&file);
        let _ = std::fs::remove_file(&file);
        let d = r.map(|(_, l)| l.diagnostics).unwrap();
        assert_eq!(d.len(), 3, "{d:?}");
        for (d, part) in d.iter().zip(["ctrl+shift+1", "action find", "'ctrl+a' and 'ctrl+a c'"]) {
            assert!(d.contains(part), "{d}");
        }
    }

    #[test]
    fn every_setting_is_in_the_config_reference() {
        // The names in the match of `hearth.set`.
        let code = include_str!("lua.rs").split("let res: Result<(), String> = match").nth(1).unwrap().split("_ => Err(").next().unwrap();
        let arms = code.lines().map(str::trim).filter(|l| l.starts_with("(\"")).map(|l| l.split(", LV::").next().unwrap());
        let names: Vec<&str> = arms.flat_map(|a| a.split('"').skip(1).step_by(2)).collect();
        assert!(names.len() >= 11, "{names:?}");
        for n in names {
            assert!(DOC.lines().any(|l| l.starts_with('|') && l.split('|').nth(1).unwrap().contains(&format!("`{n}`"))), "{n} is not in docs/CONFIG.md");
        }
    }
}
