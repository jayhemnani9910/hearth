# Architecture decisions

## D1. Supported platform

Ubuntu 26.04 LTS (resolute), amd64, GNOME on Wayland. This is the only
configuration the project is built and tested on. Other Linux distributions
and X11 sessions are expected to work but are untested.

## D2. Language and terminal engine

- **Rust** for the server, CLI, and desktop client (toolchain 1.94).
- **Server terminal model: `alacritty_terminal` 0.26 (Apache-2.0).** It keeps
  both screens, the history and the modes, and it answers terminal queries
  (DA, DSR/CPR, DECRQM, colors), which makes it the single source of
  replies. The kitty keyboard protocol is off: VTE turns keys into bytes and
  cannot encode kitty keys, so the query goes unanswered.
- **Desktop terminal widget: VTE (GTK4, LGPL-3.0)** via the `vte4` crate,
  inside a GTK4 + libadwaita application.

Rejected for now:

- The Ghostty fork / libghostty-vt path. It needs Zig 0.17 (not installed),
  its snapshot format is marked unstable, and on GTK a custom renderer would
  have to be written.
- A webview client, which changes the native experience.

Consequence: the snapshot format is **our own VT-sequence serialization**
(see `crates/hearthd/src/model.rs`), not the Ghostty `GHOSTSNP` codec. It is
restored by feeding bytes to any VT emulator. Fidelity is enforced by tests
that restore a snapshot into a fresh model, continue both with the same
bytes, and require identical state. The tests split at every byte offset.

## D3. Process and ownership model

- `hearthd` is a per-user server: one process per user. It owns sessions,
  windows (tabs), split layouts and blocks.
- A block owns a PTY, its child process, the canonical model, and a 4 MiB
  output ring.
- PTY output is drained with zero viewers attached.
- Clients only view and send input. Closing or killing a client never closes
  a PTY.
- Children get `setsid` and a controlling TTY, and are reaped by a waiter
  thread.
- Killing a block sends `SIGHUP` to its process group, then `SIGKILL` after
  3 s.
- A closed block releases its PTY, writer thread, output ring and
  scrollback. The last 256 stay listed with their exit status and last
  screen, for `block.info` and `terminal.wait`.
- Memory: a live terminal costs up to about 23 MB (4 MiB ring plus 10,000
  lines of history at 80 columns). `packaging/soak.sh` measures memory,
  threads and files across open/flood/close cycles. glibc is limited to two
  memory pools, so memory freed by closed terminals is reused.
- A panic in one block's reader closes that block only; locks recover from
  poisoning (`sync.rs`).

## D4. Snapshot / stream boundary

- Output enters one ordered stream per block. A byte segmenter holds back
  unfinished UTF-8 characters and escape sequences.
- The model only consumes complete pieces, so a snapshot is exact at
  `applied()`.
- Attach happens under the block lock and does three things in order:
  1. sends `Snapshot(offset=S)`;
  2. sends the ring bytes from `S` to the end;
  3. registers the viewer.
- Nothing can interleave with those steps, so every byte after `S` is
  delivered exactly once.
- The emulator keeps the primary screen to itself while the alternate one is
  shown. A snapshot has it swap the two for a moment.
- An escape string over 3 MiB is dropped up to its end. Its start is gone, so a
  snapshot taken inside one is followed by the start of a string that nobody
  knows, which swallows the rest in the viewer too.

## D5. Reply authority

The server model answers queries. Clients strip query sequences before they
reach their local emulator (`hearth_core::scan::QueryFilter`), so an
attached client can never send a second answer.

## D6. Geometry ownership

- One PTY has one size.
- The owner's preferred size wins. A client becomes owner when it first
  reports a size for an unowned block, when it types, or through
  `block.own take`.
- Resize requests from other viewers are recorded but not applied, so
  ping-pong cannot happen.
- When the owner disconnects, ownership passes to another viewer that has a
  preference.
- Resize notices travel in stream order with the terminal data.

## D7. Protocol

- `hearth.v1` is our own protocol: length-prefixed frames carrying JSON
  control messages plus typed binary data, snapshot and input frames, over a
  single stream (see `PROTOCOL.md`).
- It is not wire-compatible with Rex.
- One stream works over a Unix socket, over TCP, and over `ssh host hearth
  proxy`.

## D8. Remoting

- **Local:** Unix socket in `$XDG_RUNTIME_DIR/hearth` (directory 0700,
  socket 0600). The peer uid is checked with `SO_PEERCRED`.
- **SSH:** the client runs `ssh -T host hearth proxy`, so SSH is the
  authentication.
- **Tailnet:** an opt-in TCP listener (`hearth.set{listen=…, allow=…}`).
  - Identity comes from `tailscale whois` for the peer address, never from
    anything the peer sends.
  - An empty allow list admits nobody.
  - Embedded Tailscale is not implemented.

## D9. Persistence

- Layout is saved atomically to `$XDG_STATE_HOME/hearth/state.json`
  (schema 1), and the previous version is kept as `state.prev.json`. A damaged
  file is put aside as `state.json.bad` and the previous one used. While saving
  fails, `hearth server status` says why. A server
  holds `lock` next to it; a second one with the same directory does not
  restore or save.
- After a server restart the layout comes back with **new** shells in the
  saved directories, labelled `restored_from`. Commands are not re-run, so
  command lines and titles are not saved (they can hold secrets).
- What terminals show can hold secrets too, so it is only kept with
  `restore_text`: written on a clean stop (files 0600 in `text/`), deleted at
  the next start.
- A state file with a newer schema is neither loaded nor overwritten.
- The guarantee for running programs is that they survive client exit and
  disconnects while the server lives. Programs do not survive a server
  restart.

## D10. Configuration and automation

- `config.lua` (Lua 5.4, vendored through `mlua`) declares bindings, modes,
  actions, hosts and settings. Live API calls are refused while it loads.
- Action callbacks run on a dedicated Lua thread with an instruction-count
  timeout.
- The API registry (`crates/hearthd/src/api.rs`) is the single source for
  dispatch, self-description, schema validation and Lua bindings.

## D11. Desktop client

- All windows of a user are one process, which owns the D-Bus name GNOME calls
  when a notification is clicked. Starting `hearth-app` again opens a window
  in it. With another server in the environment (tests) it stands alone.
- Keys, hosts, font and colors come from this computer's config, also in a
  window on another host. That server is not trusted: it cannot set keys, name
  commands to run or, unless remote control is on, drive the window.
- One app window holds one connection to one host and shows one session.
  Tabs are server windows; splits are `GtkPaned`s built from the layout tree.
  Pane widgets are kept and reparented when the layout changes.
- The window reacts to `session.changed`; it does not keep its own copy of
  the layout. Divider drags are sent as ratios (`layout.set_ratio`).
- A pane attaches once it is laid out, so the attach carries its real size.
  A snapshot is fed into a VTE grid of the snapshot's size; if the widget is
  a different size, VTE then resizes it like any terminal.
- Query sequences are stripped before bytes reach VTE (D5); keystrokes leave
  through VTE's `commit` signal in order.
- On link loss the window shows a banner, reconnects with backoff and resumes
  each pane from its offset. Input that was not acknowledged is reported on
  the pane and is not resent.
- Remote control (`client.action`) is off unless the app is started with
  `--remote-control` or it is enabled from the menu.

## D12. Packaging

- A `.deb` built with `dpkg-deb` (`packaging/build-deb.sh`). Library
  dependencies come from `dpkg-shlibdeps`.
- It ships a systemd **user** unit, `hearth.service`. The clients start it
  on demand; it is not enabled globally. The maintainer scripts do not touch
  user sessions; after an upgrade they print how to restart.
- Restarting the server ends its programs; the layout comes back (D9).

## D13. GUI tests

- The real app runs on a headless GTK Broadway display against a real
  server.
- Tests drive it with `client.action`. They read its state, including VTE
  text, from a JSON probe file.
- The probe and the `test-*` actions exist only when `HEARTH_APP_PROBE` is
  set.

## D14. One systemd scope per terminal

- systemd ends a whole service when one of its processes runs out of memory
  (`OOMPolicy=stop`, the default), and `systemd-oomd` ends whole cgroups. With
  all shells in the server's, one build could end every terminal.
- The server asks the user manager for a scope (`busctl`, no D-Bus library)
  while the new process waits, so nothing it starts is left behind. Without a
  user manager, or when it does not answer in a second, nothing changes.
- In a service, the scopes are bound to it: stopping `hearth.service` ends the
  programs as before, after the server has saved the layout. A restart does not
  reach bound scopes, so the server ends them itself when it stops.
- The server stops a scope itself when its last program has ended. The manager
  would, but not when the user's inotify watches have run out.
- **One pane has the keyboard, one list has the notifications.** `Win.here` is
  the pane in use: `go` when someone chooses one, `keep` when panes or tabs
  change, and only `give` moves the keyboard to a terminal. What is typed goes
  to `here`, or waits while a new pane is on its way. All windows on a server
  share one `Desk`: the first window to hear of something speaks for all, and
  the desktop shows what nobody has seen. Two random walks in `gui.rs`
  check both rules after every step (`WALK=seed,steps` for longer ones).

## Dependencies (pinned in Cargo.lock)

| Crate | Why | License |
| --- | --- | --- |
| alacritty_terminal 0.26 | server terminal model | Apache-2.0 |
| mlua 0.12 (lua54, vendored) | config/actions/scripts | MIT (Lua: MIT) |
| serde, serde_json (preserve_order in CLI) | protocol, settings edits that keep key order | MIT/Apache-2.0 |
| base64 | OSC 7501 text | MIT/Apache-2.0 |
| libc | PTY, signals, credentials | MIT/Apache-2.0 |
| gtk4 0.11, libadwaita 0.9, vte4 0.10 | desktop app | MIT bindings; GTK/libadwaita/VTE LGPL |
