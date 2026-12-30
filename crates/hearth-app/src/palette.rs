//! Command palette, text prompts and argument forms for config actions.

use hearth_core::actions::BUILTIN;
use crate::win::{State, Win};
use adw::prelude::*;
use gtk::glib;
use hearth_core::conn::Client;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[derive(Clone)]
struct Item {
    title: String,
    detail: String,
    action: String,
    args: Value,
}

thread_local! {
    /// The open palette, for the test probe.
    static OPEN: RefCell<Option<(adw::Dialog, gtk::ListBox)>> = const { RefCell::new(None) };
}

fn items(s: &State, sessions_only: bool) -> Vec<Item> {
    let mut v = vec![];
    for (id, view) in s.sessions() {
        if s.session_id() == Some(id.as_str()) {
            continue;
        }
        let name = view["name"].as_str().unwrap_or(id);
        v.push(Item { title: format!("Switch to session {name}"), detail: id.clone(), action: "switch-session-to".into(), args: json!({"session": id}) });
    }
    if sessions_only {
        return v;
    }
    for (name, title) in BUILTIN {
        if *name == "command-palette" {
            continue;
        }
        let keys = s.keymap.keys_for(name).unwrap_or("").to_string();
        v.push(Item { title: title.to_string(), detail: keys, action: name.to_string(), args: json!({}) });
    }
    for a in s.config()["actions"].as_array().into_iter().flatten() {
        let name = a["name"].as_str().unwrap_or("");
        let title = a["title"].as_str().filter(|t| !t.is_empty()).unwrap_or(name);
        let keys = s.keymap.keys_for(name).unwrap_or("");
        let detail = if keys.is_empty() { format!("config action {name}") } else { format!("config action {name} · {keys}") };
        v.push(Item { title: title.into(), detail, action: name.into(), args: json!({}) });
    }
    for m in s.keymap.modes.keys() {
        v.push(Item { title: format!("Enter Key Mode {m}"), detail: String::new(), action: "enter-mode".into(), args: json!({"mode": m}) });
    }
    v
}

fn matches(it: &Item, q: &str) -> bool {
    let q = q.to_lowercase();
    let hay = format!("{} {} {}", it.title, it.detail, it.action).to_lowercase();
    q.split_whitespace().all(|w| hay.contains(w))
}

fn run_item(w: &Rc<Win>, s: &mut State, it: Item) {
    w.run_action(s, &it.action, it.args);
}

pub fn open(w: &Rc<Win>, s: &mut State, query: &str, sessions_only: bool) {
    let all = items(s, sessions_only);
    let dialog = adw::Dialog::builder().title(if sessions_only { "Switch Session" } else { "Command Palette" }).content_width(560).content_height(460).build();
    let entry = gtk::SearchEntry::builder().placeholder_text("Type to search").text(query).hexpand(true).build();
    let list = gtk::ListBox::new();
    list.add_css_class("navigation-sidebar");
    list.set_selection_mode(gtk::SelectionMode::Browse);
    let scroll = gtk::ScrolledWindow::builder().vexpand(true).child(&list).build();
    let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
    body.set_margin_top(6);
    body.set_margin_bottom(6);
    body.set_margin_start(6);
    body.set_margin_end(6);
    body.append(&entry);
    body.append(&scroll);
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&adw::HeaderBar::new());
    tv.set_content(Some(&body));
    dialog.set_child(Some(&tv));

    let shown: Rc<RefCell<Vec<Item>>> = Rc::default();
    let fill = {
        let (list, shown, all) = (list.clone(), shown.clone(), all.clone());
        move |q: &str| {
            while let Some(c) = list.first_child() {
                list.remove(&c);
            }
            let v: Vec<Item> = all.iter().filter(|i| matches(i, q)).cloned().collect();
            for it in &v {
                let row = adw::ActionRow::builder().title(glib_escape(&it.title)).subtitle(glib_escape(&it.detail)).activatable(true).build();
                list.append(&row);
            }
            if let Some(r) = list.row_at_index(0) {
                list.select_row(Some(&r));
            }
            *shown.borrow_mut() = v;
        }
    };
    fill(query);
    let f = fill.clone();
    // At once: `search-changed` comes 150 ms later, and Enter may be faster.
    entry.connect_changed(move |e| f(&e.text()));
    let activate = {
        // Weak: this belongs to widgets inside that dialog and window.
        let (w, shown, dialog) = (Rc::downgrade(w), shown.clone(), dialog.downgrade());
        move |i: usize| {
            let Some(it) = shown.borrow().get(i).cloned() else { return };
            let (Some(w), Some(dialog)) = (w.upgrade(), dialog.upgrade()) else { return };
            dialog.close();
            w.with(move |w, s| run_item(w, s, it));
        }
    };
    let a = activate.clone();
    list.connect_row_activated(move |_, row| a(row.index() as usize));
    let (a, l) = (activate.clone(), list.clone());
    entry.connect_activate(move |_| a(l.selected_row().map_or(0, |r| r.index() as usize)));
    // The entry takes Escape for itself.
    let d = dialog.downgrade();
    entry.connect_stop_search(move |_| {
        if let Some(d) = d.upgrade() {
            d.close();
        }
    });
    let l = list.clone();
    entry.connect_next_match(move |_| move_sel(&l, 1));
    let l = list.clone();
    entry.connect_previous_match(move |_| move_sel(&l, -1));
    let keys = gtk::EventControllerKey::new();
    let l = list.clone();
    keys.connect_key_pressed(move |_, key, _, _| match key {
        gtk::gdk::Key::Down => {
            move_sel(&l, 1);
            glib::Propagation::Stop
        }
        gtk::gdk::Key::Up => {
            move_sel(&l, -1);
            glib::Propagation::Stop
        }
        _ => glib::Propagation::Proceed,
    });
    entry.add_controller(keys);
    dialog.connect_closed(|_| OPEN.with(|o| *o.borrow_mut() = None));
    OPEN.with(|o| *o.borrow_mut() = Some((dialog.clone(), list.clone())));
    dialog.present(Some(&w.ui.window));
    entry.grab_focus();
}

fn glib_escape(s: &str) -> String {
    glib::markup_escape_text(s).to_string()
}

/// Moves the selection, leaving focus in the search box so typing keeps
/// filtering, and scrolls the row into view (which focus used to do).
fn move_sel(l: &gtk::ListBox, d: i32) {
    let i = l.selected_row().map_or(0, |r| r.index()) + d;
    if let Some(r) = l.row_at_index(i.max(0)) {
        l.select_row(Some(&r));
        if let Some(vp) = l.parent().and_downcast::<gtk::Viewport>() {
            vp.scroll_to(&r, None);
        }
    }
}

/// Tests: move the selection as Down/Up would.
pub fn test_move(d: i32) {
    OPEN.with(|o| {
        if let Some((_, l)) = &*o.borrow() {
            move_sel(l, d);
        }
    });
}

/// Tests: the selected row and whether the search box has focus.
pub fn selection_state() -> Option<Value> {
    OPEN.with(|o| {
        let o = o.borrow();
        let (dialog, list) = o.as_ref()?;
        let search = dialog.focus().and_then(|f| f.ancestor(gtk::SearchEntry::static_type())).and_downcast::<gtk::SearchEntry>();
        Some(json!({"selected": list.selected_row().map(|r| r.index()), "search_focused": search.is_some(), "typed": search.map(|s| s.text().to_string())}))
    })
}

/// Runs the first palette entry matching `query` (what Enter does).
pub fn run_query(w: &Rc<Win>, s: &mut State, query: &str) {
    match items(s, false).into_iter().find(|i| matches(i, query)) {
        Some(it) => run_item(w, s, it),
        None => w.toast(s, &format!("no palette entry matches '{query}'")),
    }
}

pub fn visible_items() -> Option<Vec<String>> {
    OPEN.with(|o| {
        let o = o.borrow();
        let (_, list) = o.as_ref()?;
        let mut v = vec![];
        let mut i = 0;
        while let Some(r) = list.row_at_index(i) {
            if let Some(a) = r.downcast_ref::<adw::ActionRow>() {
                v.push(a.title().to_string());
            }
            i += 1;
        }
        Some(v)
    })
}

/// Tests: fills the entry rows of a form (by the start of their title) and
/// clicks a button (by its label), as a person would.
pub fn test_form(top: &gtk::Widget, values: &Value, button: &str) {
    if let Some(row) = top.downcast_ref::<adw::EntryRow>() {
        let title = row.title();
        for (k, v) in values.as_object().into_iter().flatten() {
            if title.starts_with(k.as_str()) {
                row.set_text(v.as_str().unwrap_or(""));
            }
        }
    }
    let mut child = top.first_child();
    while let Some(c) = child {
        child = c.next_sibling();
        test_form(&c, values, button);
    }
    if let Some(b) = top.downcast_ref::<gtk::Button>()
        && b.label().is_some_and(|l| l == button) {
            b.emit_clicked();
        }
}

/// Asks for one line of text.
pub fn prompt<F: FnOnce(&Rc<Win>, &mut State, String) + 'static>(w: &Rc<Win>, title: &str, initial: &str, done: F) {
    let d = adw::AlertDialog::new(Some(title), None);
    let entry = gtk::Entry::builder().text(initial).build();
    d.set_extra_child(Some(&entry));
    d.set_focus(Some(&entry));
    d.add_responses(&[("cancel", "Cancel"), ("ok", "OK")]);
    d.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
    d.set_default_response(Some("ok"));
    let done = RefCell::new(Some(done));
    // Weak: the entry's own handler holds this.
    let (w2, text) = (Rc::downgrade(w), entry.downgrade());
    let ok = Rc::new(move || {
        let (Some(w2), Some(text)) = (w2.upgrade(), text.upgrade()) else { return };
        let text = text.text().to_string();
        if let Some(f) = done.borrow_mut().take() {
            w2.with(move |w, s| f(w, s, text));
        }
    });
    // At once: the button would take Enter a quarter of a second later, and
    // what is typed until then would go into the text.
    let (ok2, d2) = (ok.clone(), d.downgrade());
    entry.connect_activate(move |_| {
        ok2();
        if let Some(d) = d2.upgrade() {
            d.close();
        }
    });
    d.connect_response(None, move |_, r| {
        if r == "ok" {
            ok();
        }
    });
    d.present(Some(&w.ui.window));
}

/// Runs a config action, asking for required arguments that were not given.
/// Whether an action of the user's own opens a form for what is missing.
pub fn asks(def: &Value, args: &Value) -> bool {
    def["args"].as_array().into_iter().flatten().any(|a| a["required"] == true && args.get(a["name"].as_str().unwrap_or("")).is_none())
}

pub fn run_config_action(w: &Rc<Win>, s: &mut State, def: &Value, args: Value) {
    let name = def["name"].as_str().unwrap_or("").to_string();
    // The pane it was asked for, also when another one is shown by the time
    // the form is filled in.
    let block = w.here();
    let specs: Vec<Value> = def["args"].as_array().cloned().unwrap_or_default();
    if !asks(def, &args) {
        call_action(w, s, name, args, block);
        return;
    }
    let title = def["title"].as_str().filter(|t| !t.is_empty()).unwrap_or(&name).to_string();
    let d = adw::AlertDialog::new(Some(&title), Some("Arguments"));
    let form = gtk::ListBox::new();
    form.add_css_class("boxed-list");
    form.set_selection_mode(gtk::SelectionMode::None);
    let mut rows = vec![];
    for a in &specs {
        let n = a["name"].as_str().unwrap_or("").to_string();
        let ty = a["type"].as_str().unwrap_or("string").to_string();
        let req = a["required"].as_bool().unwrap_or(false);
        let row = adw::EntryRow::builder().title(format!("{n} ({ty}{})", if req { ", required" } else { "" })).use_markup(false).build();
        if let Some(v) = args.get(&n) {
            row.set_text(&v.as_str().map(String::from).unwrap_or_else(|| v.to_string()));
        }
        form.append(&row);
        rows.push((n, ty, row));
    }
    d.set_extra_child(Some(&form));
    // The first one still to fill in.
    d.set_focus(rows.iter().find(|(_, _, row)| row.text().is_empty()).or(rows.first()).map(|(_, _, row)| row));
    d.add_responses(&[("cancel", "Cancel"), ("run", "Run")]);
    d.set_response_appearance("run", adw::ResponseAppearance::Suggested);
    d.set_default_response(Some("run"));
    // Weak, as in `prompt`.
    let w2 = Rc::downgrade(w);
    let entries: Vec<adw::EntryRow> = rows.iter().map(|(_, _, row)| row.clone()).collect();
    let rows: Vec<_> = rows.into_iter().map(|(n, ty, row)| (n, ty, row.downgrade())).collect();
    let ran = Cell::new(false);
    let run = Rc::new(move || {
        let Some(w2) = w2.upgrade().filter(|_| !ran.replace(true)) else { return };
        let mut out = serde_json::Map::new();
        let mut bad = None;
        for (n, ty, row) in &rows {
            let t = row.upgrade().map(|r| r.text().to_string()).unwrap_or_default();
            if t.is_empty() {
                continue;
            }
            let v = match ty.as_str() {
                "integer" => t.parse::<i64>().map(Value::from).ok(),
                "number" => t.parse::<f64>().ok().map(Value::from),
                "boolean" => match t.as_str() {
                    "true" | "yes" | "1" => Some(Value::Bool(true)),
                    "false" | "no" | "0" => Some(Value::Bool(false)),
                    _ => None,
                },
                _ => Some(Value::String(t.clone())),
            };
            match v {
                Some(v) => {
                    out.insert(n.clone(), v);
                }
                None => bad = Some(format!("'{t}' is not a valid {ty} for {n}")),
            }
        }
        let (name, block) = (name.clone(), block.clone());
        w2.with(move |w, s| match bad {
            Some(b) => w.toast(s, &b),
            None => call_action(w, s, name, Value::Object(out), block),
        });
    });
    for row in entries {
        // At once, as in `prompt`.
        let (run, d) = (run.clone(), d.downgrade());
        row.connect_entry_activated(move |_| {
            run();
            if let Some(d) = d.upgrade() {
                d.close();
            }
        });
    }
    d.connect_response(None, move |_, r| {
        if r == "run" {
            run();
        }
    });
    d.present(Some(&w.ui.window));
}

fn call_action(w: &Rc<Win>, s: &mut State, name: String, args: Value, block: Option<String>) {
    let mut p = json!({"name": name, "args": args});
    if let Some(b) = block {
        p["block"] = json!(b);
    }
    run_on_server(w, s, p);
}

fn run_on_server(w: &Rc<Win>, s: &mut State, mut p: Value) {
    w.call(s, "action.run", p.clone(), move |w, s, r| match r {
        Err(e) if Client::is_unknown_parameter(&e, "block") => {
            p.as_object_mut().unwrap().remove("block");
            run_on_server(w, s, p);
        }
        Err(e) => w.toast(s, &format!("{}: {}", p["name"].as_str().unwrap_or(""), e.message)),
        Ok(_) => {}
    });
}
