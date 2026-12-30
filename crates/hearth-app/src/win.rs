//! One app window: a connection to one host, showing one session.
//!
//! Widgets live outside the `RefCell`; state lives inside. GTK signal
//! handlers go through `Win::with`, which defers to an idle callback when the
//! state is already borrowed (signals fired by our own widget updates).

use crate::keymap::{Keymap, Outcome};
use crate::palette;
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use hearth_core::conn::{ApiError, Client, ConnectError, Incoming, Target};
use hearth_core::keys::Chord;
use hearth_core::scan::QueryFilter;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};
use vte::prelude::*;

type Callback = Box<dyn FnOnce(&Rc<Win>, &mut State, Result<Value, ApiError>)>;
type Connected = Result<(Client, Receiver<Incoming>), ConnectError>;

/// Bytes fed to terminals per tick before yielding to the UI.
const FEED_BUDGET: usize = 4 << 20;
/// Output of one pane waiting to be drawn before the current screen is asked
/// for instead.
const MAX_BEHIND: usize = 8 << 20;
/// The wait after a failure to connect; it doubles up to 10 s.
const FIRST_RETRY: Duration = Duration::from_millis(500);

pub struct Ui {
    pub window: adw::ApplicationWindow,
    pub tab_view: adw::TabView,
    pub tab_bar: adw::TabBar,
    pub banner: adw::Banner,
    pub toasts: adw::ToastOverlay,
    pub title: adw::WindowTitle,
    pub stack: gtk::Stack,
    /// Shown instead of the tabs when the session is closed.
    empty: adw::StatusPage,
    pub session_button: gtk::MenuButton,
    main_menu: gtk::MenuButton,
    session_name: gtk::Label,
    search: gtk::SearchBar,
    search_entry: gtk::SearchEntry,
    pub session_list: gtk::ListBox,
}

thread_local! {
    /// Open windows. Owns each one until its window closes, and lets
    /// notifications and wake-ups find it by id.
    static WINDOWS: RefCell<Vec<(u32, Rc<Win>)>> = const { RefCell::new(Vec::new()) };
}

/// Target of the `app.focus-block` action: "<window id>/<block>/<host>".
pub fn focus_from_notification(target: &str) {
    let mut parts = target.splitn(3, '/');
    let (Some(id), Some(block), host) = (parts.next(), parts.next(), parts.next().unwrap_or("local").to_string()) else { return };
    let win = WINDOWS.with(|ws| {
        let ws = ws.borrow();
        let mut on_host = ws.iter().filter(|(_, w)| w.st.try_borrow().is_ok_and(|s| s.host == host));
        // That window was closed or shows another host: another one will do.
        on_host.clone().find(|(i, _)| i.to_string() == id).or_else(|| on_host.next()).map(|(_, w)| w.clone())
    });
    if let Some(w) = win {
        w.ui.window.present();
        let (block, host) = (block.to_string(), host.clone());
        w.with(move |w, s| match s.session_of_block(&block) {
            // It shows another host by now, where the same id is something else.
            _ if s.host != host => w.toast(s, &format!("That was a terminal on {host}")),
            Some(sid) if s.session.as_ref() != Some(&sid) => {
                let n = w.await_pane();
                w.pane_ready(s, n, Some(block));
                w.switch_session(s, sid);
            }
            _ => w.go(s, &block),
        });
    }
}

/// The keyboard is on its way to a pane that only the server can name yet: a
/// new one, or a neighbor. What is typed until then is meant for that one.
struct Awaited {
    n: u64,
    /// Once the server has answered.
    pane: Option<String>,
}

enum Late {
    Typed(Vec<u8>),
    Action(String, Value),
    /// One of the tab view's own keys.
    Tab(Chord),
}

/// Ctrl+Tab, Ctrl+Shift+Tab and Alt+1 to Alt+0, see `set_shortcuts`.
fn is_tab_key(c: &Chord) -> bool {
    !c.sup && (c.key == "tab" && c.ctrl && !c.alt || c.alt && !c.ctrl && !c.shift && matches!(c.key.as_bytes(), [b'0'..=b'9']))
}

/// Actions that work on the pane or tab with the keyboard, and open nothing
/// that takes the keyboard itself.
fn follows_keyboard(action: &str) -> bool {
    ["split-", "focus-", "grow-"].iter().any(|p| action.starts_with(p))
        || ["new-tab", "new-session", "next-tab", "prev-tab", "close-pane", "zoom", "balance", "take-size", "paste", "send-text", "send-keys"].contains(&action)
}

pub struct Win {
    pub ui: Ui,
    /// The pane that has the keyboard, or gets it back from the find bar, a
    /// menu or a dialog. What is typed goes there. Only `go` and `keep` change
    /// it, and only `give` moves the keyboard to it.
    here: RefCell<Option<String>>,
    awaited: RefCell<Option<Awaited>>,
    awaits: Cell<u64>,
    /// Typed and pressed while a pane is `awaited`, in order.
    late: RefCell<std::collections::VecDeque<Late>>,
    /// A key press is being handled.
    in_key: Cell<bool>,
    /// Pressed while a dialog opens, see `hold_key`.
    held: RefCell<Vec<gdk::Event>>,
    id: u32,
    /// Keystrokes in arrival order, sent by `flush_input`.
    outbox: RefCell<std::collections::VecDeque<(String, Vec<u8>)>>,
    st: RefCell<State>,
    /// Set while we change tabs ourselves, so tab signals are not echoed.
    syncing: Cell<bool>,
    /// Timers owned by the window, removed when it closes.
    timers: RefCell<Vec<glib::SourceId>>,
    /// A wake-up is already queued on the main loop.
    wake_queued: std::sync::Arc<std::sync::atomic::AtomicBool>,
    size_check_queued: Cell<bool>,
}

enum Conn {
    Up(Rc<Client>, Receiver<Incoming>),
    /// Since when, and the outcome.
    Connecting(Instant, Receiver<Connected>),
    /// `next`: when to try again; none waits to be asked.
    Down { next: Option<Instant> },
    Closed,
}

struct Pane {
    root: gtk::Box,
    term: vte::Terminal,
    title: gtk::Label,
    status: gtk::Label,
    note: gtk::Label,
    sub: Option<u32>,
    /// The subscription before this one, while a new attach is not answered
    /// yet. The server still takes input on it.
    old_sub: Option<u32>,
    attaching: bool,
    /// Attach once the widget has its real size.
    want_attach: bool,
    /// Snapshots and data bytes fed to VTE (shown by the test probe).
    fed: (u64, u64),
    held: Held,
    filter: QueryFilter,
    generation: String,
    offset: u64,
    pty: (u64, u64),
    owner: Option<String>,
    info: Value,
    exited: Option<String>,
    input_unsure: bool,
    resize_timer: Option<glib::SourceId>,
    /// Grid size last reported to the server.
    sent_size: (i64, i64),
    /// Another viewer had the size: old rows can be in other places than on the
    /// server. Put right with a fresh screen (`stale`) when the user types here
    /// or takes the size, not before: that ends scrolling back and selecting.
    astray: bool,
    stale: bool,
    /// The width has changed since the rows were last known to be the server's.
    /// See `check_rows`.
    rewrapped: bool,
    /// No sooner than this is the server asked about it again.
    ask_after: Option<Instant>,
    /// The fewest rows it had since. VTE drops rows then, and the server has
    /// to drop the same ones.
    least: i64,
}

impl Pane {
    fn at_pty_size(&self) -> bool {
        (self.term.column_count() as u64, self.term.row_count() as u64) == self.pty
    }

    fn sized_elsewhere(&self, me: &str) -> bool {
        self.owner.as_deref().is_some_and(|o| o != me) && !self.at_pty_size()
    }

    /// The user types here or asks for the size.
    fn takes_size(&mut self, me: &str) {
        self.stale |= self.astray || self.sized_elsewhere(me);
    }

    /// The row of the screen the cursor is in. VTE counts rows from the oldest
    /// one it ever had, and does not tell where its screen begins: the text from
    /// there is the text in sight. More than one row if that repeats itself.
    fn cursor_rows(&self) -> Vec<i64> {
        let (at, rows) = (self.term.cursor_position().1, self.term.row_count());
        let text = |from: i64, to: i64| self.term.text_range_format(vte::Format::Text, from, 0, to, 0).0.unwrap_or_default();
        let seen = self.term.text_format(vte::Format::Text).unwrap_or_default();
        (0..rows).filter(|r| seen.starts_with(text(at - r, at - r + 1).as_str()) && text(at - r, at - r + rows) == seen).collect()
    }
}

/// The program that closing a terminal would end: anything but a shell waiting
/// at its prompt.
fn running(info: &Value) -> Option<String> {
    let at_prompt = info["process"]["foreground_pgrp"] == info["pid"] && info["argv"].as_array().is_none_or(|a| a.is_empty());
    if info["exit"].is_object() || at_prompt {
        return None;
    }
    Some(info["process"]["name"].as_str().unwrap_or("A program").to_string())
}

/// GTK panics on text with a zero byte, which ends the process and so every
/// window. A name, a status message or copied text can have one.
fn drop_zero_bytes(v: &mut Value) {
    match v {
        Value::String(s) if s.contains('\0') => s.retain(|c| c != '\0'),
        Value::Array(a) => a.iter_mut().for_each(drop_zero_bytes),
        Value::Object(o) => o.values_mut().for_each(drop_zero_bytes),
        _ => {}
    }
}

/// How far the tab bar is scrolled, when its tabs do not fit.
fn tab_scroll(w: &gtk::Widget) -> Option<gtk::Adjustment> {
    let own = w.dynamic_cast_ref::<gtk::Scrollable>().and_then(|s| s.hadjustment());
    own.filter(|a| a.upper() > a.page_size()).or_else(|| {
        let mut children = std::iter::successors(w.first_child(), |c| c.next_sibling());
        children.find_map(|c| tab_scroll(&c))
    })
}

/// The size a server reports, no larger than a server of ours makes it: VTE
/// sets aside memory for every cell.
fn grid_size(v: &Value) -> (u64, u64) {
    (v["cols"].as_u64().unwrap_or(0).min(1000), v["rows"].as_u64().unwrap_or(0).min(500))
}

struct Divider {
    paned: gtk::Paned,
    path: String,
    ratio: Rc<Cell<f64>>,
    /// Being dragged, and the server not told yet.
    moving: Rc<Cell<bool>>,
}

struct Page {
    page: adw::TabPage,
    holder: gtk::Box,
    key: String,
    dividers: Vec<Divider>,
}

pub struct State {
    host: String,
    conn: Conn,
    reason: String,
    client_id: String,
    incarnation: String,
    session: Option<String>,
    want_session: Option<String>,
    new_session: bool,
    first_show: bool,
    sessions: BTreeMap<String, Value>,
    seq: u64,
    /// Events that came before the answer to `session.bootstrap`.
    early_events: Option<Vec<Value>>,
    config: Value,
    /// Host bookmarks from this computer's own server. A remote server's list
    /// is never offered: an address can name a local command (`cmd:`).
    hosts: Vec<(String, String)>,
    /// This computer's config: keys, hosts, font and colors come from it, also
    /// in a window on another host.
    local: Value,
    pub keymap: Keymap,
    panes: HashMap<String, Pane>,
    subs: HashMap<u32, String>,
    orphans: HashMap<u32, Vec<Incoming>>,
    /// The newest subscription answered. They count up, so what comes for an
    /// older one nobody shows is not early but late.
    last_sub: u32,
    /// How long to wait after the next failure to connect.
    retry: Duration,
    pages: HashMap<String, Page>,
    /// Numbered in the order they were sent.
    pending: Vec<(u64, Receiver<Result<Value, ApiError>>, Callback)>,
    sent: u64,
    input_seq: u64,
    unacked: BTreeMap<u64, String>,
    remote_control: bool,
    /// Someone stopped the server: it is not started again without being asked.
    stopped: bool,
    /// When the last connection was made.
    up_since: Instant,
    font_scale: f64,
    log: Vec<String>,
    /// The last toast, and when.
    toasted: Option<(String, Instant)>,
    /// Asks whether a program that is not in view may copy.
    copy_toast: Option<adw::Toast>,
    created_first: bool,
    /// The pane the server last took as the one worked in here.
    told: Option<String>,
    /// Test probe: the last nonce asked for.
    probe_nonce: Value,
}

pub struct Options {
    pub host: String,
    pub session: Option<String>,
    pub remote_control: bool,
    /// Start a new session once connected, instead of showing an existing one.
    pub new_session: bool,
    /// This computer's config, when known (a new window opened from another).
    pub config: Value,
}

fn probe_path() -> Option<String> {
    std::env::var("HEARTH_APP_PROBE").ok().filter(|s| !s.is_empty())
}

/// What the app knows of one server, for the notifications on the desktop. All
/// windows share it: each event is looked at once, by the window that gets it
/// first.
#[derive(Default)]
struct Desk {
    incarnation: String,
    /// The newest event looked at, and the newest message of a program. A
    /// window that has just connected knows all states, but no messages.
    seq: u64,
    said: u64,
    /// Its states were there before the app was.
    old: bool,
    /// The reports of each terminal that are not news any more.
    told: HashMap<String, Vec<Value>>,
    /// Notifications sent (shown by the test probe).
    sent: u64,
    /// On the desktop: the report, or null for a message, and the text.
    shown: BTreeMap<String, (Value, String)>,
}

thread_local! {
    static DESKS: RefCell<HashMap<String, Desk>> = RefCell::default();
}

pub fn target_for(host: &str) -> Result<Target, String> {
    if host == "local" {
        Ok(Target::Unix(hearth_core::paths::socket_path()))
    } else {
        Target::parse(host)
    }
}

/// `start`: when it is this computer's server and it does not run, start it.
fn connect_blocking(host: String, start: bool) -> Connected {
    let target = target_for(&host).map_err(ConnectError::Io)?;
    let local_default = matches!(&target, Target::Unix(p) if *p == hearth_core::paths::socket_path());
    match Client::connect(&target, "app", "hearth-app") {
        Err(ConnectError::NoServer(_)) if local_default && start => {
            hearth_core::conn::ensure_local_server()?;
            Client::connect(&target, "app", "hearth-app")
        }
        r => r,
    }
}

/// Where a widget is on its window, for tests that click on it.
fn on_surface(w: &impl IsA<gtk::Widget>) -> Option<[i32; 2]> {
    let native = w.native()?;
    let p = w.compute_point(&native, &gtk::graphene::Point::zero())?;
    let (dx, dy) = native.surface_transform();
    Some([p.x() as i32 + dx as i32, p.y() as i32 + dy as i32])
}

/// A web address in plain text, without the punctuation or bracket after it.
/// A group that takes one letter at a time finds none longer than 64: VTE
/// limits the depth.
const PLAIN_LINK: &str = r#"\b(?:https?|ftp)://(?=[^\s()<>"'`\]{}.,;:!?])[^\s()<>"'`]*(?:\([^\s()<>"'`]*\)[^\s()<>"'`]*)*(?<![\[\]{}.,;:!?])"#;

/// The link under a point: one the program marked (OSC 8), or plain text.
fn link_at(term: &vte::Terminal, x: f64, y: f64) -> Option<glib::GString> {
    term.check_hyperlink_at(x, y).or_else(|| term.check_match_at(x, y).0)
}

/// The text of a link says nothing about where it goes, and the program that
/// wrote it may run elsewhere: only the web, mail, and files of this computer.
fn may_open(uri: &str, local: bool) -> bool {
    let (scheme, rest) = uri.split_once(':').unwrap_or_default();
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" | "ftp" | "mailto" => true,
        "file" => {
            let host = rest.strip_prefix("//").and_then(|r| r.split('/').next()).unwrap_or("");
            local && (matches!(host, "" | "localhost") || host == glib::host_name().as_str())
        }
        _ => false,
    }
}

fn dropped(term: &vte::Terminal, value: &glib::Value) -> bool {
    // Paths as arguments for a shell, each followed by a space.
    let quoted = |f: &gio::File| f.path().map(|p| format!("'{}' ", p.to_string_lossy().replace('\'', r"'\''")));
    let text = match value.get::<gdk::FileList>() {
        Ok(files) => files.files().iter().filter_map(quoted).collect(),
        Err(_) => value.get::<String>().unwrap_or_default(),
    };
    if text.is_empty() || !term.is_input_enabled() {
        return false;
    }
    term.paste_text(&text);
    true
}

impl Win {
    pub fn new(app: &adw::Application, opts: Options) -> Rc<Win> {
        let ui = build_ui(app);
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let win = Rc::new(Win {
            ui,
            here: RefCell::default(),
            awaited: RefCell::default(),
            awaits: Cell::new(0),
            late: RefCell::default(),
            in_key: Cell::new(false),
            held: RefCell::default(),
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            outbox: RefCell::default(),
            st: RefCell::new(State {
                host: opts.host,
                conn: Conn::Down { next: Some(Instant::now()) },
                reason: String::new(),
                client_id: String::new(),
                incarnation: String::new(),
                session: None,
                want_session: opts.session,
                new_session: opts.new_session,
                first_show: true,
                sessions: BTreeMap::new(),
                seq: 0,
                early_events: None,
                config: Value::Null,
                hosts: vec![],
                keymap: Keymap::default(),
                local: Value::Null,
                retry: FIRST_RETRY,
                panes: HashMap::new(),
                subs: HashMap::new(),
                orphans: HashMap::new(),
                last_sub: 0,
                pages: HashMap::new(),
                pending: vec![],
                sent: 0,
                input_seq: 0,
                unacked: BTreeMap::new(),
                remote_control: opts.remote_control,
                stopped: false,
                up_since: Instant::now(),
                font_scale: 1.0,
                log: vec![],
                toasted: None,
                copy_toast: None,
                created_first: false,
                told: None,
                probe_nonce: Value::Null,
            }),
            syncing: Cell::new(false),
            timers: RefCell::default(),
            wake_queued: std::sync::Arc::default(),
            size_check_queued: Cell::new(false),
        });
        let config_known = opts.config.is_object();
        win.st.borrow_mut().use_local(opts.config);
        win.wire();
        if !config_known && win.st.borrow().host != "local" {
            win.ask_local_config("config.get");
        }
        WINDOWS.with(|ws| ws.borrow_mut().push((win.id, win.clone())));
        // The loop sleeps until the connection has something (see `waker`).
        // This slow timer is only a safety net for missed size changes.
        let w = Rc::downgrade(&win);
        let safety = glib::timeout_add_local(Duration::from_secs(1), move || {
            if let Some(w) = w.upgrade() {
                w.with(|w, s| w.tick(s));
            }
            glib::ControlFlow::Continue
        });
        win.timers.borrow_mut().push(safety);
        if probe_path().is_some() {
            // Tests read the app's state even while it is disconnected.
            let w = Rc::downgrade(&win);
            let probe = glib::timeout_add_local(Duration::from_millis(100), move || {
                if let Some(w) = w.upgrade() {
                    w.with(|w, s| w.write_probe(s));
                }
                glib::ControlFlow::Continue
            });
            win.timers.borrow_mut().push(probe);
        }
        win.wake();
        win.with(|w, s| w.refresh_title(s));
        win.ui.window.present();
        // Or the first button has the keyboard until there is a pane, and Enter
        // opens its menu.
        gtk::prelude::GtkWindowExt::set_focus(&win.ui.window, gtk::Widget::NONE);
        win
    }

    /// Runs `f` with the state, or soon after if the state is in use.
    pub fn with<F: FnOnce(&Rc<Win>, &mut State) + 'static>(self: &Rc<Win>, f: F) {
        match self.st.try_borrow_mut() {
            Ok(mut s) => f(self, &mut s),
            Err(_) => {
                let w = self.clone();
                glib::idle_add_local_once(move || w.with(f));
            }
        }
    }

    fn wire(self: &Rc<Win>) {
        let ui = &self.ui;
        // Window actions, used by menus, the context menu and notifications.
        for name in hearth_core::actions::SIMPLE {
            let a = gio::SimpleAction::new(name, None);
            let w = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(w) = w.upgrade() {
                    w.with(move |w, s| w.run_action(s, name, json!({})));
                }
            });
            ui.window.add_action(&a);
        }
        let rc = gio::SimpleAction::new_stateful("remote-control", None, &self.st.borrow().remote_control.to_variant());
        let w = Rc::downgrade(self);
        rc.connect_activate(move |_, _| {
            if let Some(w) = w.upgrade() {
                w.with(|w, s| w.run_action(s, "toggle-remote-control", json!({})));
            }
        });
        ui.window.add_action(&rc);

        // Keys: capture phase, so bindings win over the terminal.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let w = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, code, mods| {
            let Some(w) = w.upgrade() else { return glib::Propagation::Proceed };
            if !w.in_key.replace(true) {
                let w = w.clone();
                glib::idle_add_local_full(glib::Priority::HIGH, move || {
                    w.in_key.set(false);
                    glib::ControlFlow::Break
                });
            }
            // An open dialog or menu has the keyboard.
            let in_menu = gtk::prelude::GtkWindowExt::focus(&w.ui.window).is_some_and(|f| f.ancestor(gtk::Popover::static_type()).is_some());
            if in_menu || w.ui.window.visible_dialog().is_some() {
                return glib::Propagation::Proceed;
            }
            let Some(chord) = chord_from(key, mods) else { return glib::Propagation::Proceed };
            // Only a character that is not ASCII needs the look at the layouts.
            let other = key.to_unicode().is_some_and(|c| !c.is_ascii());
            let entries = other.then(|| gtk::prelude::WidgetExt::display(&w.ui.window).map_keycode(code)).flatten().unwrap_or_default();
            let latin = ascii_key(entries.iter().map(|(k, key)| (k.level(), *key))).and_then(|k| chord_from(k, mods));
            w.press_chord(chord, latin)
        });
        ui.window.add_controller(keys);
        // No limit: a dialog keeps its keys from the window otherwise.
        let keys = gtk::EventControllerKey::builder().propagation_phase(gtk::PropagationPhase::Capture).propagation_limit(gtk::PropagationLimit::None).build();
        let w = Rc::downgrade(self);
        keys.connect_key_pressed(move |k, _, _, _| {
            let held = w.upgrade().zip(k.current_event()).is_some_and(|(w, e)| w.hold_key(e));
            if held { glib::Propagation::Stop } else { glib::Propagation::Proceed }
        });
        ui.window.add_controller(keys);

        let w = Rc::downgrade(self);
        ui.tab_view.connect_close_page(move |tv, page| {
            let Some(w) = w.upgrade() else { return glib::Propagation::Proceed };
            if w.syncing.get() {
                tv.close_page_finish(page, true);
                return glib::Propagation::Stop;
            }
            tv.close_page_finish(page, false);
            let holder = page.child();
            w.with(move |w, s| {
                if let Some(wid) = s.window_of_holder(&holder) {
                    w.confirm_close_window(s, wid);
                }
            });
            glib::Propagation::Stop
        });
        let w = Rc::downgrade(self);
        ui.tab_view.connect_selected_page_notify(move |tv| {
            let Some(w) = w.upgrade() else { return };
            if w.syncing.get() {
                return;
            }
            let Some(holder) = tv.selected_page().map(|p| p.child()) else { return };
            w.with(move |w, s| {
                let Some(wid) = s.window_of_holder(&holder) else { return };
                if s.pages.contains_key(&wid) {
                    w.keep(s, true);
                }
            });
        });
        let w = Rc::downgrade(self);
        ui.window.connect_is_active_notify(move |window| {
            let active = window.is_active();
            if let Some(w) = w.upgrade() {
                w.with(move |w, s| {
                    w.seen(s);
                    // The mouse may be let go elsewhere, and nobody tells.
                    if !active {
                        s.panes.values().for_each(|p| feed_held(&p.term, &p.held));
                    }
                });
            }
        });
        // GTK hands the keyboard on by itself when what had it goes away.
        let w = Rc::downgrade(self);
        ui.window.connect_focus_widget_notify(move |_| {
            let w = w.clone();
            glib::idle_add_local_once(move || {
                if let Some(w) = w.upgrade().filter(|w| w.has_keyboard()) {
                    w.with(|w, s| w.give(s));
                }
            });
        });
        // A dialog gives the keyboard back to what had it: the button of the
        // menu it was opened from.
        let w = Rc::downgrade(self);
        ui.window.connect_visible_dialog_notify(move |window| {
            if window.visible_dialog().is_some() {
                return;
            }
            let w = w.clone();
            glib::idle_add_local_once(move || {
                let Some(w) = w.upgrade() else { return };
                if !w.in_search() {
                    w.with(|w, s| w.give(s));
                }
            });
        });
        // A closed menu leaves the keyboard on its button.
        for menu in [&ui.session_button, &ui.main_menu] {
            let w = Rc::downgrade(self);
            menu.popover().unwrap().connect_closed(move |_| {
                let w = w.clone();
                glib::idle_add_local_once(move || {
                    let Some(w) = w.upgrade() else { return };
                    w.with(|w, s| w.give(s));
                });
            });
        }
        let w = Rc::downgrade(self);
        ui.tab_view.connect_page_reordered(move |_, page, index| {
            let Some(w) = w.upgrade() else { return };
            if w.syncing.get() {
                return;
            }
            let holder = page.child();
            w.with(move |w, s| {
                if let Some(wid) = s.window_of_holder(&holder) {
                    w.call(s, "window.move", json!({"window": wid, "index": index}), |_, _, _| {});
                }
            });
        });
        // A tab dropped on the tab bar of another window belongs to the window
        // it came from: a session's tabs are together.
        let w = Rc::downgrade(self);
        ui.tab_view.connect_page_attached(move |tv, page, _| {
            if w.upgrade().is_none_or(|w| w.syncing.get()) {
                return;
            }
            let (tv, page) = (tv.clone(), page.clone());
            glib::idle_add_local_once(move || {
                let holder = page.child();
                let owner = WINDOWS.with(|ws| ws.borrow().iter().find(|(_, w)| w.st.try_borrow().is_ok_and(|s| s.window_of_holder(&holder).is_some())).map(|(_, w)| w.clone()));
                if let Some(o) = owner.filter(|o| o.ui.tab_view != tv) {
                    o.syncing.set(true);
                    tv.transfer_page(&page, &o.ui.tab_view, o.ui.tab_view.n_pages());
                    o.syncing.set(false);
                    o.with(|w, s| w.sync(s));
                }
            });
        });
        let w = Rc::downgrade(self);
        ui.banner.connect_button_clicked(move |_| {
            if let Some(w) = w.upgrade() {
                w.with(|w, s| w.run_action(s, "reconnect", json!({})));
            }
        });
        let w = Rc::downgrade(self);
        ui.session_button.popover().unwrap().connect_show(move |_| {
            if let Some(w) = w.upgrade() {
                w.with(|w, s| w.fill_session_list(s));
                // The arrow keys start on this session, once it is shown.
                let list = w.ui.session_list.downgrade();
                glib::idle_add_local_once(move || {
                    let Some(list) = list.upgrade() else { return };
                    let mut row = list.first_child();
                    while let Some(r) = &row {
                        if r.has_css_class("current") {
                            break;
                        }
                        row = r.next_sibling();
                    }
                    if let Some(r) = row.or(list.first_child()) {
                        r.grab_focus();
                    }
                });
            }
        });
        let w = Rc::downgrade(self);
        ui.session_list.connect_row_activated(move |_, row| {
            let Some(w) = w.upgrade() else { return };
            let what = row.widget_name().to_string();
            w.ui.session_button.popdown();
            w.with(move |w, s| {
                if let Some(sid) = what.strip_prefix("session:") {
                    w.switch_session(s, sid.to_string());
                } else if let Some(h) = what.strip_prefix("host:") {
                    w.switch_host(s, h.to_string());
                } else if what == "new-session" {
                    w.run_action(s, "new-session", json!({}));
                }
            });
        });
        // Anything that can change pane sizes asks for a size check.
        for prop in ["default-width", "default-height", "maximized", "fullscreened"] {
            let w = Rc::downgrade(self);
            ui.window.connect_notify_local(Some(prop), move |_, _| {
                if let Some(w) = w.upgrade() {
                    w.check_sizes_soon();
                }
            });
        }
        let w = Rc::downgrade(self);
        ui.banner.connect_revealed_notify(move |_| {
            if let Some(w) = w.upgrade() {
                w.check_sizes_soon();
            }
        });
        self.wire_search();
        let w = Rc::downgrade(self);
        let dark = Cell::new(Some(adw::StyleManager::default().connect_dark_notify(move |_| {
            if let Some(w) = w.upgrade() {
                w.with(|w, s| {
                    s.panes.values().for_each(|p| s.style(&p.term));
                    w.send_theme(s);
                });
            }
        })));
        let w = Rc::downgrade(self);
        ui.window.connect_close_request(move |_| {
            if let Some(id) = dark.take() {
                adw::StyleManager::default().disconnect(id);
            }
            if let Some(w) = w.upgrade() {
                for id in w.timers.take() {
                    id.remove();
                }
                WINDOWS.with(|ws| ws.borrow_mut().retain(|(i, _)| *i != w.id));
                w.with(|w, s| {
                    w.leave_desk(s);
                    // Programs keep running on the server; this only disconnects.
                    s.conn = Conn::Closed;
                    s.pending.clear();
                });
            }
            glib::Propagation::Proceed
        });
    }

    fn wire_search(self: &Rc<Win>) {
        let entry = &self.ui.search_entry;
        let find = |older: bool| {
            let w = Rc::downgrade(self);
            move |_: &gtk::SearchEntry| {
                if let Some(w) = w.upgrade() {
                    w.with(move |w, s| w.find(s, older));
                }
            }
        };
        let w = Rc::downgrade(self);
        entry.connect_search_changed(move |_| {
            let Some(w) = w.upgrade() else { return };
            w.with(|w, s| {
                // From what is in view: the selected match would be passed over
                // while its text is still being typed.
                if let Some(p) = w.here().and_then(|b| s.panes.get(&b)) {
                    p.term.unselect_all();
                }
                w.find(s, true);
            });
        });
        entry.connect_activate(find(true));
        entry.connect_previous_match(find(true));
        entry.connect_next_match(find(false));
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |k, key, _, mods| {
            if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter) && mods.contains(gdk::ModifierType::SHIFT_MASK) {
                if let Some(e) = k.widget() {
                    e.emit_by_name::<()>("next-match", &[]);
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        entry.add_controller(keys);
        let w = Rc::downgrade(self);
        self.ui.search.connect_search_mode_enabled_notify(move |bar| {
            let Some(w) = w.upgrade() else { return };
            // The bar takes its height from the terminals.
            w.check_sizes_soon();
            if bar.is_search_mode() {
                return;
            }
            w.with(|w, s| {
                for p in s.panes.values() {
                    p.term.search_set_regex(None, 0);
                }
                w.give(s);
            });
        });
    }

    fn in_search(&self) -> bool {
        gtk::prelude::GtkWindowExt::focus(&self.ui.window).is_some_and(|f| f.is_ancestor(&self.ui.search_entry))
    }

    /// Selects the next match of the find bar's text in the focused pane, as
    /// typed; upper and lower case only count when there is a capital.
    fn find(self: &Rc<Win>, s: &mut State, older: bool) {
        const MULTILINE: u32 = 0x400;
        const CASELESS: u32 = 0x8;
        const UTF: u32 = 0x80000;
        let text = self.ui.search_entry.text().to_string();
        self.ui.search_entry.remove_css_class("error");
        let Some(p) = self.here().and_then(|b| s.panes.get(&b)) else { return };
        if text.is_empty() || !self.ui.search.is_search_mode() {
            return p.term.search_set_regex(None, 0);
        }
        let caseless = if text.chars().any(char::is_uppercase) { 0 } else { CASELESS };
        let Ok(re) = vte::Regex::for_search(&glib::Regex::escape_string(&text), MULTILINE | UTF | caseless) else { return };
        p.term.search_set_regex(Some(&re), 0);
        p.term.search_set_wrap_around(true);
        let search = || if older { p.term.search_find_previous() } else { p.term.search_find_next() };
        if !search() {
            // VTE does not come back to the match that is selected, when it is
            // the only one: look again without it.
            p.term.unselect_all();
            if !search() {
                self.ui.search_entry.add_css_class("error");
            }
        }
    }

    /// A dialog shows what is in it two frames after it opens, and until then
    /// nothing has the keyboard: what is typed would be lost. Holds the key and
    /// has it come again once the dialog can take it.
    fn hold_key(self: &Rc<Win>, key: gdk::Event) -> bool {
        let opens = |w: &Win| w.ui.window.visible_dialog().and_then(|d| d.child()).is_some_and(|c| !c.is_mapped());
        let first = self.held.borrow().is_empty();
        if first && !opens(self) {
            return false;
        }
        self.held.borrow_mut().push(key);
        if first {
            let w = Rc::downgrade(self);
            self.ui.window.add_tick_callback(move |window, _| {
                let Some(w) = w.upgrade() else { return glib::ControlFlow::Break };
                if opens(&w) {
                    return glib::ControlFlow::Continue;
                }
                for key in w.held.take() {
                    #[allow(deprecated)]
                    gtk::prelude::WidgetExt::display(window).put_event(key);
                }
                glib::ControlFlow::Break
            });
        }
        true
    }

    pub fn press_chord(self: &Rc<Win>, chord: Chord, latin: Option<Chord>) -> glib::Propagation {
        let Ok(mut s) = self.st.try_borrow_mut() else { return glib::Propagation::Proceed };
        let out = s.keymap.press_on_layout(chord.clone(), latin);
        self.refresh_title(&mut s);
        let own = |a: &str, args: &Value| s.config["actions"].as_array().and_then(|l| l.iter().find(|x| x["name"] == a)).is_some_and(|d| !palette::asks(d, args));
        let waits = matches!(&out, Outcome::Run(a, args) if follows_keyboard(a) || own(a, args));
        // Without a pane these go to a header button, and Enter would press it.
        // Tab may, when it is not just early.
        let early = matches!(s.conn, Conn::Connecting(..)) && !self.ui.banner.is_revealed() || s.early_events.is_some();
        let moves = gtk::prelude::GtkWindowExt::focus(&self.ui.window).is_none() && !chord.ctrl && !chord.alt && !chord.sup
            && (["up", "down", "left", "right"].contains(&chord.key.as_str()) || chord.key == "tab" && early);
        drop(s);
        match out {
            Outcome::Pass if moves => glib::Propagation::Stop,
            Outcome::Run(a, args) if self.awaited.borrow().is_some() && waits => {
                self.late.borrow_mut().push_back(Late::Action(a, args));
                glib::Propagation::Stop
            }
            Outcome::Run(a, args) => {
                self.with(move |w, s| w.run_action(s, &a, args));
                glib::Propagation::Stop
            }
            Outcome::Pending | Outcome::Swallow => glib::Propagation::Stop,
            Outcome::Pass if self.awaited.borrow().is_some() && is_tab_key(&chord) => {
                self.late.borrow_mut().push_back(Late::Tab(chord));
                glib::Propagation::Stop
            }
            // The number of the tab shown, or of none: a shell would repeat the
            // next letter as often.
            Outcome::Pass if is_tab_key(&chord) && self.ui.tab_view.n_pages() > 1 && self.tab_for(&chord).is_none() => glib::Propagation::Stop,
            Outcome::Pass => glib::Propagation::Proceed,
        }
    }

    /// The tab one of the tab view's own keys goes to, if that is another one.
    fn tab_for(&self, c: &Chord) -> Option<adw::TabPage> {
        let v = &self.ui.tab_view;
        let (n, at) = (v.n_pages(), v.selected_page().map_or(0, |p| v.page_position(&p)));
        let to = match c.key.parse::<i32>() {
            Ok(d) => (d + 9) % 10,
            Err(_) => (at + if c.shift { n - 1 } else { 1 }) % n.max(1),
        };
        (to < n && to != at).then(|| v.nth_page(to))
    }

    // ---------------------------------------------------------------- RPC

    pub fn call<F: FnOnce(&Rc<Win>, &mut State, Result<Value, ApiError>) + 'static>(self: &Rc<Win>, s: &mut State, method: &str, params: Value, cb: F) {
        match &s.conn {
            Conn::Up(c, _) => {
                let rx = c.call_async(method, params);
                s.sent += 1;
                s.pending.push((s.sent, rx, Box::new(cb)));
            }
            _ => {
                let e = ApiError::new("not_ready", format!("not connected to {}", s.host));
                cb(self, s, Err(e));
            }
        }
    }

    /// Calls a method and shows its error, if any, as a toast.
    pub fn call_toast(self: &Rc<Win>, s: &mut State, method: &str, params: Value) {
        let m = method.to_string();
        self.call(s, method, params, move |w, s, r| {
            if let Err(e) = r {
                w.toast(s, &format!("{m}: {}", e.message));
            }
        });
    }

    pub fn toast(self: &Rc<Win>, s: &mut State, text: &str) {
        s.note(text.to_string());
        // They show one after the other: repeats would go on for minutes.
        if s.toasted.as_ref().is_some_and(|(t, at)| t == text && at.elapsed() < Duration::from_secs(5)) {
            return;
        }
        s.toasted = Some((text.to_string(), Instant::now()));
        let toast = adw::Toast::builder().title(text).use_markup(false).build();
        if s.copy_toast.is_some() {
            // Before that one, which stays until it is answered.
            toast.set_priority(adw::ToastPriority::High);
        }
        self.ui.toasts.add_toast(toast);
    }

    // --------------------------------------------------------------- tick

    /// Queues a `tick` on the main loop; callable from any thread.
    fn waker(&self) -> impl Fn() + Send + Sync + 'static {
        let (id, queued) = (self.id, self.wake_queued.clone());
        move || {
            if !queued.swap(true, std::sync::atomic::Ordering::AcqRel) {
                // Always queued on the main loop's thread (unlike `invoke`,
                // which may run on the calling thread).
                glib::idle_add_once(move || {
                    let w = WINDOWS.with(|ws| ws.borrow().iter().find(|(i, _)| *i == id).map(|(_, w)| w.clone()));
                    if let Some(w) = w {
                        w.with(|w, s| w.tick(s));
                    }
                });
            }
        }
    }

    fn wake(&self) {
        (self.waker())();
    }

    /// Checks pane sizes once the next layout has happened.
    fn check_sizes_soon(self: &Rc<Win>) {
        if self.size_check_queued.replace(true) {
            return;
        }
        for ms in [30, 200] {
            let w = Rc::downgrade(self);
            glib::timeout_add_local_once(Duration::from_millis(ms), move || {
                if let Some(w) = w.upgrade() {
                    if ms == 200 {
                        w.size_check_queued.set(false);
                    }
                    w.wake();
                }
            });
        }
    }

    fn tick(self: &Rc<Win>, s: &mut State) {
        self.wake_queued.store(false, std::sync::atomic::Ordering::Release);
        match &s.conn {
            Conn::Down { next: Some(next) } if Instant::now() >= *next => {
                let (tx, rx) = std::sync::mpsc::channel();
                let (host, start) = (s.host.clone(), !s.stopped);
                let wake = self.waker();
                std::thread::spawn(move || {
                    let _ = tx.send(connect_blocking(host, start));
                    wake();
                });
                s.conn = Conn::Connecting(Instant::now(), rx);
                self.refresh_title(s);
            }
            Conn::Connecting(_, rx) => match rx.try_recv() {
                Ok(Ok((c, rx))) => {
                    c.limit_backlog(MAX_BEHIND);
                    c.write_in_background();
                    c.set_waker(self.waker());
                    s.conn = Conn::Up(Rc::new(c), rx);
                    self.on_connected(s);
                    // Messages that arrived before the waker was set.
                    self.wake();
                }
                Ok(Err(e)) => self.connection_lost(s, e.to_string()),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.connection_lost(s, "connect thread failed".into()),
            },
            _ => {}
        }
        if let Conn::Up(_, rx) = &s.conn {
            let mut batch = vec![];
            let mut bytes = 0;
            loop {
                if bytes >= FEED_BUDGET {
                    // Let the UI draw, then continue with the rest.
                    self.wake();
                    break;
                }
                match rx.try_recv() {
                    Ok(m) => {
                        bytes += match &m {
                            Incoming::Data { bytes: b, .. } => b.len(),
                            Incoming::Snapshot { bytes: b, .. } => b.len(),
                            _ => 0,
                        };
                        batch.push(m);
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        batch.push(Incoming::Closed("connection closed".into()));
                        break;
                    }
                }
            }
            for m in batch {
                self.on_incoming(s, m);
                if !matches!(s.conn, Conn::Up(..)) {
                    break;
                }
            }
        }
        for p in s.panes.values_mut().filter(|p| p.sub.is_none() && !p.attaching && p.term.is_mapped()) {
            if p.least < p.sent_size.1 && no_scrollback(&p.term) {
                p.generation.clear();
            }
        }
        for p in s.panes.values_mut().filter(|p| p.stale && p.sub.is_some() && p.at_pty_size()) {
            // A reset leaves the view at the oldest rows when it is scrolled up.
            if let Some(a) = p.term.vadjustment() {
                a.set_value(a.upper() - a.page_size());
            }
            p.generation.clear();
            p.want_attach = true;
        }
        // Attach panes once laid out, so the attach carries their real size.
        let ready: Vec<String> = s
            .panes
            .iter()
            .filter(|(_, p)| p.want_attach && p.term.is_mapped() && p.term.width() > 1)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ready {
            self.attach(s, &id, true);
        }
        // VTE has no signal for grid size changes; compare here, after
        // anything that can change a layout (`check_sizes_soon`).
        let changed: Vec<String> = s
            .panes
            .iter()
            .filter(|(_, p)| p.sub.is_some() && p.term.is_mapped() && (p.least < p.sent_size.1 || (p.term.column_count(), p.term.row_count()) != p.sent_size))
            .map(|(id, _)| id.clone())
            .collect();
        for id in changed {
            self.schedule_resize(s, &id);
        }
        // Responses: run callbacks whose answers have arrived, in the order
        // the server sent them. One can arrive behind the search, before
        // another ahead of it: search until there are no more.
        let mut ready = vec![];
        loop {
            let found = ready.len();
            let mut i = 0;
            while i < s.pending.len() {
                let r = match s.pending[i].1.try_recv() {
                    Err(TryRecvError::Empty) => {
                        i += 1;
                        continue;
                    }
                    Err(TryRecvError::Disconnected) => Err(ApiError::new("failed", "connection closed")),
                    Ok(mut r) => {
                        match &mut r {
                            Ok(v) => drop_zero_bytes(v),
                            Err(e) => e.message.retain(|c| c != '\0'),
                        }
                        r
                    }
                };
                let (n, _, cb) = s.pending.remove(i);
                ready.push((n, r, cb));
            }
            if ready.len() == found {
                break;
            }
        }
        ready.sort_by_key(|(n, ..)| *n);
        for (_, r, cb) in ready {
            cb(self, s, r);
        }
    }

    fn connection_lost(self: &Rc<Win>, s: &mut State, reason: String) {
        if matches!(s.conn, Conn::Closed) {
            return;
        }
        let delay = s.retry;
        s.retry = (delay * 2).min(Duration::from_secs(10));
        let was_up = matches!(s.conn, Conn::Up(..));
        // Where a connection starts one: here and at the other end of ssh.
        let starts = s.stopped && !s.host.starts_with("tcp:") && !s.host.starts_with("unix:");
        // To look whether it is there again costs a login, maybe a password.
        let next = (!starts || s.host == "local").then(|| Instant::now() + delay);
        s.conn = Conn::Down { next };
        let w = Rc::downgrade(self);
        glib::timeout_add_local_once(delay, move || {
            if let Some(w) = w.upgrade() {
                w.wake();
            }
        });
        s.reason = reason.clone();
        let unsure: HashSet<String> = s.unacked.values().cloned().collect();
        s.forget_connection();
        self.forget_typed(s);
        for (id, p) in s.panes.iter_mut() {
            p.sub = None;
            p.old_sub = None;
            p.attaching = false;
            p.term.set_input_enabled(false);
            if unsure.contains(id) {
                p.input_unsure = true;
            }
            refresh_pane_header(p, &s.client_id);
        }
        let mut text = format!("Disconnected from {}: {}. Reconnecting…", s.host, reason.replace('\0', ""));
        if !unsure.is_empty() {
            let mut v: Vec<_> = unsure.into_iter().collect();
            v.sort();
            text.push_str(&format!(" Input sent to {} was not confirmed.", v.join(", ")));
        }
        if starts {
            text = "The server was stopped.".into();
        }
        self.ui.banner.set_title(&text);
        self.ui.banner.set_button_label(Some(if starts { "Start it" } else { "Reconnect now" }));
        self.ui.banner.set_revealed(true);
        if was_up {
            s.note(text);
        }
        self.refresh_title(s);
    }

    fn on_connected(self: &Rc<Win>, s: &mut State) {
        let Conn::Up(c, _) = &s.conn else { return };
        s.retry = FIRST_RETRY;
        s.stopped = false;
        s.up_since = Instant::now();
        let welcome = c.welcome.clone();
        s.client_id = welcome["client_id"].as_str().unwrap_or("").into();
        let inc = welcome["server"]["incarnation"].as_str().unwrap_or("").to_string();
        if !s.incarnation.is_empty() && s.incarnation != inc {
            s.note("server restarted: terminals start from a fresh snapshot".into());
        }
        let gone = DESKS.with_borrow_mut(|d| {
            let desk = d.entry(s.host.clone()).or_default();
            if desk.incarnation == inc {
                return vec![];
            }
            let old = desk.incarnation.is_empty();
            let shown = std::mem::take(&mut desk.shown);
            *desk = Desk { incarnation: inc.clone(), old, shown, ..Desk::default() };
            desk.shown.keys().cloned().collect()
        });
        // Its terminals have ended, and others can have their ids.
        for b in gone {
            self.take_back(s, &b);
        }
        s.incarnation = inc;
        s.reason.clear();
        self.ui.banner.set_revealed(false);
        if s.remote_control {
            self.call_toast(s, "client.set", json!({"remote_control": true}));
        }
        // Before a session can be created, so its first program sees it.
        self.send_theme(s);
        self.load_config(s);
        self.bootstrap(s);
        self.refresh_title(s);
        // The other windows on this host that wait to be asked need not be.
        let host = s.host.clone();
        glib::idle_add_local_once(move || {
            for w in WINDOWS.with(|ws| ws.borrow().iter().map(|(_, w)| w.clone()).collect::<Vec<_>>()) {
                let host = host.clone();
                w.with(move |w, s| {
                    if s.host == host && matches!(s.conn, Conn::Down { next: None }) {
                        w.run_action(s, "reconnect", json!({}));
                    }
                });
            }
        });
    }

    /// Asks for everything there is, and from then on for what changes. Such
    /// events can be here before the answer is.
    fn bootstrap(self: &Rc<Win>, s: &mut State) {
        s.early_events = Some(vec![]);
        self.call(s, "session.bootstrap", json!({"subscribe": true}), |w, s, r| {
            let early = s.early_events.take();
            match r {
                Ok(v) => w.on_bootstrap(s, v),
                Err(e) => w.toast(s, &format!("bootstrap failed: {}", e.message)),
            }
            for v in early.into_iter().flatten() {
                w.on_event(s, v);
            }
        });
    }

    /// Programs ask the server for the background color. An older server
    /// refuses this and keeps answering with its own.
    fn send_theme(self: &Rc<Win>, s: &mut State) {
        let (fg, bg, palette) = s.colors();
        self.call(s, "client.set", json!({"foreground": fg, "background": bg}), |_, _, _| {});
        self.call(s, "client.set", json!({"palette": palette}), |_, _, _| {});
    }

    fn apply_local(self: &Rc<Win>, s: &mut State, cfg: Value) {
        s.use_local(cfg);
        s.panes.values().for_each(|p| s.style(&p.term));
        self.send_theme(s);
    }

    /// Keys, hosts and looks for a window on another host. `first` may be
    /// `config.reload`.
    fn ask_local_config(self: &Rc<Win>, first: &'static str) {
        let w = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let ask = move || {
                let c = connect_blocking("local".into(), true).ok()?.0;
                c.call(first, json!({})).ok()?;
                c.call("config.get", json!({})).ok()
            };
            if let (Ok(Some(mut cfg)), Some(w)) = (gio::spawn_blocking(ask).await, w.upgrade()) {
                drop_zero_bytes(&mut cfg);
                w.with(move |w, s| {
                    if let Some(e) = cfg["error"].as_str() {
                        w.toast(s, &format!("config error on this computer: {e}"));
                    } else if let Some(d) = cfg["diagnostics"][0].as_str().filter(|_| first == "config.reload") {
                        w.toast(s, &format!("config on this computer: {d}"));
                    }
                    w.apply_local(s, cfg);
                });
            }
        });
    }

    fn load_config(self: &Rc<Win>, s: &mut State) {
        // Trust is decided by the server asked, not the one current when the
        // answer arrives: a reply can still come in after a host switch.
        let local = s.host == "local";
        self.call(s, "config.get", json!({}), move |w, s, r| {
            if let Ok(cfg) = r {
                // Another host must not decide what the keys here do (paste,
                // say), nor which commands its bookmarks run.
                if local && s.host == "local" {
                    w.apply_local(s, cfg.clone());
                }
                if let Some(e) = cfg["error"].as_str() {
                    w.toast(s, &format!("config error: {e}"));
                }
                s.config = cfg;
                // Less is for new terminals: here it would cut what is there.
                for p in s.panes.values() {
                    p.term.set_scrollback_lines(s.history().max(p.term.scrollback_lines()));
                }
                w.refresh_title(s);
            }
        });
    }

    fn on_bootstrap(self: &Rc<Win>, s: &mut State, v: Value) {
        s.seq = v["seq"].as_u64().unwrap_or(0);
        s.sessions.clear();
        for view in v["sessions"].as_array().into_iter().flatten() {
            if let Some(id) = view["id"].as_str() {
                s.sessions.insert(id.into(), view.clone());
            }
        }
        self.catch_up(s);
        let want = s.want_session.take();
        let fresh = std::mem::take(&mut s.new_session);
        let chosen = if fresh {
            None
        } else {
            want.as_deref()
                .and_then(|w| s.resolve_session(w))
                .or_else(|| s.session.clone().filter(|id| s.sessions.contains_key(id)))
                // Not when the one shown was closed, before the link was lost or
                // since: the page says so, as with a link.
                .or_else(|| s.first_session().filter(|_| s.session.is_none() && !self.on_empty_page()))
        };
        match chosen {
            Some(id) => {
                if s.session.as_ref() != Some(&id) {
                    s.first_show = true;
                }
                s.session = Some(id);
                self.sync(s);
                if let Some(w) = want.filter(|w| !fresh && s.resolve_session(w).is_none()) {
                    self.toast(s, &format!("There is no session '{w}', or more than one. This is another."));
                }
                // One chosen without a connection.
                if self.here() != s.told {
                    self.tell_here(s);
                }
            }
            None if !s.created_first && (fresh || s.sessions.is_empty()) => {
                // Nothing to show yet: start a session so the window is usable.
                s.created_first = true;
                let name = want.unwrap_or_default();
                let params = if name.is_empty() { json!({}) } else { json!({"name": name}) };
                self.call_in_dir_of(s, None, "session.create", params, |w, s, r| match r {
                    Ok(ids) => {
                        if let Some(sid) = ids["session"].as_str() {
                            w.switch_session(s, sid.into());
                        }
                    }
                    Err(e) => w.toast(s, &format!("could not create a session: {}", e.message)),
                });
            }
            None => {
                s.session = None;
                self.sync(s);
            }
        }
    }

    // ------------------------------------------------------------ incoming

    fn on_incoming(self: &Rc<Win>, s: &mut State, m: Incoming) {
        match m {
            Incoming::Closed(r) => self.connection_lost(s, r),
            Incoming::Snapshot { sub, offset, bytes } => {
                let Some(b) = s.subs.get(&sub).cloned() else {
                    if sub > s.last_sub {
                        s.orphans.entry(sub).or_default().push(Incoming::Snapshot { sub, offset, bytes });
                    }
                    return;
                };
                if let Some(p) = s.panes.get_mut(&b) {
                    // Restore into a grid of the snapshot's size; if that is
                    // not our widget's size, VTE then resizes like any terminal.
                    let (cols, rows) = (p.pty.0 as i64, p.pty.1 as i64);
                    let resize = cols > 1 && rows > 1 && (p.term.column_count(), p.term.row_count()) != (cols, rows);
                    if resize {
                        p.term.set_size(cols, rows);
                    }
                    p.filter = QueryFilter::new();
                    // A reset in the stream, as VTE may have output from
                    // before still to read, which `reset()` would leave.
                    p.held.take();
                    p.term.feed(b"\x18\x1bc");
                    p.term.feed(&p.filter.push(&bytes));
                    if resize {
                        p.term.queue_resize();
                    }
                    p.offset = offset;
                    p.fed.0 += 1;
                }
            }
            Incoming::Data { sub, offset, bytes } => {
                let Some(b) = s.subs.get(&sub).cloned() else {
                    if sub > s.last_sub {
                        s.orphans.entry(sub).or_default().push(Incoming::Data { sub, offset, bytes });
                    }
                    return;
                };
                if bytes.is_stale() {
                    return;
                }
                let Some(p) = s.panes.get_mut(&b) else { return };
                if offset != p.offset {
                    // Never guess across a gap: start over from a snapshot.
                    let at = p.offset;
                    s.note(format!("{b}: stream gap at {at} (got {offset}); re-attaching"));
                    self.attach(s, &b, false);
                    return;
                }
                let out = p.filter.push(&bytes);
                if let Some(held) = &mut *p.held.borrow_mut() {
                    held.extend_from_slice(&out);
                } else {
                    p.term.feed(&out);
                }
                if p.held.borrow().as_ref().is_some_and(|h| h.len() > MAX_BEHIND) {
                    feed_held(&p.term, &p.held);
                }
                p.offset += bytes.len() as u64;
                p.fed.1 += bytes.len() as u64;
            }
            Incoming::Event(mut v) => {
                drop_zero_bytes(&mut v);
                self.on_event(s, v)
            }
        }
    }

    /// Keeps an event about a subscription whose attach is not answered yet,
    /// for when it is.
    fn too_early(&self, s: &mut State, sub: u32, v: &Value) -> bool {
        let early = sub > s.last_sub && s.panes.values().any(|p| p.attaching);
        if early {
            s.orphans.entry(sub).or_default().push(Incoming::Event(v.clone()));
        }
        early
    }

    fn on_event(self: &Rc<Win>, s: &mut State, v: Value) {
        if let Some(seq) = v["seq"].as_u64() {
            if let Some(early) = &mut s.early_events {
                early.push(v);
                return;
            }
            if seq <= s.seq {
                return;
            }
            if seq != s.seq + 1 {
                s.note(format!("event gap ({} -> {seq}); bootstrapping again", s.seq));
                self.bootstrap(s);
                return;
            }
            s.seq = seq;
        }
        let first = self.hears_first(s, v["event"] == "terminal.notify");
        let d = &v["data"];
        let block = d["block"].as_str().unwrap_or("").to_string();
        match v["event"].as_str().unwrap_or("") {
            "session.changed" => {
                let view = &d["session"];
                let Some(id) = view["id"].as_str() else { return };
                let newer = s.sessions.get(id).is_none_or(|old| old["revision"].as_u64() <= view["revision"].as_u64());
                if newer {
                    s.sessions.insert(id.into(), view.clone());
                    if s.session.as_deref() == Some(id) {
                        self.sync(s);
                    }
                }
            }
            "session.closed" => {
                let Some(id) = d["session"].as_str() else { return };
                s.sessions.remove(id);
                // Not on to another session: what is typed next was not meant
                // for its shell, or for the agent that waits there.
                if s.session.take_if(|open| open == id).is_some() || self.on_empty_page() {
                    self.sync(s);
                }
            }
            "terminal.title" => {
                if let Some(p) = s.panes.get_mut(&block) {
                    p.info["title"] = d["title"].clone();
                    refresh_pane_header(p, &s.client_id);
                    self.refresh_tabs(s);
                }
            }
            "terminal.notify" => {
                let title = d["title"].as_str().filter(|t| !t.is_empty()).map(String::from);
                let body = d["body"].as_str().filter(|b| !b.is_empty()).map(String::from);
                if first {
                    self.notify(s, &block, Value::Null, title, body);
                }
            }
            "terminal.status" => {
                if let Some(p) = s.panes.get_mut(&block) {
                    p.info["status"] = d["records"].clone();
                    p.info["status_summary"] = d["summary"].clone();
                    refresh_pane_header(p, &s.client_id);
                    self.refresh_tabs(s);
                }
                if let Some(sid) = s.session_of_block(&block)
                    && let Some(i) = s.sessions.get_mut(&sid).and_then(|v| v["blocks"][&block].as_object_mut()) {
                        let had = i.insert("status".into(), d["records"].clone());
                        i.insert("status_summary".into(), d["summary"].clone());
                        // 0.1.3 and older do not number their reports. With
                        // nothing changed, one was said again.
                        let unnumbered = d["records"].as_array().is_some_and(|r| r.iter().any(|r| r["n"].is_null()));
                        if first && unnumbered && had.as_ref() == Some(&d["records"]) {
                            DESKS.with_borrow_mut(|d| d.get_mut(&s.host).map(|d| d.told.remove(&block)));
                        }
                    }
            }
            "terminal.bell" => {
                if s.panes.contains_key(&block) && !self.pane_visible_and_active(s, &block)
                    && let Some(wid) = s.window_of_block(&block)
                        && let Some(p) = s.pages.get(&wid) {
                            p.page.set_needs_attention(true);
                        }
            }
            "terminal.clipboard" => {
                if s.panes.contains_key(&block) {
                    let text = d["text"].as_str().unwrap_or("").to_string();
                    let n = text.chars().count();
                    if self.pane_visible_and_active(s, &block) {
                        self.ui.window.clipboard().set_text(&text);
                        self.toast(s, &format!("{block} copied {n} characters to the clipboard"));
                    } else if !self.in_view_elsewhere(s, &block) {
                        self.ask_to_copy(s, &format!("{block} wants to copy {n} characters"), text);
                    }
                }
            }
            "terminal.exit" => {
                if let Some(p) = s.panes.get_mut(&block) {
                    p.exited = Some(how_it_ended(d));
                    refresh_pane_header(p, &s.client_id);
                }
            }
            "terminal.resized" => {
                let sub = d["sub"].as_u64().unwrap_or(0) as u32;
                if self.too_early(s, sub, &v) {
                    return;
                }
                if let Some(p) = s.subs.get(&sub).and_then(|b| s.panes.get_mut(b)) {
                    p.pty = grid_size(d);
                    p.owner = d["owner"].as_str().map(String::from);
                    refresh_pane_header(p, &s.client_id);
                    // Rows went or came back on the server, not here.
                    p.astray |= p.sized_elsewhere(&s.client_id);
                }
            }
            "terminal.lost" => {
                let sub = d["sub"].as_u64().unwrap_or(0) as u32;
                if self.too_early(s, sub, &v) {
                    return;
                }
                if let Some(b) = s.subs.remove(&sub) {
                    s.note(format!("{b}: viewer fell behind; re-attaching"));
                    self.attach(s, &b, false);
                }
            }
            "input.ack" => {
                let block = d["seq"].as_u64().and_then(|seq| s.unacked.remove(&seq));
                if d["delivered"] == false
                    && let Some(b) = block.filter(|b| s.panes.get(b).is_some_and(|p| p.exited.is_none())) {
                        self.toast(s, &format!("{b} did not take the last input"));
                    }
            }
            // The server checks this too, but another host's may not.
            "client.action" if !s.remote_control => s.note("refused an action: remote control is off".into()),
            "client.action" => {
                let action = d["action"].as_str().unwrap_or("").to_string();
                let args = if d["args"].is_object() { d["args"].clone() } else { json!({}) };
                self.run_action(s, &action, args);
            }
            "terminal.failed" => {
                let why = d["reason"].as_str().unwrap_or("");
                self.toast(s, &format!("{block} was closed after an internal error: {why}"));
            }
            "config.reloaded" => self.load_config(s),
            "server.stopping" => {
                s.stopped = true;
                self.ui.banner.set_title("The server is stopping");
                self.ui.banner.set_revealed(true);
            }
            _ => {}
        }
        if first && matches!(v["event"].as_str(), Some("session.changed" | "session.closed" | "terminal.status")) {
            self.news(s, false);
        }
    }

    /// Whether no other window has looked at the event `s.seq` yet, a program's
    /// `message` or any other.
    fn hears_first(&self, s: &State, message: bool) -> bool {
        DESKS.with_borrow_mut(|d| {
            let desk = d.entry(s.host.clone()).or_default();
            // The last words of a server that is gone, on a slow link.
            if desk.incarnation != s.incarnation {
                return false;
            }
            let known = if message { &mut desk.said } else { &mut desk.seq };
            let first = s.seq > *known;
            *known = s.seq.max(*known);
            first
        })
    }

    /// The same after everything was asked for: what is new since the last
    /// event. Seen for the first time, all of it is old.
    fn catch_up(self: &Rc<Win>, s: &mut State) {
        let (known, old) = DESKS.with_borrow_mut(|d| d.get_mut(&s.host).map_or((0, true), |d| (d.seq, std::mem::take(&mut d.old))));
        if s.seq >= known {
            self.hears_first(s, false);
            self.news(s, old);
        }
    }

    /// Compares what the terminals say of themselves with what they said: one
    /// that is blocked, done or failed is told once. That it is blocked is
    /// taken back when it no longer is.
    fn news(self: &Rc<Win>, s: &mut State, old: bool) {
        let mut now = HashMap::new();
        for (b, i) in s.sessions.values().filter_map(|v| v["blocks"].as_object()).flatten() {
            let state = i["status_summary"].as_str().unwrap_or("").to_string();
            now.insert(b.clone(), (state, i["status"].as_array().cloned().unwrap_or_default()));
        }
        let (news, answered) = DESKS.with_borrow_mut(|d| {
            let desk = d.entry(s.host.clone()).or_default();
            let answered: Vec<_> = desk.shown.iter().filter(|(b, (r, _))| r["state"] == "blocked" && now.get(*b).is_none_or(|x| x.0 != "blocked")).map(|(b, _)| b.clone()).collect();
            let was = std::mem::take(&mut desk.told);
            let mut news = vec![];
            for (b, (state, mut reports)) in now {
                // Said again, or with progress, while the desktop shows it.
                let same = |x: &Value, r: &Value| ["id", "state", "kind", "app", "msg"].iter().all(|k| x[*k] == r[*k]);
                // Whichever helper said it.
                let on_desktop = |r: &Value| desk.shown.get(&b).is_some_and(|(x, _)| ["state", "kind", "app", "msg"].iter().all(|k| x[*k] == r[*k]));
                let known = |r: &Value| old || was.get(&b).is_some_and(|w| w.iter().any(|x| x == r || on_desktop(r) && same(x, r)));
                // The reports behind the state name the agent and say why.
                let new = reports.iter().filter(|r| r["state"] == *state && !known(r)).max_by_key(|r| r["n"].as_u64());
                if let Some(r) = new.filter(|_| matches!(&*state, "blocked" | "error" | "done")) {
                    news.push((b.clone(), r.clone()));
                }
                // One that waits behind a more urgent one is told after it.
                reports.retain(|r| r["state"] == *state || known(r));
                desk.told.insert(b, reports);
            }
            (news, answered)
        });
        for b in answered {
            self.take_back(s, &b);
        }
        for (b, r) in news {
            let text = |k: &str| r[k].as_str().filter(|t| !t.is_empty()).map(String::from);
            let (app, msg) = (text("app"), text("msg"));
            self.notify(s, &b, r, app, msg);
        }
    }

    fn notify(self: &Rc<Win>, s: &mut State, block: &str, report: Value, app: Option<String>, msg: Option<String>) {
        let Some(sid) = s.session_of_block(block) else { return };
        // A click on it goes to the window that shows its session.
        let mut to = (s.session.as_ref() != Some(&sid), self.id);
        let seen = WINDOWS.with_borrow(|ws| {
            ws.iter().filter(|(id, _)| *id != self.id).any(|(id, w)| {
                let Some(o) = w.st.try_borrow().ok().filter(|o| o.host == s.host) else { return false };
                to = to.min((o.session.as_ref() != Some(&sid), *id));
                w.pane_visible_and_active(&o, block)
            })
        });
        if seen || self.pane_visible_and_active(s, block) {
            return;
        }
        let title = app.unwrap_or_else(|| match s.panes.get(block) {
            Some(p) => pane_title(&p.info, block),
            None => pane_title(&s.sessions[&sid]["blocks"][block], block),
        });
        let head = match report["state"].as_str() {
            None => title,
            Some("blocked") => format!("{title} needs your attention"),
            Some("error") => format!("{title} reported an error"),
            _ => format!("{title} is done"),
        };
        let n = gio::Notification::new(&head);
        if let Some(m) = &msg {
            n.set_body(Some(m));
        }
        n.set_default_action_and_target_value("app.focus-block", Some(&format!("{}/{block}/{}", to.1, s.host).to_variant()));
        if let Some(app) = self.ui.window.application() {
            app.send_notification(Some(&format!("hearth-{block}-{}", s.host)), &n);
        }
        let text = format!("{head}{}", msg.map(|m| format!(" | {m}")).unwrap_or_default());
        DESKS.with_borrow_mut(|d| {
            let desk = d.entry(s.host.clone()).or_default();
            desk.sent += 1;
            desk.shown.insert(block.to_string(), (report, text));
        });
    }

    /// Whether the user looks at it in another window.
    fn in_view_elsewhere(&self, s: &State, block: &str) -> bool {
        WINDOWS.with_borrow(|ws| ws.iter().any(|(id, w)| *id != self.id && w.st.try_borrow().is_ok_and(|o| o.host == s.host && w.pane_visible_and_active(&o, block))))
    }

    /// Nobody looks at the program: what is in the clipboard now may be about
    /// to be pasted. Stays until it is answered or another one asks.
    fn ask_to_copy(self: &Rc<Win>, s: &mut State, title: &str, text: String) {
        s.note(title.to_string());
        let toast = adw::Toast::builder().title(title).use_markup(false).button_label("Copy").timeout(0).build();
        let clipboard = self.ui.window.clipboard();
        toast.connect_button_clicked(move |_| clipboard.set_text(&text));
        if let Some(old) = s.copy_toast.replace(toast.clone()) {
            old.dismiss();
        }
        self.ui.toasts.add_toast(toast);
    }

    fn pane_visible_and_active(&self, s: &State, block: &str) -> bool {
        if !self.ui.window.is_active() {
            return false;
        }
        let Some(wid) = s.window_of_block(block) else { return false };
        let selected = self.ui.tab_view.selected_page().map(|p| p.child());
        // Another pane may be zoomed over it.
        s.panes.get(block).is_some_and(|p| p.term.is_mapped()) && s.pages.get(&wid).is_some_and(|p| Some(p.holder.clone().upcast::<gtk::Widget>()) == selected)
    }

    // ------------------------------------------------------------- layout

    fn switch_session(self: &Rc<Win>, s: &mut State, sid: String) {
        if s.session.as_ref() == Some(&sid) && !s.panes.is_empty() {
            return;
        }
        self.clear_view(s);
        s.session = Some(sid.clone());
        s.first_show = true;
        if !s.sessions.contains_key(&sid) {
            // Just created: the view may not have arrived as an event yet.
            self.call(s, "session.view", json!({"session": sid.clone()}), move |w, s, r| {
                if r.as_ref().is_err_and(|e| e.code == "not_found") && s.session.as_ref() == Some(&sid) {
                    // Closed while it was being chosen.
                    s.session = None;
                    w.sync(s);
                } else if let Ok(v) = r {
                    let id = v["id"].as_str().unwrap_or("").to_string();
                    let newer = s.sessions.get(&id).is_none_or(|old| old["revision"].as_u64() <= v["revision"].as_u64());
                    if newer {
                        s.sessions.insert(id, v);
                    }
                    w.sync(s);
                }
            });
        }
        self.sync(s);
    }

    fn switch_host(self: &Rc<Win>, s: &mut State, host: String) {
        self.clear_view(s);
        // That there is no session was said of the host before.
        self.ui.stack.set_visible_child_name("tabs");
        self.leave_desk(s);
        // The other server has terminals with the same ids: nothing meant for
        // this one may reach them.
        s.forget_connection();
        self.forget_typed(s);
        s.config = Value::Null;
        s.stopped = false;
        // It was allowed for the server before, not for this one.
        s.remote_control = false;
        if let Some(a) = self.ui.window.lookup_action("remote-control") {
            a.change_state(&false.to_variant());
        }
        s.session = None;
        s.sessions.clear();
        s.host = host;
        s.incarnation.clear();
        s.created_first = false;
        s.told = None;
        s.retry = FIRST_RETRY;
        s.conn = Conn::Down { next: Some(Instant::now()) };
        // It is about the host before.
        self.ui.banner.set_revealed(false);
        self.wake();
        self.refresh_title(s);
    }

    /// Detaches every terminal and removes all tabs.
    fn clear_view(self: &Rc<Win>, s: &mut State) {
        let subs: Vec<u32> = s.panes.values().filter_map(|p| p.sub.or(p.old_sub)).collect();
        for sub in subs {
            self.call(s, "terminal.detach", json!({"sub": sub}), |_, _, _| {});
        }
        s.panes.clear();
        s.subs.clear();
        self.syncing.set(true);
        for (_, p) in s.pages.drain() {
            self.ui.tab_view.close_page(&p.page);
        }
        self.syncing.set(false);
        self.here.take();
    }

    /// Makes tabs, layouts and panes match the current session view.
    fn sync(self: &Rc<Win>, s: &mut State) {
        let view = s.session.as_ref().and_then(|id| s.sessions.get(id)).cloned();
        let Some(view) = view else {
            self.ui.empty.set_description(Some(if s.sessions.is_empty() {
                "Every session on this host is closed."
            } else {
                "This one is closed. The others are in the session menu."
            }));
            self.here.take();
            self.ui.stack.set_visible_child_name("empty");
            if !self.in_menu() {
                self.give(s);
            }
            self.refresh_title(s);
            return;
        };
        self.ui.stack.set_visible_child_name("tabs");
        // Moving the panes takes the keyboard from the one that has it.
        let ours = self.has_keyboard();
        self.syncing.set(true);
        let mut windows = view["windows"].as_array().cloned().unwrap_or_default();
        let mut wanted: HashSet<String> = HashSet::new();
        // One tab per id: the positions below count on it.
        windows.retain(|w| w["id"].as_str().is_some_and(|id| wanted.insert(id.into())));
        let gone: Vec<String> = s.pages.keys().filter(|k| !wanted.contains(*k)).cloned().collect();
        for k in gone {
            if let Some(p) = s.pages.remove(&k) {
                self.ui.tab_view.close_page(&p.page);
            }
        }
        // Panes: create new ones, update info, drop removed ones.
        let blocks = view["blocks"].as_object().cloned().unwrap_or_default();
        let old: Vec<String> = s.panes.keys().filter(|k| !blocks.contains_key(*k)).cloned().collect();
        for b in old {
            if let Some(p) = s.panes.remove(&b) {
                detach_widget(p.root.upcast_ref());
                if let Some(sub) = p.sub.or(p.old_sub) {
                    s.subs.remove(&sub);
                    self.call(s, "terminal.detach", json!({"sub": sub}), |_, _, _| {});
                }
            }
        }
        for (id, info) in &blocks {
            if !s.panes.contains_key(id) {
                let p = self.make_pane(id, s);
                // Its own: the config may say another by now.
                if let Some(n) = info["history"].as_i64() {
                    p.term.set_scrollback_lines(n);
                }
                s.panes.insert(id.clone(), p);
            }
            let p = s.panes.get_mut(id).unwrap();
            if p.sub.is_none() && !p.attaching {
                // New, or back after a disconnect: attached by the tick once
                // laid out, resuming from what we already hold.
                p.want_attach = true;
                // What is typed until then waits, as in a new pane.
                p.term.set_input_enabled(matches!(s.conn, Conn::Up(..)));
            }
            // Events write into it, which panics on anything but an object.
            p.info = if info.is_object() { info.clone() } else { json!({}) };
            if info["exit"].is_object() {
                p.exited = Some(how_it_ended(&info["exit"]));
            }
            refresh_pane_header(p, &s.client_id);
        }
        for (i, w) in windows.iter().enumerate() {
            let wid = w["id"].as_str().unwrap_or("").to_string();
            if !s.pages.contains_key(&wid) {
                let holder = gtk::Box::new(gtk::Orientation::Vertical, 0);
                holder.set_hexpand(true);
                holder.set_vexpand(true);
                let page = self.ui.tab_view.insert(&holder, i as i32);
                s.pages.insert(wid.clone(), Page { page, holder, key: String::new(), dividers: vec![] });
            }
            let page = &s.pages[&wid].page;
            if self.ui.tab_view.page_position(page) != i as i32 {
                self.ui.tab_view.reorder_page(page, i as i32);
            }
            let key = layout_key(w);
            if s.pages[&wid].key != key {
                self.rebuild_layout(s, &wid, w, key);
            } else {
                let p = &s.pages[&wid];
                for d in &p.dividers {
                    // Under a drag this is where it was a moment ago.
                    if let Some(r) = ratio_at(&w["layout"], &d.path)
                        && !d.moving.get()
                        && (d.ratio.get() - r).abs() > 0.005 {
                            d.ratio.set(r);
                            apply_ratio(&d.paned, r);
                        }
                }
            }
        }
        self.syncing.set(false);
        let first = std::mem::replace(&mut s.first_show, false);
        if first {
            // The tab bar scrolls to the tabs as they come, before it knows
            // its width. Put right when they have opened, 200 ms after the
            // window is drawn.
            let (tabs, drawn) = (self.ui.tab_view.clone(), Cell::new(None));
            self.ui.tab_bar.add_tick_callback(move |bar, clock| {
                let start = drawn.get().unwrap_or(clock.frame_time());
                drawn.set(Some(start));
                if clock.frame_time() - start < 300_000 {
                    return glib::ControlFlow::Continue;
                }
                if let (Some(a), Some(page)) = (tab_scroll(bar.upcast_ref()), tabs.selected_page()) {
                    let (n, i) = (tabs.n_pages(), tabs.page_position(&page));
                    let from_left = if bar.direction() == gtk::TextDirection::Rtl { n - 1 - i } else { i };
                    let width = a.upper() / f64::from(n);
                    a.clamp_page(width * f64::from(from_left), width * f64::from(from_left + 1));
                }
                glib::ControlFlow::Break
            });
        }
        if first
            && let Some(p) = view["active_window"].as_str().and_then(|w| s.pages.get(w)) {
                self.show_page(&p.page);
            }
        self.keep(s, ours || first && !self.in_search() && !self.in_menu());
        self.refresh_tabs(s);
        self.refresh_title(s);
        self.check_sizes_soon();
    }

    fn rebuild_layout(self: &Rc<Win>, s: &mut State, wid: &str, w: &Value, key: String) {
        // Take every pane out of the old tree first, so it can be reparented.
        if let Some(child) = s.pages[wid].holder.first_child() {
            s.pages[wid].holder.remove(&child);
            clear_tree(&child);
        }
        let mut dividers = vec![];
        let node = match w["zoom"].as_str() {
            Some(z) if s.panes.contains_key(z) => json!({"type": "leaf", "block": z}),
            _ => w["layout"].clone(),
        };
        if let Some(widget) = self.build_node(s, wid, &node, String::new(), &mut dividers) {
            s.pages[wid].holder.append(&widget);
        }
        let p = s.pages.get_mut(wid).unwrap();
        p.key = key;
        p.dividers = dividers;
    }

    fn build_node(self: &Rc<Win>, s: &State, wid: &str, node: &Value, path: String, out: &mut Vec<Divider>) -> Option<gtk::Widget> {
        match node["type"].as_str()? {
            "leaf" => {
                let p = s.panes.get(node["block"].as_str()?)?;
                detach_widget(p.root.upcast_ref());
                Some(p.root.clone().upcast())
            }
            _ => {
                let orient = if node["axis"] == "vertical" { gtk::Orientation::Vertical } else { gtk::Orientation::Horizontal };
                let paned = gtk::Paned::new(orient);
                // Left is left for the server, in every language.
                paned.set_direction(gtk::TextDirection::Ltr);
                paned.set_wide_handle(true);
                paned.set_resize_start_child(true);
                paned.set_resize_end_child(true);
                paned.set_shrink_start_child(false);
                paned.set_shrink_end_child(false);
                let a = self.build_node(s, wid, &node["a"], format!("{path}a"), out);
                let b = self.build_node(s, wid, &node["b"], format!("{path}b"), out);
                paned.set_start_child(a.as_ref());
                paned.set_end_child(b.as_ref());
                let ratio = Rc::new(Cell::new(ratio_at(node, "").unwrap_or(0.5)));
                let programmatic = Rc::new(Cell::new(false));
                // Size changes: keep the ratio, not the pixel position.
                let (r, prog) = (ratio.clone(), programmatic.clone());
                let size = Rc::new(Cell::new(0));
                let size2 = size.clone();
                let weak = Rc::downgrade(self);
                paned.connect_max_position_notify(move |p| {
                    size2.set(p.max_position());
                    prog.set(true);
                    apply_ratio(p, r.get());
                    prog.set(false);
                    if let Some(w) = weak.upgrade() {
                        w.check_sizes_soon();
                    }
                });
                // User drags: send the new ratio once the divider settles.
                let (r, prog) = (ratio.clone(), programmatic.clone());
                let timer: Rc<Cell<Option<glib::SourceId>>> = Rc::default();
                let moving = Rc::new(Cell::new(false));
                let moves = moving.clone();
                let weak = Rc::downgrade(self);
                let (wid, p2) = (wid.to_string(), path.clone());
                paned.connect_position_notify(move |p| {
                    if let Some(w) = weak.upgrade() {
                        w.check_sizes_soon();
                    }
                    // A new size moves it too; the ratio is applied again after.
                    let resized = size.get() != p.max_position();
                    if prog.get() || resized || p.max_position() <= 0 || !p.is_mapped() || p.position() == position_at(p, r.get()) {
                        return;
                    }
                    let ratio = p.position() as f64 / room(p) as f64;
                    r.set(ratio);
                    moves.set(true);
                    if let Some(t) = timer.take() {
                        t.remove();
                    }
                    let (weak, wid, path, t2, moves) = (weak.clone(), wid.clone(), p2.clone(), timer.clone(), moves.clone());
                    timer.set(Some(glib::timeout_add_local_once(Duration::from_millis(150), move || {
                        t2.set(None);
                        moves.set(false);
                        if let Some(w) = weak.upgrade() {
                            w.with(move |w, s| w.call_toast(s, "layout.set_ratio", json!({"window": wid, "path": path, "ratio": ratio})));
                        }
                    })));
                });
                let wrap = programmatic.clone();
                wrap.set(true);
                apply_ratio(&paned, ratio.get());
                wrap.set(false);
                out.push(Divider { paned: paned.clone(), path, ratio, moving });
                Some(paned.upcast())
            }
        }
    }

    fn make_pane(self: &Rc<Win>, block: &str, s: &State) -> Pane {
        let term = vte::Terminal::new();
        term.set_hexpand(true);
        term.set_vexpand(true);
        term.set_scrollback_lines(s.history());
        term.set_allow_hyperlink(true);
        // VTE would ask its own PTY which byte this is, and has none.
        term.set_backspace_binding(vte::EraseBinding::AsciiDelete);
        if let Ok(re) = vte::Regex::for_match(PLAIN_LINK, 0x400 | 0x80000) {
            let tag = term.match_add_regex(&re, 0);
            term.match_set_cursor_name(tag, "pointer");
        }
        term.set_font_scale(s.font_scale);
        // What is typed before the pane is attached waits in the outbox.
        term.set_input_enabled(matches!(s.conn, Conn::Up(..)));
        term.set_context_menu_model(Some(&context_menu()));
        s.style(&term);
        let title = gtk::Label::new(Some(block));
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_hexpand(true);
        title.set_xalign(0.0);
        let status = gtk::Label::new(None);
        status.add_css_class("hearth-status");
        let note = gtk::Label::new(None);
        note.add_css_class("dim-label");
        note.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        header.add_css_class("hearth-pane-header");
        header.append(&status);
        header.append(&title);
        header.append(&note);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("hearth-pane");
        root.append(&header);
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_hscrollbar_policy(gtk::PolicyType::Never);
        scroll.set_child(Some(&term));
        root.append(&scroll);

        // VTE stops reading what it was fed when its widget moves in the
        // layout, until more comes. Setting this again makes it go on.
        term.connect_map(|t| t.set_scrollback_lines(t.scrollback_lines()));

        let id = block.to_string();
        let weak = Rc::downgrade(self);
        term.connect_commit(move |_, text, size| {
            let Some(w) = weak.upgrade() else { return };
            let mut bytes = text.as_bytes().to_vec();
            // The text ends at a zero byte, which is what Ctrl+Space sends.
            if bytes.len() < size as usize {
                bytes.push(0);
            }
            // Not a key: a program's reports start with an escape, and are its
            // own, also those of a key that moves the focus. Letters from an
            // input method come later than their key.
            let here = w.here();
            let itself = hearth_core::keys::nobody_typed(&bytes);
            let typed = w.in_key.get() && !itself || (here.as_ref() == Some(&id) && !bytes.starts_with(b"\x1b"));
            if typed && w.awaited.borrow().is_some() {
                w.late.borrow_mut().push_back(Late::Typed(bytes));
                return;
            }
            // Queue first, so keystrokes keep their order even when sending
            // has to wait for the state.
            w.outbox.borrow_mut().push_back((here.filter(|_| typed).unwrap_or(id.clone()), bytes));
            w.with(|w, s| w.flush_input(s));
        });
        if let Some(a) = term.vadjustment() {
            let (id, weak) = (block.to_string(), Rc::downgrade(self));
            a.connect_page_size_notify(move |_| {
                let Some(w) = weak.upgrade() else { return };
                let id = id.clone();
                w.with(move |w, s| {
                    let Some(p) = s.panes.get_mut(&id) else { return };
                    // As a snapshot has it, the server has it too: with a
                    // smaller viewer that owns the size.
                    if p.term.row_count() as u64 == p.pty.1 {
                        return;
                    }
                    p.least = p.least.min(p.term.row_count());
                    if p.least < p.sent_size.1 {
                        w.schedule_resize(s, &id);
                    }
                });
            });
        }
        for sig in ["map", "char-size-changed"] {
            let weak = Rc::downgrade(self);
            term.connect_local(sig, false, move |_| {
                if let Some(w) = weak.upgrade() {
                    w.check_sizes_soon();
                }
                None
            });
        }
        // A click chooses it, with any button.
        let choose = gtk::GestureClick::builder().button(0).propagation_phase(gtk::PropagationPhase::Capture).build();
        let (id, weak) = (block.to_string(), Rc::downgrade(self));
        choose.connect_pressed(move |_, _, _, _| {
            let Some(w) = weak.upgrade() else { return };
            let id = id.clone();
            w.with(move |w, s| w.go(s, &id));
        });
        term.add_controller(choose);
        let held = hold_while_selecting(&term);
        // Files dropped on it are typed as their paths, text is pasted.
        let drop = gtk::DropTarget::new(glib::Type::INVALID, gdk::DragAction::COPY);
        drop.set_types(&[gdk::FileList::static_type(), glib::Type::STRING]);
        // Asked of the controller: a terminal held by its own handler would
        // never be freed.
        let (id, weak) = (block.to_string(), Rc::downgrade(self));
        drop.connect_drop(move |d, value, _, _| {
            let done = d.widget().and_downcast_ref::<vte::Terminal>().is_some_and(|t| dropped(t, value));
            if let Some(w) = weak.upgrade().filter(|_| done) {
                let id = id.clone();
                w.with(move |w, s| w.go(s, &id));
            }
            done
        });
        term.add_controller(drop);
        // Ctrl+click opens links.
        let click = gtk::GestureClick::new();
        // Before the terminal, which keeps clicks for itself: nobody else is
        // told of the button's release.
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        click.connect_pressed(move |g, _, x, y| {
            let Some(t) = g.widget().and_downcast::<vte::Terminal>() else { return };
            if !g.current_event_state().contains(gdk::ModifierType::CONTROL_MASK) {
                return;
            }
            if let Some(uri) = link_at(&t, x, y) {
                g.set_state(gtk::EventSequenceState::Claimed);
                let Some(w) = weak.upgrade() else { return };
                let shown = uri.clone();
                if !w.st.try_borrow().is_ok_and(|s| may_open(&uri, s.host == "local")) {
                    return w.with(move |w, s| w.toast(s, &format!("Not opened: {shown}")));
                }
                if probe_path().is_some() {
                    // Tests must not open a browser.
                    return w.with(move |_, s| s.note(format!("open {uri}")));
                }
                gtk::UriLauncher::new(&uri).launch(t.root().and_downcast_ref::<gtk::Window>(), gio::Cancellable::NONE, |_| {});
            }
        });
        term.add_controller(click);

        Pane {
            root,
            term,
            title,
            status,
            note,
            sub: None,
            old_sub: None,
            attaching: false,
            want_attach: false,
            fed: (0, 0),
            held,
            filter: QueryFilter::new(),
            generation: String::new(),
            offset: 0,
            pty: (0, 0),
            owner: None,
            info: Value::Null,
            exited: None,
            input_unsure: false,
            resize_timer: None,
            sent_size: (0, 0),
            astray: false,
            stale: false,
            rewrapped: false,
            ask_after: None,
            least: i64::MAX,
        }
    }

    /// Subscribes a pane. `resume` asks for the bytes after what we already have.
    fn attach(self: &Rc<Win>, s: &mut State, block: &str, resume: bool) {
        let Some(p) = s.panes.get_mut(block) else { return };
        if let Some(old) = p.sub.take() {
            s.subs.remove(&old);
            p.old_sub = Some(old);
        }
        let mut params = json!({"block": block});
        p.attaching = true;
        p.want_attach = false;
        let was = std::mem::replace(&mut p.sent_size, (0, 0));
        if !resume || p.generation.is_empty() {
            p.least = i64::MAX;
            (p.astray, p.stale, p.rewrapped) = (false, false, false);
        }
        let (cols, rows) = (p.term.column_count(), p.term.row_count());
        if p.term.is_mapped() && cols > 1 && rows > 1 {
            params["cols"] = json!(cols);
            params["rows"] = json!(rows);
            params["cell_w"] = json!(p.term.char_width());
            params["cell_h"] = json!(p.term.char_height());
            p.sent_size = (cols, rows);
        }
        if resume && !p.generation.is_empty() {
            p.rewrapped |= was.0 != 0 && was.0 != cols;
            params["resume"] = json!({"generation": p.generation, "offset": p.offset});
        }
        let id = block.to_string();
        self.call(s, "terminal.attach", params, move |w, s, r| {
            if let Some(p) = s.panes.get_mut(&id) {
                p.attaching = false;
            }
            let v = match r {
                Ok(v) => v,
                Err(e) => {
                    w.flush_input(s);
                    s.note(format!("{id}: attach failed: {}", e.message));
                    return;
                }
            };
            let sub = v["sub"].as_u64().unwrap_or(0) as u32;
            s.last_sub = s.last_sub.max(sub);
            let Some(p) = s.panes.get_mut(&id) else {
                s.orphans.remove(&sub);
                w.call(s, "terminal.detach", json!({"sub": sub}), |_, _, _| {});
                return;
            };
            // An answer to an earlier attach, for a pane that was closed and
            // is back, may have come first: one stream is enough.
            let twice = p.sub.replace(sub).filter(|x| *x != sub);
            let old = p.old_sub.take();
            p.generation = v["generation"].as_str().unwrap_or("").into();
            if v["mode"] == "resume" {
                p.offset = v["offset"].as_u64().unwrap_or(p.offset);
                // Made with other rows, maybe: looked at with the next key.
                p.rewrapped |= v["total"] != v["offset"];
            }
            p.pty = grid_size(&v);
            p.owner = v["owner"].as_str().map(String::from);
            p.astray |= p.sized_elsewhere(&s.client_id);
            p.term.set_input_enabled(true);
            s.subs.insert(sub, id.clone());
            if let Some(x) = twice {
                s.subs.remove(&x);
                w.call(s, "terminal.detach", json!({"sub": x}), |_, _, _| {});
            }
            for m in s.orphans.remove(&sub).unwrap_or_default() {
                w.on_incoming(s, m);
            }
            w.flush_input(s);
            if let Some(p) = s.panes.get_mut(&id) {
                refresh_pane_header(p, &s.client_id);
            }
            if let Some(old) = old {
                w.call(s, "terminal.detach", json!({"sub": old}), |_, _, _| {});
            }
        });
    }

    /// The pane that has the keyboard, or gets it back.
    pub fn here(&self) -> Option<String> {
        self.here.borrow().clone()
    }

    /// The user goes to a pane.
    fn go(self: &Rc<Win>, s: &mut State, block: &str) {
        let Some(wid) = s.window_of_block(block).filter(|_| s.panes.contains_key(block)) else { return };
        if let Some(p) = s.pages.get(&wid) {
            self.show_page(&p.page);
        }
        // Not hidden by a zoomed one.
        if let Some(z) = s.window_view(&wid).and_then(|w| w["zoom"].as_str().map(String::from)).filter(|z| z != block) {
            self.call(s, "block.zoom", json!({"block": z, "zoom": false}), |_, _, _| {});
        }
        self.set_here(s, Some(block.to_string()));
        self.give(s);
    }

    /// The panes or the tab shown have changed: to the pane that was waited
    /// for, or the same one when it is still in sight, or the one the server
    /// has the focus on. The keyboard only moves if it is `ours` to move.
    fn keep(self: &Rc<Win>, s: &mut State, ours: bool) {
        let came = self.awaited.borrow().as_ref().and_then(|a| a.pane.clone()).filter(|b| s.panes.contains_key(b));
        if let Some(b) = came {
            self.awaited.take();
            self.go(s, &b);
            return self.type_late(s);
        }
        let shown = self.focused_window(s);
        let stays = self.here().filter(|b| s.panes.contains_key(b) && s.window_of_block(b) == shown);
        // One that is zoomed hides the others.
        let zoom = shown.as_ref().and_then(|w| s.window_view(w)?["zoom"].as_str().map(String::from));
        self.set_here(s, zoom.or(stays).or_else(|| s.window_view(&shown?)?["focus"].as_str().map(String::from)));
        if ours {
            self.give(s);
        }
    }

    fn set_here(self: &Rc<Win>, s: &mut State, block: Option<String>) {
        let was = self.here.replace(block.clone());
        if was != block {
            for (b, p) in &s.panes {
                if Some(b) == block.as_ref() { p.root.add_css_class("focused") } else { p.root.remove_css_class("focused") }
            }
            self.tell_here(s);
            self.refresh_tabs(s);
            self.refresh_title(s);
        }
        self.seen(s);
    }

    fn tell_here(self: &Rc<Win>, s: &mut State) {
        // Until it answers: it may hear of this and the link die before it says so.
        s.told = None;
        if let Some(b) = self.here() {
            self.call(s, "block.focus", json!({"block": b}), |_, s, r| {
                if r.is_ok() {
                    s.told = Some(b);
                }
            });
        }
    }

    /// Moves the keyboard to the pane it belongs to. A dialog keeps it.
    /// Without a pane yet nobody gets it: a button would be pressed by what is
    /// typed. That of the page without sessions may, when there is none left.
    pub fn give(&self, s: &State) {
        if self.ui.window.visible_dialog().is_some() {
            return;
        }
        if let Some(p) = self.here().and_then(|b| s.panes.get(&b)) {
            p.term.grab_focus();
        } else if !self.on_empty_page() || !s.sessions.is_empty() {
            gtk::prelude::GtkWindowExt::set_focus(&self.ui.window, gtk::Widget::NONE);
        }
    }

    /// Whether the keyboard is with the panes, or nowhere. A menu keeps it.
    fn has_keyboard(&self) -> bool {
        gtk::prelude::GtkWindowExt::focus(&self.ui.window).is_none_or(|f| f.is_ancestor(&self.ui.tab_view)) && !self.in_menu()
    }

    fn in_menu(&self) -> bool {
        gtk::prelude::GtkWindowExt::focus(&self.ui.window).is_some_and(|f| f.ancestor(gtk::Popover::static_type()).is_some())
    }

    fn show_page(&self, page: &adw::TabPage) {
        let was = self.syncing.replace(true);
        self.ui.tab_view.set_selected_page(page);
        self.syncing.set(was);
    }

    /// Holds what is typed until `pane_ready` is called with the number
    /// returned. Only what is typed into a pane: when a new one is sure to come,
    /// `give` it the keyboard, which may be in the find bar.
    fn await_pane(&self) -> u64 {
        let n = self.awaits.get() + 1;
        self.awaits.set(n);
        *self.awaited.borrow_mut() = Some(Awaited { n, pane: None });
        n
    }

    /// The pane number `n` waited for, or none if there is none.
    fn pane_ready(self: &Rc<Win>, s: &mut State, n: u64, pane: Option<String>) {
        match self.awaited.borrow_mut().as_mut() {
            Some(a) if a.n == n => a.pane = pane.clone(),
            _ => return,
        }
        if pane.is_some() {
            self.keep(s, false);
            // It shows with the next event, unless it is gone by now.
            self.give_up_soon(n);
        } else {
            self.awaited.take();
            self.type_late(s);
        }
    }

    fn give_up_soon(self: &Rc<Win>, n: u64) {
        let w = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_secs(1), move || {
            if let Some(w) = w.upgrade() {
                w.with(move |w, s| w.pane_ready(s, n, None));
            }
        });
    }

    /// What was typed and pressed while a pane was waited for, in order.
    fn type_late(self: &Rc<Win>, s: &mut State) {
        while self.awaited.borrow().is_none() {
            let Some(next) = self.late.borrow_mut().pop_front() else { return };
            match next {
                Late::Typed(bytes) => {
                    if let Some(b) = self.here() {
                        self.outbox.borrow_mut().push_back((b, bytes));
                        self.flush_input(s);
                    }
                }
                Late::Action(a, args) => self.run_action(s, &a, args),
                Late::Tab(c) => {
                    if let Some(page) = self.tab_for(&c) {
                        self.show_page(&page);
                        self.keep(s, true);
                    } else if let Some(b) = self.here().filter(|_| self.ui.tab_view.n_pages() < 2) {
                        // With a single tab it is the program's.
                        let bytes = if c.key != "tab" { format!("\x1b{}", c.key) } else if c.shift { "\x1b[Z".into() } else { "\t".into() };
                        self.outbox.borrow_mut().push_back((b, bytes.into_bytes()));
                        self.flush_input(s);
                    }
                }
            }
        }
    }

    /// Nothing typed for one connection may reach another.
    fn forget_typed(self: &Rc<Win>, s: &mut State) {
        let waited = self.outbox.take().into_iter().any(|(_, b)| !hearth_core::keys::nobody_typed(&b));
        let late = self.late.take();
        self.awaited.take();
        if waited || !late.is_empty() {
            self.toast(s, "What you typed last was not sent");
        }
    }

    fn flush_input(self: &Rc<Win>, s: &mut State) {
        let queued = self.outbox.take();
        for (block, bytes) in queued {
            let waits = s.panes.get(&block).is_some_and(|p| p.sub.or(p.old_sub).is_none() && (p.want_attach || p.attaching));
            if waits && bytes.len() > 1 && bytes.contains(&b'\r') {
                // Lines pasted. Whether the program wants to be told that they
                // are, is not known yet: a shell would run them.
                self.toast(s, "Not pasted: the terminal was still opening");
            } else if waits {
                self.outbox.borrow_mut().push_back((block, bytes));
            } else {
                self.send_input(s, &block, &bytes);
            }
        }
    }

    /// VTE and the server do not wrap everything alike when the width changes
    /// (a tab at the edge is one). Then a program that asks where the cursor is
    /// would draw in another row than it is in here. Asks the server once, at
    /// the first key after the change, and draws the screen again if so.
    fn check_rows(self: &Rc<Win>, s: &mut State, block: &str) {
        let Some(p) = s.panes.get_mut(block) else { return };
        if !p.rewrapped || p.held.borrow().is_some() || p.sub.is_none() || !p.at_pty_size() || p.ask_after.is_some_and(|t| Instant::now() < t) {
            return;
        }
        // Scrolled up, the text in sight is not the screen. At the next key.
        if p.term.vadjustment().is_some_and(|a| a.value() + a.page_size() < a.upper()) {
            return;
        }
        p.ask_after = Some(Instant::now() + Duration::from_millis(200));
        let (id, at, here) = (block.to_string(), p.offset, p.cursor_rows());
        self.call(s, "terminal.capture", json!({"block": block}), move |_, s, r| {
            let (Ok(v), Some(p)) = (r, s.panes.get_mut(&id)) else { return };
            // A full-screen program hides the rows that matter, and while a
            // program prints they are no longer the same: at a later key.
            if p.rewrapped && v["alternate_screen"] == false && v["offset"] == at && p.at_pty_size() && grid_size(&v) == p.pty {
                p.rewrapped = false;
                p.stale |= v["cursor"][0].as_i64().is_some_and(|row| !here.contains(&row));
            }
        });
    }

    fn send_input(self: &Rc<Win>, s: &mut State, block: &str, bytes: &[u8]) {
        let typed = !hearth_core::keys::nobody_typed(bytes);
        if typed {
            self.check_rows(s, block);
        }
        let Conn::Up(c, _) = &s.conn else { return };
        let Some(p) = s.panes.get_mut(block) else { return };
        let Some(sub) = p.sub.or(p.old_sub) else { return };
        if typed {
            p.takes_size(&s.client_id);
        }
        s.input_seq += 1;
        // Also when the link ends while it is sent: that is as lost.
        if typed {
            s.unacked.insert(s.input_seq, block.to_string());
        }
        let _ = c.send_input(sub, s.input_seq, bytes);
        if typed && p.input_unsure {
            p.input_unsure = false;
            refresh_pane_header(p, &s.client_id);
        }
    }

    fn schedule_resize(self: &Rc<Win>, s: &mut State, block: &str) {
        let Some(p) = s.panes.get_mut(block) else { return };
        if p.resize_timer.is_some() || p.sub.is_none() {
            return;
        }
        let weak = Rc::downgrade(self);
        let id = block.to_string();
        p.resize_timer = Some(glib::timeout_add_local_once(Duration::from_millis(40), move || {
            let Some(w) = weak.upgrade() else { return };
            w.with(move |w, s| {
                let Some(p) = s.panes.get_mut(&id) else { return };
                p.resize_timer = None;
                let (Some(sub), cols, rows) = (p.sub, p.term.column_count(), p.term.row_count()) else { return };
                if cols < 2 || rows < 2 || !p.term.is_mapped() {
                    return;
                }
                let least = std::mem::replace(&mut p.least, i64::MAX).max(1);
                let cut = least < rows.min(p.sent_size.1);
                if cut && p.sent_size == (cols, rows) && no_scrollback(&p.term) {
                    return w.attach(s, &id, false);
                }
                p.rewrapped |= cols != p.sent_size.0;
                let mut params = json!({"sub": sub, "cols": cols, "rows": rows, "cell_w": p.term.char_width(), "cell_h": p.term.char_height()});
                p.sent_size = (cols, rows);
                let rewrapped = p.rewrapped;
                if cut {
                    params["rows"] = json!(least);
                    w.call(s, "terminal.resize", params.clone(), |_, _, _| {});
                    params["rows"] = json!(rows);
                }
                w.call(s, "terminal.resize", params, |_, _, _| {});
                // Rows of a full-screen program that wrapped on the way stay one
                // line for VTE, also when painted anew. Draws the screen again
                // once the program had time to follow. Not from a far host: the
                // history behind it comes along.
                if rewrapped && s.host == "local" {
                    let weak = Rc::downgrade(w);
                    glib::timeout_add_local_once(Duration::from_millis(400), move || {
                        let Some(w) = weak.upgrade() else { return };
                        w.with(move |w, s| {
                            let Some(p) = s.panes.get_mut(&id) else { return };
                            p.stale |= p.rewrapped && p.sent_size == (cols, rows) && no_scrollback(&p.term);
                            w.wake();
                        });
                    });
                }
            });
        }));
    }

    /// The user looks at the selected tab: nothing there needs attention.
    fn seen(&self, s: &mut State) {
        if !self.ui.window.is_active() {
            return;
        }
        let mut shown = vec![];
        let wid = self.focused_window(s);
        if let Some(p) = wid.as_ref().and_then(|w| s.pages.get(w)) {
            p.page.set_needs_attention(false);
        }
        if let Some(w) = wid.and_then(|w| s.window_view(&w)) {
            match w["zoom"].as_str() {
                Some(z) => shown.push(z.to_string()),
                None => leaves(&w["layout"], &mut shown),
            }
        }
        for b in shown {
            self.take_back(s, &b);
        }
    }

    /// The notification about a terminal has done its work.
    fn take_back(&self, s: &State, block: &str) {
        let was = DESKS.with_borrow_mut(|d| d.get_mut(&s.host)?.shown.remove(block));
        if let Some(app) = self.ui.window.application().filter(|_| was.is_some()) {
            app.withdraw_notification(&format!("hearth-{block}-{}", s.host));
        }
    }

    /// The last window on a host forgets it: what happens there meanwhile is
    /// old when one comes back.
    fn leave_desk(&self, s: &State) {
        let others = WINDOWS.with_borrow(|ws| ws.iter().any(|(id, w)| *id != self.id && w.st.try_borrow().is_ok_and(|o| o.host == s.host)));
        if !others {
            // Nobody would hear when they are out of date.
            let shown = DESKS.with_borrow(|d| d.get(&s.host).map_or(vec![], |d| d.shown.keys().cloned().collect()));
            for b in shown {
                self.take_back(s, &b);
            }
            DESKS.with_borrow_mut(|d| d.remove(&s.host));
        }
    }

    fn refresh_tabs(&self, s: &State) {
        for (wid, page) in &s.pages {
            let Some(w) = s.window_view(wid) else { continue };
            let mut ids = vec![];
            leaves(&w["layout"], &mut ids);
            // The pane worked in, which need not be the one the server has the
            // focus on, as after `hearth split` typed there.
            let here = self.here().filter(|b| ids.contains(b));
            let focus = here.as_deref().or(w["focus"].as_str()).unwrap_or("");
            let name = w["name"].as_str().unwrap_or("");
            let title = if name.is_empty() {
                s.panes.get(focus).map(|p| pane_title(&p.info, focus)).unwrap_or_else(|| wid.clone())
            } else {
                name.to_string()
            };
            page.page.set_title(&title);
            let rank = |x: &str| match x {
                "blocked" => 5,
                "error" => 4,
                "working" => 3,
                "done" => 2,
                _ => 0,
            };
            let summary = ids
                .iter()
                .filter_map(|b| s.panes.get(b).and_then(|p| p.info["status_summary"].as_str()))
                .max_by_key(|x| rank(x))
                .unwrap_or("");
            page.page.set_loading(summary == "working");
            let icon = match summary {
                "blocked" => Some("dialog-warning-symbolic"),
                "error" => Some("dialog-error-symbolic"),
                "done" => Some("object-select-symbolic"),
                _ => None,
            };
            page.page.set_indicator_icon(icon.map(gio::ThemedIcon::new).as_ref());
            page.page.set_indicator_tooltip(summary);
        }
    }

    pub fn refresh_title(&self, s: &mut State) {
        let name = s.session.as_ref().and_then(|id| s.sessions.get(id)).and_then(|v| v["name"].as_str()).unwrap_or("Hearth");
        self.ui.title.set_title(name);
        self.ui.session_name.set_text(name);
        let mut sub = vec![s.host.clone()];
        match &s.conn {
            Conn::Up(..) => {}
            Conn::Connecting(..) => sub.push("connecting…".into()),
            Conn::Down { .. } => sub.push("disconnected".into()),
            Conn::Closed => {}
        }
        if let Some(k) = s.keymap.describe() {
            sub.push(k);
        }
        self.ui.title.set_subtitle(&sub.join(" · "));
    }

    fn fill_session_list(self: &Rc<Win>, s: &mut State) {
        let list = &self.ui.session_list;
        while let Some(c) = list.first_child() {
            list.remove(&c);
        }
        let row = |name: &str, label: &str, sub: &str| {
            let r = adw::ActionRow::builder().title(label).subtitle(sub).use_markup(false).activatable(true).build();
            r.set_widget_name(name);
            list.append(&r);
            r
        };
        for (id, v) in s.sessions() {
            let n = v["windows"].as_array().map_or(0, |w| w.len());
            let current = s.session.as_deref() == Some(id.as_str());
            let mark = if current { " (current)" } else { "" };
            let r = row(&format!("session:{id}"), &format!("{}{mark}", v["name"].as_str().unwrap_or(id)), &format!("{id} · {n} tab(s)"));
            if current {
                r.add_css_class("current");
            }
        }
        row("new-session", "New session", &format!("on {}", s.host));
        let local = ("local".to_string(), "This computer".to_string());
        for (addr, name) in std::iter::once(local).chain(s.hosts.iter().cloned()) {
            if addr != s.host {
                row(&format!("host:{addr}"), &format!("Connect to {name}"), &addr);
            }
        }
    }

    fn confirm_close_window(self: &Rc<Win>, s: &mut State, wid: String) {
        let n = s.window_view(&wid).map(|w| {
            let mut v = vec![];
            leaves(&w["layout"], &mut v);
            v.len()
        });
        let body = format!("The programs in its {} pane(s) will be terminated.", n.unwrap_or(1));
        self.confirm("Close this tab?", &body, "Close Tab", move |w, s| w.call_toast(s, "window.close", json!({"window": wid})));
    }

    /// Asks before something that ends programs.
    fn confirm(self: &Rc<Win>, heading: &str, body: &str, button: &str, then: impl FnOnce(&Rc<Win>, &mut State) + 'static) {
        let d = adw::AlertDialog::new(Some(heading), Some(body));
        d.add_responses(&[("cancel", "Cancel"), ("close", button)]);
        d.set_response_appearance("close", adw::ResponseAppearance::Destructive);
        d.set_default_response(Some("cancel"));
        // Escape would answer "close" by itself, which is our button here.
        d.set_close_response("cancel");
        let weak = Rc::downgrade(self);
        let then = Cell::new(Some(then));
        d.connect_response(None, move |_, r| {
            if r != "close" {
                return;
            }
            if let (Some(w), Some(then)) = (weak.upgrade(), then.take()) {
                w.with(then);
            }
        });
        d.present(Some(&self.ui.window));
    }

    // ------------------------------------------------------------ actions

    fn on_empty_page(&self) -> bool {
        self.ui.stack.visible_child_name().is_some_and(|n| n == "empty")
    }

    fn focused_window(&self, s: &State) -> Option<String> {
        // Behind the page without sessions is still the tab that ended.
        if self.on_empty_page() {
            return None;
        }
        let page = self.ui.tab_view.selected_page()?.child();
        s.window_of_holder(&page)
    }

    /// Calls `method`, which starts a terminal, for the directory `block` is
    /// in. The server is asked first: a shell changes directory without notice.
    fn call_in_dir_of<F: FnOnce(&Rc<Win>, &mut State, Result<Value, ApiError>) + 'static>(self: &Rc<Win>, s: &mut State, block: Option<String>, method: &'static str, mut params: Value, cb: F) {
        if s.host == "local" {
            params["env"] = hearth_core::paths::session_env();
        }
        let Some(b) = block else { return self.call(s, method, params, cb) };
        let known = s.panes.get(&b).and_then(|p| dir_of(&p.info));
        self.call(s, "block.info", json!({"block": b}), move |w, s, r| {
            if let Some(d) = r.ok().and_then(|i| dir_of(&i)).or(known) {
                params["cwd"] = json!(d);
            }
            w.call(s, method, params, cb);
        });
    }

    pub fn run_action(self: &Rc<Win>, s: &mut State, name: &str, args: Value) {
        let block = self.here();
        let window = self.focused_window(s);
        match name {
            "new-tab" => {
                let Some(sid) = s.session.clone() else { return self.run_action(s, "new-session", args) };
                let n = self.await_pane();
                self.give(s);
                self.call_in_dir_of(s, block, "window.create", json!({"session": sid}), move |w, s, r| {
                    if let Err(e) = &r {
                        w.toast(s, &format!("new tab: {}", e.message));
                    }
                    w.pane_ready(s, n, r.ok().and_then(|i| i["block"].as_str().map(String::from)));
                });
            }
            "new-session" => {
                let n = self.await_pane();
                self.give(s);
                self.call_in_dir_of(s, block, "session.create", json!({}), move |w, s, r| {
                    match &r {
                        Ok(ids) => {
                            if let Some(sid) = ids["session"].as_str() {
                                w.switch_session(s, sid.into());
                            }
                        }
                        Err(e) => w.toast(s, &format!("new session: {}", e.message)),
                    }
                    w.pane_ready(s, n, r.ok().and_then(|i| i["block"].as_str().map(String::from)));
                });
            }
            "new-window" => {
                if let Some(app) = self.ui.window.application().and_downcast::<adw::Application>() {
                    let host = s.host.clone();
                    let rc = s.remote_control;
                    let config = s.local.clone();
                    glib::idle_add_local_once(move || {
                        // The window is not connected yet: it creates the session on bootstrap.
                        Win::new(&app, Options { host, session: None, remote_control: rc, new_session: true, config });
                    });
                }
            }
            "split-right" | "split-left" | "split-up" | "split-down" => {
                let Some(b) = block else { return };
                let dir = &name["split-".len()..];
                let n = self.await_pane();
                self.give(s);
                self.call_in_dir_of(s, Some(b.clone()), "block.split", json!({"block": b, "direction": dir}), move |w, s, r| {
                    if let Err(e) = &r {
                        w.toast(s, &format!("split: {}", e.message));
                    }
                    w.pane_ready(s, n, r.ok().and_then(|i| i["block"].as_str().map(String::from)));
                });
            }
            "close-pane" => {
                let Some(b) = block else { return };
                // Asked now: programs start and end without notice.
                self.call(s, "block.info", json!({"block": b}), move |w, s, r| {
                    let close = move |w: &Rc<Win>, s: &mut State| w.call_toast(s, "block.close", json!({"block": b}));
                    match r.ok().as_ref().and_then(running) {
                        Some(name) => w.confirm("Close this pane?", &format!("“{name}” is still running and will be terminated."), "Close Pane", close),
                        None => close(w, s),
                    }
                });
            }
            "close-tab" => {
                if let Some(wid) = window {
                    self.confirm_close_window(s, wid);
                }
            }
            "focus-left" | "focus-right" | "focus-up" | "focus-down" => {
                let Some(b) = block else { return };
                let dir = &name["focus-".len()..];
                let n = self.await_pane();
                // The keyboard stays, in the find bar say, until there is one.
                let again = name.to_string();
                self.call(s, "block.focus", json!({"block": b, "direction": dir}), move |w, s, r| {
                    if r.is_err() {
                        // There is none: not for a key held down either.
                        while w.late.borrow_mut().pop_front_if(|l| matches!(l, Late::Action(a, _) if *a == again)).is_some() {}
                    }
                    w.pane_ready(s, n, r.ok().and_then(|i| i["block"].as_str().map(String::from)));
                });
            }
            "grow-left" | "grow-right" | "grow-up" | "grow-down" => {
                if let Some(b) = block {
                    let dir = &name["grow-".len()..];
                    self.call_toast(s, "block.resize", json!({"block": b, "direction": dir}));
                }
            }
            "zoom" => {
                if let Some(b) = block {
                    self.give(s);
                    self.call_toast(s, "block.zoom", json!({"block": b}));
                }
            }
            "balance" => {
                if let Some(wid) = window {
                    self.call_toast(s, "layout.balance", json!({"window": wid}));
                }
            }
            "take-size" => {
                if let Some(b) = block {
                    if let Some(p) = s.panes.get_mut(&b) {
                        p.takes_size(&s.client_id);
                    }
                    self.call_toast(s, "block.own", json!({"block": b, "mode": "take"}));
                }
            }
            "next-tab" => {
                let was = self.syncing.replace(true);
                self.ui.tab_view.select_next_page();
                self.syncing.set(was);
                self.keep(s, true);
            }
            "prev-tab" => {
                let was = self.syncing.replace(true);
                self.ui.tab_view.select_previous_page();
                self.syncing.set(was);
                self.keep(s, true);
            }
            "rename-tab" => {
                let Some(wid) = window else { return };
                let current = s.window_view(&wid).and_then(|w| w["name"].as_str().map(String::from)).unwrap_or_default();
                match args["name"].as_str() {
                    Some(n) => self.call_toast(s, "window.rename", json!({"window": wid, "name": n})),
                    None => palette::prompt(self, "Rename Tab", &current, move |w, s, n| w.call_toast(s, "window.rename", json!({"window": wid, "name": n}))),
                }
            }
            "rename-session" => {
                let Some(sid) = s.session.clone() else { return };
                let current = s.sessions.get(&sid).and_then(|v| v["name"].as_str().map(String::from)).unwrap_or_default();
                match args["name"].as_str() {
                    Some(n) => self.call_toast(s, "session.rename", json!({"session": sid, "name": n})),
                    None => palette::prompt(self, "Rename Session", &current, move |w, s, n| w.call_toast(s, "session.rename", json!({"session": sid, "name": n}))),
                }
            }
            // In the find bar these are about its text. Copy with nothing
            // selected there takes the match.
            "paste" if self.in_search() => {
                let e = self.ui.search_entry.clone();
                self.ui.window.clipboard().read_text_async(gio::Cancellable::NONE, move |r| {
                    let Ok(Some(text)) = r else { return };
                    e.delete_selection();
                    let mut at = e.position();
                    e.insert_text(text.lines().next().unwrap_or(""), &mut at);
                    e.set_position(at);
                });
            }
            "select-all" if self.in_search() => self.ui.search_entry.select_region(0, -1),
            "copy" if self.in_search() && self.ui.search_entry.selection_bounds().is_some() => {
                let (e, (from, to)) = (&self.ui.search_entry, self.ui.search_entry.selection_bounds().unwrap());
                self.ui.window.clipboard().set_text(&e.chars(from, to));
            }
            "copy" => {
                // With nothing selected VTE would empty the clipboard.
                if let Some(p) = block.and_then(|b| s.panes.get(&b)).filter(|p| p.term.has_selection()) {
                    p.term.copy_clipboard_format(vte::Format::Text);
                }
            }
            "paste" => {
                let Some(b) = block.filter(|b| s.panes.contains_key(b)) else { return };
                let term = s.panes[&b].term.clone();
                // What is typed next waits for the clipboard, which may never
                // answer.
                let (n, w) = (self.await_pane(), Rc::downgrade(self));
                self.give_up_soon(n);
                self.ui.window.clipboard().read_text_async(gio::Cancellable::NONE, move |r| {
                    let Some(w) = w.upgrade() else { return };
                    let text = r.ok().flatten().unwrap_or_default();
                    w.with(move |w, s| {
                        // Too late when another pane is waited for, or the
                        // window shows another host.
                        w.awaited.borrow_mut().take_if(|a| a.n == n);
                        if w.awaited.borrow().is_none() && !text.is_empty() && s.panes.get(&b).is_some_and(|p| p.term == term) {
                            term.paste_text(&text);
                        }
                        w.type_late(s);
                    });
                });
            }
            "select-all" => {
                if let Some(p) = block.and_then(|b| s.panes.get(&b)) {
                    p.term.select_all();
                }
            }
            // Nothing to find on the page without sessions.
            "find" if self.on_empty_page() => {}
            "find" => {
                self.ui.search.set_search_mode(true);
                if let Some(q) = args["text"].as_str() {
                    self.ui.search_entry.set_text(q);
                }
                self.ui.search_entry.grab_focus();
            }
            "font-bigger" | "font-smaller" | "font-reset" => {
                s.font_scale = match name {
                    "font-bigger" => (s.font_scale * 1.1).min(4.0),
                    "font-smaller" => (s.font_scale / 1.1).max(0.3),
                    _ => 1.0,
                };
                for p in s.panes.values() {
                    p.term.set_font_scale(s.font_scale);
                    // VTE does not ask for it in a pane hidden by a zoomed one.
                    p.term.queue_resize();
                }
            }
            "command-palette" => palette::open(self, s, args["query"].as_str().unwrap_or(""), false),
            "switch-session" => palette::open(self, s, "", true),
            "switch-session-to" => {
                let sid = args["session"].as_str().and_then(|w| s.resolve_session(w));
                match sid {
                    Some(sid) => self.switch_session(s, sid),
                    None => self.toast(s, "no such session"),
                }
            }
            "reload-config" => {
                // The keys and looks are this computer's.
                if s.host != "local" {
                    self.ask_local_config("config.reload");
                }
                self.call(s, "config.reload", json!({}), |w, s, r| match r {
                    Ok(v) if v["ok"] == true => match v["diagnostics"][0].as_str() {
                        Some(d) => w.toast(s, &format!("Configuration reloaded, but: {d}")),
                        None => w.toast(s, "Configuration reloaded"),
                    },
                    Ok(v) => w.toast(s, &format!("config: {} (previous configuration kept)", v["error"].as_str().unwrap_or("load failed"))),
                    Err(e) => w.toast(s, &format!("config: {}", e.message)),
                });
            }
            "enter-mode" => {
                let m = args["mode"].as_str().unwrap_or("");
                if !s.keymap.enter_mode(m) {
                    self.toast(s, &format!("no mode named '{m}'"));
                }
                self.refresh_title(s);
            }
            "exit-mode" => {
                s.keymap.mode = None;
                s.keymap.pending.clear();
                self.refresh_title(s);
            }
            "send-text" => {
                if let Some(b) = block {
                    if let Some(p) = s.panes.get_mut(&b) {
                        // The server types it, which does not take the size.
                        p.stale |= p.astray && p.at_pty_size();
                        // Nor does it take the view to the end, as a key does.
                        if let Some(a) = p.term.vadjustment() {
                            a.set_value(a.upper() - a.page_size());
                        }
                    }
                    self.check_rows(s, &b);
                    self.call_toast(s, "terminal.send_text", json!({"block": b, "text": args["text"].as_str().unwrap_or(""), "paste": args["paste"].as_bool().unwrap_or(false)}));
                }
            }
            "send-keys" => {
                if let Some(b) = block {
                    if let Some(p) = s.panes.get_mut(&b) {
                        // The server types it, which does not take the size.
                        p.stale |= p.astray && p.at_pty_size();
                        // Nor does it take the view to the end, as a key does.
                        if let Some(a) = p.term.vadjustment() {
                            a.set_value(a.upper() - a.page_size());
                        }
                    }
                    self.check_rows(s, &b);
                    self.call_toast(s, "terminal.send_keys", json!({"block": b, "keys": args["keys"].clone()}));
                }
            }
            "reconnect" => {
                // Not a second login, and a second question for the password,
                // with each click: time to type one. A try that only looks
                // whether a server is there is no login.
                if matches!(&s.conn, Conn::Connecting(at, _) if !s.stopped && at.elapsed() < Duration::from_secs(20)) {
                    return;
                }
                // Meant for the try that has just got in.
                if matches!(s.conn, Conn::Up(..)) && s.up_since.elapsed() < Duration::from_secs(2) {
                    return;
                }
                s.stopped = false;
                // A dead link may look alive for long, and a try may hang.
                if let Conn::Up(..) = s.conn {
                    self.connection_lost(s, "asked to connect again".into());
                }
                if !matches!(s.conn, Conn::Closed) {
                    s.conn = Conn::Down { next: Some(Instant::now()) };
                    self.wake();
                }
            }
            "toggle-remote-control" => {
                s.remote_control = !s.remote_control;
                let on = s.remote_control;
                if let Some(a) = self.ui.window.lookup_action("remote-control") {
                    a.change_state(&on.to_variant());
                }
                self.call_toast(s, "client.set", json!({"remote_control": on}));
                self.toast(s, if on { "Remote control enabled for this window" } else { "Remote control disabled" });
            }
            "probe" if probe_path().is_some() => {
                s.probe_nonce = args["nonce"].clone();
                self.write_probe(s);
            }
            "test-copy-toast" if probe_path().is_some() => {
                if let Some(t) = &s.copy_toast {
                    t.emit_by_name::<()>("button-clicked", &[]);
                }
            }
            "test-clipboard" if probe_path().is_some() => {
                let w = self.clone();
                self.ui.window.clipboard().read_text_async(gio::Cancellable::NONE, move |r| {
                    let text = r.ok().flatten().map(|t| t.to_string()).unwrap_or_default();
                    w.with(move |_, s| s.note(format!("clipboard={text}")));
                });
            }
            "test-type" if probe_path().is_some() => {
                if let Some(p) = block.and_then(|b| s.panes.get(&b)) {
                    // Through VTE, exactly like a keystroke: emits `commit`.
                    let (term, text) = (p.term.clone(), args["text"].as_str().unwrap_or("").to_string());
                    let delay = Duration::from_millis(args["delay_ms"].as_u64().unwrap_or(0));
                    glib::timeout_add_local_once(delay, move || term.feed_child(text.as_bytes()));
                }
            }
            "test-key" if probe_path().is_some() => {
                let keys = args["keys"].as_str().unwrap_or("").to_string();
                let w = self.clone();
                glib::idle_add_local_once(move || {
                    for c in hearth_core::keys::parse_sequence(&keys).unwrap_or_default() {
                        w.press_chord(c, None);
                    }
                });
            }
            "test-drag" if probe_path().is_some() => {
                // Moves a divider through the same signal path as a mouse drag.
                let (Some(wid), path) = (window, args["path"].as_str().unwrap_or("")) else { return };
                if let Some(d) = s.pages.get(&wid).and_then(|p| p.dividers.iter().find(|d| d.path == path)) {
                    let pos = (room(&d.paned) as f64 * args["ratio"].as_f64().unwrap_or(0.5)).round() as i32;
                    d.paned.set_position(pos);
                }
            }
            "test-scroll" if probe_path().is_some() => {
                // As the wheel and the scrollbar do.
                if let Some(a) = block.and_then(|b| s.panes.get(&b)).and_then(|p| p.term.vadjustment()) {
                    a.set_value(a.value() + args["by"].as_f64().unwrap_or(0.0));
                }
            }
            // What a Ctrl+click on a cell of the focused terminal opens.
            "test-link-at" if probe_path().is_some() => {
                if let Some(p) = block.and_then(|b| s.panes.get(&b)) {
                    let at = |k: &str, size: i64| (args[k].as_f64().unwrap_or(0.0) + 0.5) * size as f64;
                    let link = link_at(&p.term, at("col", p.term.char_width()), at("row", p.term.char_height()));
                    s.note(format!("link {}", link.as_deref().unwrap_or("none")));
                }
            }
            "test-drop" if probe_path().is_some() => {
                let files: Vec<gio::File> = args["files"].as_array().into_iter().flatten().filter_map(|f| f.as_str().map(gio::File::for_path)).collect();
                if let Some(p) = block.and_then(|b| s.panes.get(&b)) {
                    let term = p.term.clone();
                    glib::idle_add_local_once(move || {
                        dropped(&term, &gdk::FileList::from_array(&files).to_value());
                    });
                }
            }
            "test-find" if probe_path().is_some() => {
                if let Some(more) = args["type"].as_str() {
                    let mut at = self.ui.search_entry.text().chars().count() as i32;
                    self.ui.search_entry.insert_text(more, &mut at);
                    return;
                }
                // The signals Enter, Shift+Enter and Escape emit.
                let (e, signal) = (self.ui.search_entry.clone(), args["signal"].as_str().unwrap_or("activate").to_string());
                glib::idle_add_local_once(move || e.emit_by_name::<()>(&signal, &[]));
            }
            // Opens the session menu, and activates a row of it.
            "test-session-menu" if probe_path().is_some() => {
                self.ui.session_button.popup();
                if let Some(row) = args["row"].as_str().map(String::from) {
                    let list = self.ui.session_list.clone();
                    // The rows are made as it opens.
                    glib::timeout_add_local(Duration::from_millis(300), move || {
                        let found = (0..).map_while(|i| list.row_at_index(i)).find(|r| r.widget_name() == row.as_str());
                        let Some(r) = found else { return glib::ControlFlow::Continue };
                        list.emit_by_name::<()>("row-activated", &[&r]);
                        glib::ControlFlow::Break
                    });
                }
            }
            // What dropping the first tab on another window's tab bar does.
            "test-tab-to-other-window" if probe_path().is_some() && args["window"].as_str().is_some_and(|w| s.pages.contains_key(w)) => {
                let other = WINDOWS.with(|ws| ws.borrow().iter().find(|(i, _)| *i != self.id).map(|(_, w)| w.ui.tab_view.clone()));
                let mine = self.ui.tab_view.clone();
                s.note("moving a tab".into());
                glib::idle_add_local_once(move || mine.transfer_page(&mine.nth_page(0), &other.unwrap(), 0));
            }
            "test-form" if probe_path().is_some() => {
                if let Some(d) = self.ui.window.visible_dialog() {
                    let (values, button) = (args["values"].clone(), args["button"].as_str().unwrap_or("").to_string());
                    glib::idle_add_local_once(move || palette::test_form(d.upcast_ref(), &values, &button));
                }
            }
            "test-palette-move" if probe_path().is_some() => palette::test_move(args["by"].as_i64().unwrap_or(1) as i32),
            "test-palette" if probe_path().is_some() => palette::run_query(self, s, args["query"].as_str().unwrap_or("")),
            "test-close-dialog" if probe_path().is_some() => {
                if let Some(d) = self.ui.window.visible_dialog() {
                    d.close();
                }
            }
            other => {
                let def = s.config["actions"].as_array().and_then(|a| a.iter().find(|x| x["name"] == other)).cloned();
                match def {
                    Some(def) => palette::run_config_action(self, s, &def, args),
                    None => self.toast(s, &format!("unknown action '{other}'")),
                }
            }
        }
    }

    fn write_probe(&self, s: &mut State) {
        let Some(path) = probe_path() else { return };
        let mut panes = serde_json::Map::new();
        for (id, p) in &s.panes {
            let text = p.term.text_format(vte::Format::Text).map(|g| g.to_string()).unwrap_or_default();
            let (cc, cr) = p.term.cursor_position();
            panes.insert(
                id.clone(),
                json!({
                    "sub": p.sub, "cols": p.term.column_count(), "rows": p.term.row_count(),
                    "pty": [p.pty.0, p.pty.1], "owner": p.owner, "offset": p.offset,
                    "cursor": [cr, cc], "text": text, "mapped": p.term.is_mapped(), "at": on_surface(&p.term), "cell": [p.term.char_width(), p.term.char_height()],
                    "focused": p.term.has_focus(), "input_enabled": p.term.is_input_enabled(),
                    "title": p.title.text().to_string(), "status": p.status.text().to_string(), "note": p.note.text().to_string(),
                    "scrollback": p.term.scrollback_lines(), "scroll": p.term.vadjustment().map(|a| a.value()), "selected": p.term.has_selection(), "selection": p.term.text_selected(vte::Format::Text).map(|t| t.to_string()),
                    "font_scale": p.term.font_scale(), "font": p.term.font().map(|f| f.to_string()), "fed": [p.fed.0, p.fed.1],
                }),
            );
        }
        let tabs: Vec<Value> = (0..self.ui.tab_view.n_pages())
            .map(|i| {
                let page = self.ui.tab_view.nth_page(i);
                let wid = s.window_of_holder(&page.child()).unwrap_or_default();
                let dividers: Vec<Value> = s.pages.get(&wid).map(|p| p.dividers.iter().map(|d| json!({"path": d.path, "ratio": d.ratio.get(), "position": d.paned.position(), "max": room(&d.paned)})).collect()).unwrap_or_default();
                json!({
                    "window": wid, "title": page.title().to_string(), "selected": page.is_selected(),
                    "loading": page.is_loading(), "needs_attention": page.needs_attention(),
                    "indicator": page.indicator_tooltip().to_string(), "dividers": dividers,
                })
            })
            .collect();
        let state = json!({
            "nonce": s.probe_nonce,
            "written_ms": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
            "connected": matches!(s.conn, Conn::Up(..)),
            "host": s.host, "client_id": s.client_id, "session": s.session,
            "sessions": s.sessions().iter().map(|(id, _)| id).collect::<Vec<_>>(),
            "focused": self.here(), "tabs": tabs, "panes": panes,
            "banner": if self.ui.banner.is_revealed() { Some(self.ui.banner.title().to_string()) } else { None },
            "mode": s.keymap.mode, "keys": s.keymap.describe(), "subtitle": self.ui.title.subtitle().to_string(),
            "find": {"text": self.ui.search_entry.text().to_string(), "open": self.ui.search.is_search_mode(), "missing": self.ui.search_entry.has_css_class("error"), "focused": self.in_search()},
            "active": self.ui.window.is_active(), "dialog": self.ui.window.visible_dialog().is_some(), "keyboard": gtk::prelude::GtkWindowExt::focus(&self.ui.window).map(|f| f.widget_name().to_string()), "palette": palette::visible_items(), "palette_state": palette::selection_state(), "log": s.log, "notified": DESKS.with_borrow(|d| d.get(&s.host).map(|d| d.shown.iter().map(|(b, (_, text))| format!("{b}: {text}")).collect::<Vec<_>>())).unwrap_or_default(), "notified_times": DESKS.with_borrow(|d| d.get(&s.host).map_or(0, |d| d.sent)), "hosts": s.hosts, "config_loaded": !s.config.is_null(),
            "remote_control": s.remote_control, "unacked": s.unacked.len(),
            "shown_tabs": self.ui.tab_view.n_pages(), "stack": self.ui.stack.visible_child_name().map(|n| n.to_string()),
            "toast": shown_label(self.ui.toasts.last_child().as_ref()),
            "clipboard_note": s.log.iter().rev().find(|l| l.contains("clipboard")),
        });
        let tmp = format!("{path}.tmp");
        if std::fs::write(&tmp, serde_json::to_vec_pretty(&state).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

impl State {
    /// Keeps the last few things worth knowing.
    fn note(&mut self, text: String) {
        self.log.push(text);
        if self.log.len() > 50 {
            self.log.remove(0);
        }
    }

    /// Drops what belongs to one connection: calls without an answer, and
    /// the numbers of its terminal streams.
    fn forget_connection(&mut self) {
        self.early_events = None;
        self.pending.clear();
        self.subs.clear();
        self.orphans.clear();
        self.last_sub = 0;
        self.seq = 0;
        self.unacked.clear();
    }

    fn window_view(&self, wid: &str) -> Option<&Value> {
        let v = self.sessions.get(self.session.as_ref()?)?;
        v["windows"].as_array()?.iter().find(|w| w["id"] == wid)
    }

    fn session_of_block(&self, block: &str) -> Option<String> {
        self.sessions.iter().find(|(_, v)| v["blocks"].get(block).is_some()).map(|(id, _)| id.clone())
    }

    fn window_of_block(&self, block: &str) -> Option<String> {
        self.window_in(self.session.as_ref()?, block)
    }

    fn window_in(&self, session: &str, block: &str) -> Option<String> {
        let v = self.sessions.get(session)?;
        v["windows"].as_array()?.iter().find_map(|w| {
            let mut ids = vec![];
            leaves(&w["layout"], &mut ids);
            ids.iter().any(|b| b == block).then(|| w["id"].as_str().unwrap_or("").to_string())
        })
    }

    fn window_of_holder(&self, w: &gtk::Widget) -> Option<String> {
        self.pages.iter().find(|(_, p)| p.holder.upcast_ref::<gtk::Widget>() == w).map(|(k, _)| k.clone())
    }

    fn resolve_session(&self, want: &str) -> Option<String> {
        if self.sessions.contains_key(want) {
            return Some(want.into());
        }
        let m: Vec<&String> = self.sessions.iter().filter(|(_, v)| v["name"] == want).map(|(k, _)| k).collect();
        (m.len() == 1).then(|| m[0].clone())
    }

    /// The sessions, oldest first (by number: s10 comes after s2).
    pub fn sessions(&self) -> Vec<(&String, &Value)> {
        let mut v: Vec<_> = self.sessions.iter().collect();
        v.sort_by_key(|(id, _)| (id.len(), *id));
        v
    }

    fn first_session(&self) -> Option<String> {
        self.sessions().first().map(|(id, _)| id.to_string())
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// Lines of scrollback, as the server keeps them (`history` in config.lua).
    fn history(&self) -> i64 {
        self.config["settings"]["history"].as_i64().unwrap_or(10_000)
    }

    fn use_local(&mut self, cfg: Value) {
        self.keymap = Keymap::from_config(&cfg);
        let hosts = cfg["hosts"].as_array().into_iter().flatten();
        self.hosts = hosts.filter_map(|h| Some((h["address"].as_str()?.to_string(), h["name"].as_str()?.to_string()))).collect();
        self.local = cfg;
    }

    /// Foreground, background and the 16 base colors. Unless config.lua sets
    /// them, the first two follow the desktop's light/dark style and the
    /// others are VTE's own.
    fn colors(&self) -> (String, String, Vec<String>) {
        let look = &self.local["settings"]["look"];
        let (fg, bg) = if adw::StyleManager::default().is_dark() { ("#ffffff", "#1e1e1e") } else { ("#1e1e1e", "#ffffff") };
        let or = |k: &str, d: &str| look[k].as_str().unwrap_or(d).to_string();
        let set: Vec<String> = look["palette"].as_array().into_iter().flatten().filter_map(|c| c.as_str().map(String::from)).collect();
        let palette = if set.len() == 16 {
            set
        } else {
            let part = |i: u8, bit: u8| (if i & bit != 0 { 0xc0 } else { 0 }) + (if i > 7 { 0x3f } else { 0 });
            (0..16).map(|i| format!("#{:02x}{:02x}{:02x}", part(i, 1), part(i, 2), part(i, 4))).collect()
        };
        (or("foreground", fg), or("background", bg), palette)
    }

    /// The font and colors of a terminal.
    fn style(&self, term: &vte::Terminal) {
        let (fg, bg, palette) = self.colors();
        let rgba = |c: &String| gdk::RGBA::parse(c.as_str()).unwrap_or(gdk::RGBA::BLACK);
        let palette: Vec<gdk::RGBA> = palette.iter().map(rgba).collect();
        term.set_colors(Some(&rgba(&fg)), Some(&rgba(&bg)), &palette.iter().collect::<Vec<_>>());
        let font = self.local["settings"]["look"]["font"].as_str().map(|f| {
            let mut font = gtk::pango::FontDescription::from_string(f);
            // One that is not installed becomes some proportional font otherwise.
            match font.family().map(|f| f.to_string()) {
                Some(f) if f.eq_ignore_ascii_case("monospace") => {}
                Some(f) => font.set_family(&format!("{f},monospace")),
                None => font.set_family("monospace"),
            }
            font
        });
        term.set_font(font.as_ref());
        term.queue_resize();
    }

    pub fn config(&self) -> &Value {
        &self.config
    }
}

fn leaves(node: &Value, out: &mut Vec<String>) {
    match node["type"].as_str() {
        Some("leaf") => out.extend(node["block"].as_str().map(String::from)),
        Some(_) => {
            leaves(&node["a"], out);
            leaves(&node["b"], out);
        }
        None => {}
    }
}

/// Tree shape, blocks and zoom; ratios are left out so a drag does not rebuild.
fn layout_key(w: &Value) -> String {
    fn shape(n: &Value, out: &mut String) {
        match n["type"].as_str() {
            Some("leaf") => out.push_str(n["block"].as_str().unwrap_or("?")),
            Some(_) => {
                out.push_str(if n["axis"] == "vertical" { "V(" } else { "H(" });
                shape(&n["a"], out);
                out.push(',');
                shape(&n["b"], out);
                out.push(')');
            }
            None => {}
        }
    }
    let mut k = String::new();
    shape(&w["layout"], &mut k);
    k.push_str(&format!("|z={}", w["zoom"].as_str().unwrap_or("")));
    k
}

fn ratio_at(node: &Value, path: &str) -> Option<f64> {
    let mut n = node;
    for c in path.chars() {
        n = &n[if c == 'a' { "a" } else { "b" }];
    }
    n["ratio"].as_f64().map(|r| r.clamp(0.0, 1.0))
}

/// Where a ratio puts the divider: on a pixel, and leaving both sides room.
fn position_at(p: &gtk::Paned, ratio: f64) -> i32 {
    ((room(p) as f64 * ratio).round() as i32).max(p.min_position()).min(p.max_position())
}

/// What both sides share. GTK's furthest position leaves out the least that
/// the second one needs; before the first layout it is the largest number.
fn room(p: &gtk::Paned) -> i32 {
    p.max_position().saturating_add(p.end_child().map_or(0, |c| c.measure(p.orientation(), -1).0))
}

fn apply_ratio(p: &gtk::Paned, ratio: f64) {
    if p.max_position() > 0 {
        p.set_position(position_at(p, ratio));
    }
}

/// Removes a widget from a Paned or Box parent.
fn detach_widget(w: &gtk::Widget) {
    let Some(parent) = w.parent() else { return };
    if let Some(p) = parent.downcast_ref::<gtk::Paned>() {
        if p.start_child().as_ref() == Some(w) {
            p.set_start_child(gtk::Widget::NONE);
        } else {
            p.set_end_child(gtk::Widget::NONE);
        }
    } else if let Some(b) = parent.downcast_ref::<gtk::Box>() {
        b.remove(w);
    }
}

/// Empties a tree of Paneds so its panes are free to be placed again.
fn clear_tree(w: &gtk::Widget) {
    if let Some(p) = w.downcast_ref::<gtk::Paned>() {
        for c in [p.start_child(), p.end_child()].into_iter().flatten() {
            clear_tree(&c);
        }
        p.set_start_child(gtk::Widget::NONE);
        p.set_end_child(gtk::Widget::NONE);
    }
}

/// Test probe: the first text to be seen in a widget.
fn shown_label(w: Option<&gtk::Widget>) -> Option<String> {
    let w = w.filter(|w| w.is_mapped())?;
    if let Some(l) = w.downcast_ref::<gtk::Label>() {
        return Some(l.text().to_string());
    }
    std::iter::successors(w.first_child(), |c| c.next_sibling()).find_map(|c| shown_label(Some(&c)))
}

fn how_it_ended(exit: &Value) -> String {
    match (exit["code"].as_i64(), exit["signal"].as_i64()) {
        (Some(c), _) => format!("exited with code {c}"),
        (_, Some(sig)) => format!("killed by signal {sig}"),
        _ => "exited".into(),
    }
}

/// A terminal's directory, from its `block.info`.
fn dir_of(info: &Value) -> Option<String> {
    info["cwd"]["reported"].as_str().or(info["cwd"]["process"].as_str()).map(String::from)
}

fn pane_title(info: &Value, block: &str) -> String {
    // Not what runs in it: nothing tells when that ends. Older servers do not
    // say what it was started with.
    let process = &info["process"];
    let title = info["title"].as_str().filter(|t| !t.is_empty()).or(process["first"].as_str()).or(process["name"].as_str());
    // A program that has ended is known by its command.
    let command = || info["argv"][0].as_str().and_then(|a| a.rsplit('/').next()).filter(|a| !a.is_empty());
    title.or_else(command).unwrap_or(block).to_string()
}

/// VTE cuts rows off a full-screen program when the pane gets smaller, and the
/// program draws them again only when it hears of another size. Such a pane is
/// known by its missing scrollback; what has one keeps its rows there.
fn no_scrollback(term: &vte::Terminal) -> bool {
    term.vadjustment().is_some_and(|a| a.upper() - a.lower() <= a.page_size())
}

fn refresh_pane_header(p: &mut Pane, client_id: &str) {
    let block = p.info["id"].as_str().unwrap_or("").to_string();
    p.title.set_text(&pane_title(&p.info, &block));
    let summary = p.info["status_summary"].as_str().unwrap_or("");
    let label = match summary {
        "blocked" => "● blocked",
        "error" => "● error",
        "working" => "● working",
        "done" => "● done",
        "idle" => "● idle",
        _ => "",
    };
    for c in ["blocked", "error", "working", "done", "idle"] {
        p.status.remove_css_class(c);
    }
    if !summary.is_empty() {
        p.status.add_css_class(summary);
    }
    p.status.set_text(label);
    let mut notes = vec![];
    if p.sub.is_none() && !p.want_attach && !p.attaching {
        notes.push("not connected".to_string());
    }
    if p.input_unsure {
        notes.push("⚠ input before the disconnect was not confirmed".into());
    }
    if let Some(e) = &p.exited {
        notes.push(e.clone());
    }
    let (cols, rows) = (p.term.column_count() as u64, p.term.row_count() as u64);
    let other_owner = p.owner.as_deref().is_some_and(|o| o != client_id);
    if p.sub.is_some() && other_owner && p.pty.0 > 0 && (p.pty.0, p.pty.1) != (cols, rows) {
        notes.push(format!("sized {}×{} by another viewer", p.pty.0, p.pty.1));
    }
    p.note.set_text(&notes.join(" · "));
}

fn context_menu() -> gio::Menu {
    let m = gio::Menu::new();
    let edit = gio::Menu::new();
    edit.append(Some("Copy"), Some("win.copy"));
    edit.append(Some("Paste"), Some("win.paste"));
    edit.append(Some("Select All"), Some("win.select-all"));
    edit.append(Some("Find…"), Some("win.find"));
    m.append_section(None, &edit);
    let pane = gio::Menu::new();
    pane.append(Some("Split Right"), Some("win.split-right"));
    pane.append(Some("Split Down"), Some("win.split-down"));
    pane.append(Some("Zoom"), Some("win.zoom"));
    pane.append(Some("Take Size"), Some("win.take-size"));
    pane.append(Some("Close Pane"), Some("win.close-pane"));
    m.append_section(None, &pane);
    m
}

/// A GDK key event as a chord, or None for bare modifiers.
/// The ASCII character a key types without modifiers on the first of the user's
/// layouts that has one, from (level, key) pairs.
fn ascii_key(entries: impl Iterator<Item = (i32, gdk::Key)>) -> Option<gdk::Key> {
    entries.filter(|(level, _)| *level == 0).map(|(_, k)| k).find(|k| k.to_unicode().is_some_and(|c| c.is_ascii_graphic()))
}

pub fn chord_from(key: gdk::Key, mods: gdk::ModifierType) -> Option<Chord> {
    use gdk::Key as K;
    let lower = key.to_lower();
    let named = match lower {
        K::Return | K::KP_Enter => "return",
        K::Tab | K::ISO_Left_Tab => "tab",
        K::Escape => "escape",
        K::space => "space",
        K::BackSpace => "backspace",
        K::Delete | K::KP_Delete => "delete",
        K::Insert | K::KP_Insert => "insert",
        K::Home | K::KP_Home => "home",
        K::End | K::KP_End => "end",
        K::Page_Up | K::KP_Page_Up => "pageup",
        K::Page_Down | K::KP_Page_Down => "pagedown",
        K::Left | K::KP_Left => "left",
        K::Right | K::KP_Right => "right",
        K::Up | K::KP_Up => "up",
        K::Down | K::KP_Down => "down",
        K::plus | K::KP_Add => "plus",
        K::minus | K::KP_Subtract => "minus",
        K::comma => "comma",
        K::period => "period",
        K::F1 => "f1",
        K::F2 => "f2",
        K::F3 => "f3",
        K::F4 => "f4",
        K::F5 => "f5",
        K::F6 => "f6",
        K::F7 => "f7",
        K::F8 => "f8",
        K::F9 => "f9",
        K::F10 => "f10",
        K::F11 => "f11",
        K::F12 => "f12",
        _ => "",
    };
    let (key, letter) = if !named.is_empty() {
        (named.to_string(), false)
    } else {
        let c = lower.to_unicode().filter(|c| !c.is_control())?;
        (c.to_string(), c.is_alphabetic())
    };
    // Shift that produced a symbol (`+`, `?`) is part of the key, not a modifier.
    let shift_is_key = !letter && (key.chars().count() == 1 || ["plus", "minus", "comma", "period"].contains(&key.as_str()));
    Some(Chord {
        ctrl: mods.contains(gdk::ModifierType::CONTROL_MASK),
        shift: mods.contains(gdk::ModifierType::SHIFT_MASK) && !shift_is_key,
        alt: mods.contains(gdk::ModifierType::ALT_MASK),
        sup: mods.contains(gdk::ModifierType::SUPER_MASK),
        key,
    })
}

/// Output that waits while text is selected with the mouse, none otherwise.
type Held = Rc<RefCell<Option<Vec<u8>>>>;

fn feed_held(term: &vte::Terminal, held: &Held) {
    if let Some(out) = held.take() {
        term.feed(&out);
    }
}

/// VTE drops a selection when output comes while the mouse still draws it. It
/// stops reading from a PTY of its own until then; what is fed to it has to be
/// held here.
fn hold_while_selecting(term: &vte::Terminal) -> Held {
    let held = Held::default();
    // Whether the button is down, and what was selected before: that stays when
    // the click is for the program.
    let (down, old) = (Rc::new(Cell::new(false)), Rc::new(RefCell::new(None)));
    let selected = |t: &vte::Terminal| t.text_selected(vte::Format::Text);
    let mouse = gtk::EventControllerLegacy::new();
    mouse.set_propagation_phase(gtk::PropagationPhase::Capture);
    let h = held.clone();
    mouse.connect_event(move |c, e| {
        let Some(t) = c.widget().and_downcast::<vte::Terminal>() else { return glib::Propagation::Proceed };
        let left = e.downcast_ref::<gdk::ButtonEvent>().is_some_and(|b| b.button() == 1);
        match e.event_type() {
            gdk::EventType::ButtonPress if left => {
                down.set(true);
                old.replace(selected(&t));
            }
            gdk::EventType::ButtonRelease if left => down.set(false),
            // Let go where nobody told us.
            gdk::EventType::MotionNotify | gdk::EventType::EnterNotify if !e.modifier_state().contains(gdk::ModifierType::BUTTON1_MASK) => down.set(false),
            gdk::EventType::MotionNotify if down.get() => {}
            _ => return glib::Propagation::Proceed,
        }
        let (h, down, old) = (h.clone(), down.clone(), old.clone());
        // Once the terminal has seen it too.
        glib::idle_add_local_full(glib::Priority::HIGH, move || {
            if !down.get() {
                feed_held(&t, &h);
            } else if h.borrow().is_none() && t.is_mapped() && t.has_selection() && selected(&t) != *old.borrow() {
                h.borrow_mut().get_or_insert_default();
            }
            glib::ControlFlow::Break
        });
        glib::Propagation::Proceed
    });
    term.add_controller(mouse);
    let h = held.clone();
    term.connect_unmap(move |t| feed_held(t, &h));
    held
}

fn build_ui(app: &adw::Application) -> Ui {
    let window = adw::ApplicationWindow::builder().application(app).default_width(1100).default_height(720).title("Hearth").build();
    let tab_view = adw::TabView::new();
    // Not its Ctrl+Home and Ctrl+End, which editors need. Ctrl+PageUp and
    // Ctrl+PageDown are in the keymap.
    use adw::TabViewShortcuts as T;
    tab_view.set_shortcuts(T::CONTROL_TAB | T::CONTROL_SHIFT_TAB | T::CONTROL_SHIFT_PAGE_UP | T::CONTROL_SHIFT_PAGE_DOWN | T::ALT_DIGITS | T::ALT_ZERO);
    // A click on the tab that is shown already would keep the keyboard there.
    let tab_bar = adw::TabBar::builder().view(&tab_view).autohide(false).can_focus(false).build();
    let title = adw::WindowTitle::new("Hearth", "");
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&title));

    let session_list = gtk::ListBox::new();
    session_list.add_css_class("boxed-list");
    session_list.set_selection_mode(gtk::SelectionMode::None);
    let pop = gtk::Popover::new();
    let sc = gtk::ScrolledWindow::builder().propagate_natural_height(true).max_content_height(500).min_content_width(320).child(&session_list).build();
    pop.set_child(Some(&sc));
    // Shortened: the window cannot be narrower than what is in its header.
    let session_name = gtk::Label::builder().label("Hearth").ellipsize(gtk::pango::EllipsizeMode::End).max_width_chars(30).build();
    let session_button = gtk::MenuButton::builder().child(&session_name).always_show_arrow(true).popover(&pop).tooltip_text("Sessions and hosts").build();
    header.pack_start(&session_button);
    let new_tab = gtk::Button::from_icon_name("tab-new-symbolic");
    new_tab.set_action_name(Some("win.new-tab"));
    new_tab.set_tooltip_text(Some("New Tab"));
    header.pack_start(&new_tab);

    let menu = gio::Menu::new();
    let s1 = gio::Menu::new();
    s1.append(Some("New Window"), Some("win.new-window"));
    s1.append(Some("New Session"), Some("win.new-session"));
    s1.append(Some("Rename Session…"), Some("win.rename-session"));
    s1.append(Some("Rename Tab…"), Some("win.rename-tab"));
    menu.append_section(None, &s1);
    let s2 = gio::Menu::new();
    s2.append(Some("Command Palette"), Some("win.command-palette"));
    s2.append(Some("Reload Configuration"), Some("win.reload-config"));
    s2.append(Some("Allow Remote Control"), Some("win.remote-control"));
    menu.append_section(None, &s2);
    let main_menu = gtk::MenuButton::builder().icon_name("open-menu-symbolic").menu_model(&menu).tooltip_text("Main Menu").build();
    header.pack_end(&main_menu);

    let banner = adw::Banner::builder().use_markup(false).build();
    let empty = adw::StatusPage::builder().icon_name("utilities-terminal-symbolic").title("No session").build();
    let new_btn = gtk::Button::with_label("New Session");
    new_btn.add_css_class("pill");
    new_btn.add_css_class("suggested-action");
    new_btn.set_halign(gtk::Align::Center);
    new_btn.set_action_name(Some("win.new-session"));
    empty.set_child(Some(&new_btn));
    let tabs_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    tabs_box.append(&tab_bar);
    let search_entry = gtk::SearchEntry::builder().placeholder_text("Find in scrollback").width_chars(32).build();
    let find = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    find.append(&search_entry);
    for (icon, tip, up) in [("go-up-symbolic", "Older (Enter)", true), ("go-down-symbolic", "Newer (Shift+Enter)", false)] {
        let b = gtk::Button::from_icon_name(icon);
        b.set_tooltip_text(Some(tip));
        // The entry keeps the keyboard: it takes Escape, and what is pasted.
        b.set_focus_on_click(false);
        let e = search_entry.clone();
        // The same signals as the keys.
        b.connect_clicked(move |_| if up { e.emit_activate() } else { e.emit_by_name("next-match", &[]) });
        find.append(&b);
    }
    let search = gtk::SearchBar::builder().child(&find).show_close_button(true).build();
    // While it slides in, the first letters typed are lost: its entry has the
    // keyboard, but is not shown yet.
    if let Some(r) = search.first_child().and_downcast::<gtk::Revealer>() {
        r.set_transition_duration(0);
    }
    search.connect_entry(&search_entry);
    tabs_box.append(&search);
    tab_view.set_vexpand(true);
    tabs_box.append(&tab_view);
    let stack = gtk::Stack::new();
    stack.add_named(&tabs_box, Some("tabs"));
    stack.add_named(&empty, Some("empty"));
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&banner);
    stack.set_vexpand(true);
    content.append(&stack);
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&content));
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&header);
    tv.set_content(Some(&toasts));
    window.set_content(Some(&tv));
    Ui { window, tab_view, tab_bar, banner, toasts, title, stack, empty, session_button, main_menu, session_name, session_list, search, search_entry }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hearth_core::keys::parse_sequence;

    #[test]
    fn links_open_the_web_and_own_files_only() {
        for (uri, here, there) in [
            ("https://example.com", true, true), ("HTTP://x", true, true), ("mailto:a@b", true, true),
            ("file:///etc/hosts", true, false), ("file://localhost/x", true, false), ("file://other.example/x", false, false),
            ("smb://x/y", false, false), ("javascript:1", false, false), ("nothing", false, false),
        ] {
            assert_eq!((may_open(uri, true), may_open(uri, false)), (here, there), "{uri}");
        }
    }

    #[test]
    fn shift_that_is_needed_to_type_a_character_is_not_part_of_the_chord() {
        use gdk::Key as K;
        let mods = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK;
        // A French keyboard has the period there, a German one the underscore.
        for (key, chord) in [(K::period, "ctrl+period"), (K::comma, "ctrl+,"), (K::minus, "ctrl+minus"), (K::plus, "ctrl+plus"), (K::underscore, "ctrl+_"), (K::A, "ctrl+shift+a"), (K::Up, "ctrl+shift+up")] {
            assert_eq!(chord_from(key, mods).into_iter().collect::<Vec<_>>(), parse_sequence(chord).unwrap(), "{chord}");
        }
    }

    #[test]
    fn a_key_on_a_non_latin_layout_is_also_its_latin_one() {
        use gdk::Key as K;
        let mods = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK;
        // The C key with a Russian and an English layout.
        let c_key = [(0, K::Cyrillic_es), (1, K::Cyrillic_ES), (0, K::c), (1, K::C)];
        let latin = ascii_key(c_key.into_iter()).and_then(|k| chord_from(k, mods));
        assert_eq!(latin.into_iter().collect::<Vec<_>>(), parse_sequence("ctrl+shift+c").unwrap());
        assert_eq!(ascii_key([(0, K::Cyrillic_es)].into_iter()), None);
    }
}
