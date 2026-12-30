# Parity ledger

Status is one of: `verified` (an automated test passed on Ubuntu 26.04),
`implemented` (code exists but the required evidence is missing),
`unimplemented`, `different` or `unknown`. Test names refer to
`crates/hearthd/tests/e2e.rs` unless noted. Nothing here was compared
against a real Rex installation.

| ID | Behavior | Status | Evidence / gap |
| --- | --- | --- | --- |
| P01 | Open locally, no config/accounts | verified | CLI: `p01_cli_autostarts_a_personal_server_offline`. GUI: `gui_p01_first_launch_starts_a_server_and_gives_a_working_terminal` (no server, no config: the app starts one, makes a session, typing works) |
| P02 | Server owns programs | verified | `p02_client_exit_and_crash_keep_the_same_process`; GUI: `gui_p02_p03_…` kills the app (SIGKILL) and checks the same PID keeps running. `each_terminal_has_a_systemd_scope` (skipped without a user manager). What is typed as a session ends reaches no other: `gui_what_is_typed_when_a_session_ends_goes_to_no_other` |
| P03 | Terminal state survives reattach | verified (model: full; VTE: text) | Server model: `model_tests.rs` splits fixtures at every byte offset, and replays output recorded from vim, less, nano, whiptail, a `git log` pager and a progress bar (`tests/corpus/`, re-made by `record.sh`) attaching at 150 seeded random points each; text, colors, attributes, links and history must match. Random input never panics the parser, the model or the frame decoder. VTE: `gui_p02_p03_…` and `gui_p03_recorded_programs_…` compare the widget's text with the server's, live and after the app reopens (also mid-vim). **Colors and attributes inside VTE are not compared**, only text Looks besides the text: `the_cursor_has_the_shape_a_program_chose`; pictures of 31 points in recorded programs and 158 small cases were compared with plain VTE by hand (known differences: blink, overline, colors given by name, and the cursor on an empty line of an editor whose background is the opposite of the desktop's style, which is hard to see until that line is drawn again). |
| P04 | Sessions and tabs | verified | API: `p04_p05_structure_ids_and_layout`. GUI: `gui_p04_p05_…`: new tab, tab order/rename/close made by another client show up |
| P05 | Split panes | verified | API test above. GUI: `gui_p04_p05_…`: splits, PTY size = widget size, divider drag sent as a ratio, ratio set elsewhere moves the divider, zoom. The drag is driven through the divider's position (same signal path as a mouse drag), not real pointer events |
| P06 | Independent interaction | verified | Scrollback and selection live in each client's own VTE; the server keeps none per viewer (`p06_p07…`). `gui_text_selected_while_a_program_prints_stays_selected` drags at the speed of a hand. `gui_p06_…` runs two apps on one session: scrolling one and selecting in the other leaves both views alone. 35 actions in twelve states of the window, 201 cells (`gui_every_action_…`, a table): what it does, who has the keyboard after it, app and server agree. |
| P07 | Geometry ownership | verified | `p06_p07_size_ownership_and_independent_viewers`; GUI: `gui_p07_…` (another viewer takes the size, the pane says so, typing takes it back) |
| P08 | Multiple hosts | verified (two local servers) | `p08_two_servers_route_to_the_right_host_via_proxy_transport`; the app's `--host` with the proxy transport is used by `gui_p10_…`. A real ssh connection (to another account on the same machine, in a container): `packaging/test-install.sh`, including starting the server there and exit code 7 when ssh is cut. Host switching from the session menu, there and back: `gui_p08_the_session_menu_switches_between_servers`. Two real machines: **untested** |
| P09 | Tailnet access | implemented | `p09_tcp_identity_policy_with_stub_whois` with a **stub** whois. A connection from this machine's own address must come from our own uid (`/proc/net/tcp` lookup; unit-tested with fixtures, own-uid path exercised by `p09`; a real second account is refused in `packaging/test-install.sh`). Real Tailscale not installed: **unverified** |
| P10 | Sleep/network reconnect | verified (link loss) | `resume_within_window_and_fresh_attach_after`, `slow_viewer_is_cut_loose…`; GUI: `gui_p10_…` cuts the app's link: banner, automatic reconnect, output made meanwhile arrives by resume, unacknowledged input is reported on the pane and not replayed. `gui_a_full_screen_program_is_whole_after_a_lost_connection`: over a slow link, with the banner taking rows meanwhile. `gui_p10_a_terminal_used_at_another_size_meanwhile_…`: used from a smaller window while the link was down. `gui_p10_reconnect_works_…`: asked to on a silent link and during a try that hangs. Laptop sleep / network switch between two machines: **untested** `gui_a_paste_into_a_slow_link_does_not_stop_the_window` |
| P11 | CLI and JSON | verified | `p11_p13_cli_json_capture_wait_and_exit_codes`, `p04_p05…` (`ls --json`) |
| P12 | Introspection | verified | `p12_every_described_method_exists_and_validates` |
| P13 | Capture and events | verified | text/html/vt capture; `p13_events_are_ordered_and_bootstrap_is_atomic` |
| P14 | Lua actions/config | verified | Server: `p14_lua_config_actions_reload_and_errors`, `p14_lua_scripts_drive_a_live_server_with_events`. App: `gui_p14_…`: chord sequences (pending prefix shown), exclusive mode, config action on a key, palette filter and run, action with typed args, failed reload keeps bindings; keymap unit tests. Most tests inject keys at the keymap (`test-key`); `gui_real_key_presses_…` and `gui_real_shortcuts_and_mouse_clicks` send real key, compose and mouse events through the display (focus by click, selection, copy, Ctrl+click on a link, context menu, new tab), and `gui_the_window_by_hand` and `gui_dialogs_tabs_and_menus_by_hand` and `gui_every_default_shortcut_by_hand` the rest: every default shortcut, wheel, mouse reports to programs, palette, divider, middle-click paste, a context menu entry, Escape on a close question, typing into the rename and argument dialogs, tab keys. `gui_the_header_by_mouse` clicks the header, closes a tab and drags one. No input method (ibus) was used. `gui_p14_the_argument_form_…` fills in the argument form, cancels it and runs it |
| P15 | Agent integration | verified | `p15_agent_setup_is_idempotent_and_reversible` (also upgrading an older setup), `agent_setup_leaves_out_what_is_not_installed`, `p15_cli_inside_a_terminal_targets_its_own_block`, `agent_status_hook_reports_on_its_own_tab_and_is_silent_elsewhere`. A live Claude Code session was watched reporting idle → working → done on its own (OSC 7501, app `claude-code`), so no status hooks are installed for it; `hearth agent status` is there for agents without native support |
| P16 | Program status | verified | `osc7501.rs` unit tests, `p16_osc7501_records_and_prompt_lifetime`; GUI: `gui_p16_…`: tab spinner/indicator, pane status, bell marks a hidden tab, notification for a hidden blocked pane naming the agent and its message, OSC 52 reaches the clipboard, from a hidden pane only after a question (`gui_a_program_nobody_looks_at_asks_before_it_copies`); OSC 9 and OSC 777;notify from a hidden pane become notifications (`gui_p16_osc_9_and_777_notify_for_a_hidden_pane`). **Seen by the user on GNOME Wayland** (2026-11-07): tab spinner and warning/done/error icons, and GNOME showed the notifications. Clicking a notification: `gui_p16_a_clicked_notification_goes_to_the_terminal_in_any_session` makes the D-Bus call GNOME makes, on a private bus; a click on a real desktop is **untested** |
| P17 | Native UI polish | implemented | libadwaita header bar, tab bar, command palette, toasts, reconnect banner, context menu, light/dark terminal colors, desktop entry and icon. Tested only on GTK Broadway (headless). **Not reviewed on a GNOME Wayland or X11 session, no accessibility review** |
| P18 | Advanced terminal features | implemented | VTE renders truecolor, OSC 8 links and plain web addresses (Ctrl+click), mouse modes; snapshots carry them. The mouse reaches a program that asks for the SGR format (mode 1006), as all do with the usual `TERM`; not one that knows only the old format. Inline graphics are not supported. No dedicated test |
| P19 | Service upgrades | verified (simulated) | `packaging/test-package.sh`: binaries replaced the way dpkg does while a packaged server runs; programs keep running, the new CLI talks to the old server, a restart brings the layout back with new processes; `server_stop_ends_programs_but_keeps_the_layout`. `packaging/test-install.sh` installs and removes the package with `apt` in a clean Ubuntu 26.04 container; a real `apt` upgrade from 0.1.2, with a server running, and back were run by hand in a container: the program lives on, the new CLI drives the old server, and the layout survives both ways. The 0.1.2 app on the new server and the new app on a 0.1.2 server were driven through typing, tabs, splits, rename, zoom and actions, also by hand |
| P20 | Distribution | implemented | `packaging/build-deb.sh` builds `dist/hearth_<version>_amd64.deb` (deps from `dpkg-shlibdeps`, user unit, desktop entry, icon, license notices); `test-package.sh` checks it, `test-install.sh` installs and uses it in a clean container |

GUI tests run the real `hearth-app` on a headless GTK Broadway display
(`crates/hearth-app/tests/gui.rs`). They drive it through remote control and
read its state, including the VTE widgets' text, from a probe file. That
probe and the `test-*` actions exist only when `HEARTH_APP_PROBE` is set.

## Known differences and gaps (not hidden)

- **Different:** the protocol is our own (`hearth.v1`); there is no Rex wire
  compatibility.
- **Different:** snapshots are VT-sequence serialization, not Ghostty
  `GHOSTSNP`. History is sent before first paint; there is no two-step
  READY/history load.
- **Not restored on attach:** character sets (G0–G3), the saved-cursor
  origin-mode flag, and the title stack. The kitty keyboard
  protocol is not offered (VTE cannot send its keys).
- The server's emulator and VTE were compared by hand on thousands of random
  screens. What a reattach shows is what the server has; the two still differ
  live in rare cases (half of a wide character overwritten, erasing or a bare
  line feed right after a line that fills the row exactly; and on a resize,
  blanks at the end of a line, or an erase at the end of a full one).
- **Approximation:** after a PTY resize, the emulators of viewers that are
  not the owner reflow independently. Re-attaching gives exact state again.
- The app attaches a pane the first time it is shown, so panes in tabs that
  were never opened receive no output (their status, bell and exit events
  still arrive).
- No shared/login server modes, no PAM gateway, no embedded Tailscale, no
  floating layers, no block plugin API.
- Memory (`packaging/soak.sh`, 15 terminals x 5 MB x 20 cycles, release
  build): threads and open files return to baseline after every cycle;
  resident memory with everything closed levels off at about 80 MB, the
  list of the last 256 closed terminals. The longest soak was 100 minutes
  with the app open (app 44 MB, server 41 MB, both flat).
- Other distros: built from source and tested in containers, headless. Debian 13
  and Fedora 45 pass everything. On Ubuntu 24.04 the three tests that close a dialog
  (`gui_p14_bindings_...`, `gui_p14_the_argument_form_...`, `gui_every_other_action_...`) fail: with its GTK
  4.14 dialogs do not close on the headless display. The same steps work there
  on X11 (Xvfb). No desktop session was tried on any of them.
- 80 terminals at once were tried by hand (22 MB idle, 66 ms to open one, 4.5 s
  to restore all), hours of use were not.
- The app against a broken server: `gui_p08_the_app_survives_a_server_that_talks_nonsense`
  sends real traffic with odd values in it. `HEARTH_TEST_SEED` picks others.
- No survival guarantee across logout: it depends on systemd lingering and
  is untested.
- Another OS user is kept out by the private socket directory
  (`packaging/test-install.sh`). The `SO_PEERCRED` check behind it is untested.
