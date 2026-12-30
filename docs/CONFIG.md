# Configuration

Everything is in one Lua file, `~/.config/hearth/config.lua` (Lua 5.4). It is
read when the server starts and on `hearth config reload` (or "Reload
Configuration" in the palette). A file with an error changes nothing: the
settings from before stay. `hearth config show` prints what is in force and
lists mistakes under `diagnostics`.

A window on another host uses the keys, hosts, font and colors of the computer
you sit at. History, directories and actions are the other host's.

## Settings

```lua
hearth.set{
  font = "JetBrains Mono 11",
  history = 50000,
}
```

| Setting | Default | Meaning |
| --- | --- | --- |
| `font` | the desktop's monospace font | family and size, `"JetBrains Mono 11"`; one that is not installed gives the monospace font |
| `foreground`, `background` | follow the light or dark style | `"#rrggbb"` |
| `palette` | VTE's | 16 colors `"#rrggbb"`: black, red, green, yellow, blue, magenta, cyan, white, then the bright ones |
| `history` | `10000` | lines of scrollback per terminal, up to 1000000. A window that is opened again shows the newest 12 MB of them, `hearth capture --history` too |
| `default_cwd` | your home | directory of new terminals that are not given one, `"~/projects"` |
| `restore` | `true` | after a restart, open the saved sessions, tabs and splits with new shells |
| `restore_text` | `false` | also show what was on them, the newest 4 MB of each. It is written to `~/.local/state/hearth/text` when the server stops and deleted when it starts, so leave it off if terminals show secrets. When the server starts with a mistake in this file, text that was saved is shown and stays there, and nothing new is written until the mistake is gone |
| `action_timeout_ms` | `10000` | how long an action may run |
| `listen` | `{}` | addresses for tailnet access, `{ "tcp:100.64.0.1:7701" }` |
| `allow` | `{}` | tailnet logins that may connect. Empty: nobody |
| `whois` | `"tailscale"` | program that names a tailnet peer (`PROGRAM whois --json ADDR`) |

`listen` and `allow` take effect on reload. A login taken off `allow` is
disconnected; an address taken off `listen` only takes no new connections. Font and colors also change on reload, except in
a window opened with `--host`, which reads them when it opens and when you
choose Reload Configuration there. `history` is for terminals started after it.

## Keys

`hearth.bind(KEYS, ACTION, { args = {...}, mode = "..." })`. The last part can
be left out.

```lua
hearth.bind("ctrl+shift+g", "split-right")
hearth.bind("ctrl+a c", "new-tab")                -- one after the other
hearth.bind("ctrl+shift+l", "send-text", { args = { text = "clear\n" } })
```

- Modifiers: `ctrl`, `shift`, `alt`, `super`.
- Keys: a character, or `return` (`enter`), `tab`, `escape`, `space`,
  `backspace`, `delete`, `insert`, `home`, `end`, `pageup`, `pagedown`, `left`,
  `right`, `up`, `down`, `plus`, `minus`, `comma`, `period`, `f1` to `f12`.
- A binding for the same keys replaces the built-in one, and so does one that
  starts with them.
- `H` alone is Shift and h. Behind a modifier capitals do not count: write
  `alt+shift+h`, as `alt+H` is Alt and h. With characters that are not letters
  Shift is not written: `ctrl+!`, not `ctrl+shift+1`.
- With a layout without Latin letters, the letter in the same place counts.

A mode is a set of keys that work until you leave it (Escape, or `exit-mode`).
With `exclusive`, all other keys do nothing meanwhile.

```lua
hearth.mode{ name = "resize", exclusive = true, bindings = {
  h = "grow-left", l = "grow-right", k = "grow-up", j = "grow-down",
} }
hearth.bind("ctrl+shift+r", "enter-mode", { args = { mode = "resize" } })
```

## Built-in actions

For `hearth.bind`, the command palette and, when remote control is on,
`hearth api call client.action '{"action":"zoom"}'`.

| Action | Built-in keys | |
| --- | --- | --- |
| `new-tab` | `ctrl+shift+t` | in the directory of the current pane |
| `new-window` | `ctrl+shift+n` | with a new session |
| `new-session` | | in this window |
| `split-right`, `split-down` | `ctrl+shift+d`, `ctrl+shift+e` | |
| `split-left`, `split-up` | | |
| `close-pane` | `ctrl+shift+w` | asks when a program is running |
| `close-tab` | | asks |
| `zoom` | `ctrl+shift+z` | one pane fills the tab, and back |
| `balance` | | the same area for every pane |
| `focus-left`, `focus-right`, `focus-up`, `focus-down` | `alt+left`, `alt+right`, `alt+up`, `alt+down` | |
| `grow-left`, `grow-right`, `grow-up`, `grow-down` | | move the divider that way |
| `next-tab`, `prev-tab` | `ctrl+pagedown`, `ctrl+pageup` | also Ctrl+Tab, Ctrl+Shift+Tab, and Alt+1 to Alt+9 for one tab (Alt+0 is the tenth). With a single tab, programs get those. To give one to programs: `hearth.bind("alt+1", "send-keys", { args = { keys = { "M-1" } } })` |
| `rename-tab`, `rename-session` | | ask for a name, or take `{ name = "..." }` |
| `switch-session` | `ctrl+shift+s` | choose from a list |
| `switch-session-to` | | `{ session = "work" }` |
| `copy`, `paste` | `ctrl+shift+c`, `ctrl+shift+v` | |
| `select-all` | | |
| `find` | `ctrl+shift+f` | in the scrollback; takes `{ text = "..." }` |
| `font-bigger`, `font-smaller`, `font-reset` | `ctrl+plus`, `ctrl+minus`, `ctrl+0` | |
| `take-size` | | make the terminal the size of this window, when another one also shows it |
| `command-palette` | `ctrl+shift+p` | |
| `reload-config` | | |
| `toggle-remote-control` | | let `client.action` drive this window |
| `reconnect` | | now, not at the next try; also when the link seems to be up |
| `enter-mode` | | `{ mode = "resize" }` |
| `exit-mode` | | |
| `send-text` | | `{ text = "ls\n", paste = false }` |
| `send-keys` | | `{ keys = { "C-c", "Up", "Enter" } }` |

## Your own actions

An action shows in the palette, can be bound to keys, and runs from scripts
with `hearth action run NAME key=value`. The app asks for `args` in a form when a
required one is missing.

```lua
hearth.action{ name = "dev", title = "Dev layout",
  args = { { name = "dir", type = "string", required = true } },
  run = function(a)
    local s = hearth.api.session_create{ name = "dev", cwd = a.dir }
    hearth.api.block_split{ block = s.block, direction = "right", cwd = a.dir,
      command = { "npm", "run", "dev" } }
  end }
hearth.bind("ctrl+shift+m", "dev")
```

This one makes a session, which is then in the list of Ctrl+Shift+S; the window
stays where it is.

A `command` is started as it is, with the `PATH` of the server, which is that
of your login. A program that only your `.bashrc` puts there (nvm, pyenv) needs
`shell = "interactive"`, or `hearth run --shell interactive -- npm test`.

To end an action early, use `return`. `os.exit()` is an error here: the action runs
in the server.

The second argument of `run` says where it was asked for: `ctx.block`,
`ctx.window` and `ctx.session` are the terminal in use in the app, or the one
`hearth action run` was typed in. They are `nil` when there is none.

```lua
hearth.action{ name = "htop-here", title = "htop below", run = function(_, ctx)
  hearth.api.block_split{ block = ctx.block, direction = "down", command = { "htop" } }
end }
```

- Argument types: `string`, `number`, `integer`, `boolean`.
- `hearth.api.session_create{...}` is `hearth.call("session.create", {...})`.
  `hearth api list` and `hearth api describe METHOD` show them all.
- `hearth.client_action(ACTION, ARGS)` runs a built-in action in the windows
  that allow remote control.
- `hearth.log(TEXT)` writes to the server's log
  (`journalctl --user -u hearth`).
- Except for `hearth.log`, the calls only work inside `run`, not while the
  file loads. `hearth.set`, `bind`, `mode`, `host` and `action` are the other way
  round.

## Other computers

```lua
hearth.host{ name = "box", address = "ssh:me@box" }
```

They appear in the session menu. Addresses: `ssh:DEST` (Hearth has to be
installed there), `tcp:HOST:PORT` (its `listen`), `unix:PATH`.

## Programs that report what they do

A tab shows a spinner, a check mark or a warning for the program in it, and
one that needs you causes a notification while you look elsewhere.

`hearth agent setup` tells Claude Code and Codex how to use `hearth` and to
report this way. It leaves out the one whose folder does not exist, unless
`--agent` names it; `--dry-run` shows the changes, `hearth agent remove` takes
them out. Any script can do it:

```sh
hearth agent status working -m "Running tests"
hearth agent status blocked -m "Deploy to production?"
hearth agent status done
```

States: `idle`, `working`, `blocked`, `done`, `error`. The command only works
in a Hearth terminal itself. Inside ssh, print what it would:
`printf '\033]7501;state=done\033\\'`. The older `OSC 9` and `OSC 777`
notifications work too.

A program that is stopped cannot take back `working` or `blocked`. The next
prompt does, if the shell marks it (`OSC 133;A`), as bash does with systemd 257
or newer. For zsh, add to `.zshrc`:

```sh
precmd() { print -Pn '\e]133;A\a' }
```

## Clipboard and mouse

A program can put text in the clipboard (OSC 52), as editors do over ssh. The
one in view does so at once and the window says it. For one in another tab, or
with the window behind others, the window asks first, with a Copy button. From
another session nothing is copied.

Programs get the mouse in the SGR format (mode 1006), which they use with the
usual `TERM`. One that knows only the older format, as on some old far machines
or with `TERM` set by hand to `screen-256color`, gets no clicks.
