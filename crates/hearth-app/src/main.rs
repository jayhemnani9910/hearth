//! Hearth desktop app: GTK4 + libadwaita + VTE client for hearthd.

mod actions;
mod keymap;
mod palette;
mod win;

use adw::prelude::*;
use gtk::gio;

const HELP: &str = "usage: hearth-app [--host TARGET] [--session NAME|ID] [--remote-control]

  --host TARGET     local (default), ssh:user@host, tcp:ADDR:PORT, unix:PATH
  --session NAME    show this session (default: the first one; one is created if none exist)
  --remote-control  let `hearth api client.action` drive this window";

const CSS: &str = "
.hearth-pane-header { padding: 2px 8px; font-size: 0.85em; background: alpha(@window_fg_color, 0.05); }
.hearth-pane.focused .hearth-pane-header { background: alpha(@accent_bg_color, 0.25); }
.hearth-status.blocked { color: @warning_color; }
.hearth-status.error { color: @error_color; }
.hearth-status.working { color: @accent_color; }
.hearth-status.done { color: @success_color; }
.hearth-status.idle { color: alpha(@window_fg_color, 0.5); }
";

fn main() {
    let mut args = vec![];
    for a in std::env::args_os().skip(1) {
        let Ok(a) = a.into_string() else { usage() };
        match a.as_str() {
            "--version" => {
                println!("hearth-app {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "-h" | "--help" => {
                println!("{HELP}");
                return;
            }
            _ => args.push(a),
        }
    }
    let Some(opts) = parse(&args) else { usage() };
    if let Err(e) = win::target_for(&opts.host) {
        eprintln!("hearth-app: {e}");
        std::process::exit(2);
    }
    // One process for all windows: it owns the name GNOME calls when a
    // notification is clicked. A window on another server (tests, a build tried
    // by hand) must not end up in it.
    let mut flags = gio::ApplicationFlags::HANDLES_COMMAND_LINE;
    if !hearth_core::paths::is_default_server() {
        flags |= gio::ApplicationFlags::NON_UNIQUE;
    }
    let app = adw::Application::builder().application_id("dev.hearth.Hearth").flags(flags).build();
    app.connect_startup(|_| {
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        if let Some(d) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(&d, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
    });
    let focus = gio::SimpleAction::new("focus-block", Some(gtk::glib::VariantTy::STRING));
    focus.connect_activate(|_, v| {
        if let Some(t) = v.and_then(|v| v.get::<String>()) {
            win::focus_from_notification(&t);
        }
    });
    app.add_action(&focus);
    // Also called for each later `hearth-app`, with its arguments.
    app.connect_command_line(|app, cl| {
        let args: Vec<String> = cl.arguments().iter().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
        if let Some(o) = parse(&args) {
            win::Win::new(app, o);
        }
        gtk::glib::ExitCode::SUCCESS
    });
    // Asked for over D-Bus, without arguments.
    app.connect_activate(|app| {
        if let Some(o) = parse(&[]) {
            win::Win::new(app, o);
        }
    });
    // The environment is this process's, not that of the one with the windows.
    let mut argv = vec!["hearth-app".to_string(), "--host".into(), opts.host];
    argv.extend(args);
    app.run_with_args(&argv);
}

/// The options of one window, or None when they make no sense.
fn parse(args: &[String]) -> Option<win::Options> {
    let mut opts = win::Options { host: std::env::var("HEARTH_HOST").unwrap_or_else(|_| "local".into()), session: None, remote_control: false, new_session: false, config: serde_json::Value::Null };
    let mut args = args.iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--host" => opts.host = args.next()?.clone(),
            "--session" => opts.session = Some(args.next()?.clone()),
            "--remote-control" => opts.remote_control = true,
            _ => return None,
        }
    }
    Some(opts)
}

fn usage() -> ! {
    eprintln!("{HELP}");
    std::process::exit(2)
}
