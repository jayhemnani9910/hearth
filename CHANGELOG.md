# Changelog

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added

- Find in the scrollback with Ctrl+Shift+F.
- Builds with VTE 0.76, so also on Ubuntu 24.04, Debian 13 and Fedora 45.
- `font`, `foreground`, `background` and `palette` settings in config.lua.
- `restore_text = true` in config.lua brings back what terminals showed after the server is restarted.
- The package completes `hearth` commands, options and terminal ids in bash.
- Ctrl+click opens web addresses in plain text too, not only links a program marked (OSC 8). A program that uses the mouse does not get that click.
- Files dropped on a terminal are typed as their paths.
- Actions in config.lua are told which terminal, tab and session they were run in (`ctx.block`, `ctx.window`, `ctx.session`).
- `hearth attach --detach KEY` sets the key that detaches, for programs that need Ctrl-].

### Changed

- When the last program of a session ends, the window no longer goes on to another session: what was typed next went to a shell or an agent there, and a second Ctrl+D closed it. It says that the session is closed; the others are in the session menu. The same when it ended while the connection was lost and there are others.
- A program in a terminal that is not in view no longer changes the clipboard by itself (OSC 52): the window asks, with a Copy button.
- `hearth agent setup` skips Claude Code or Codex when its folder does not exist, unless it is named with `--agent`.
- A damaged saved layout is put aside as `state.json.bad` and the one before it used, instead of never saving again. `hearth server status` says when the layout cannot be saved, and why.
- `hearth --host ssh:…` ends with 7 (no server) when ssh fails, not with 6 (rejected).
- In config.lua, `true` or `false` in a `command` list and `block.own` from an action are errors; the first was dropped without a word, the second did nothing useful.
- Each terminal runs in a systemd scope of its own (`hearth-*.scope`), so systemd no longer ends the server and all other terminals when a program in one runs out of memory.
- Closing a pane asks first when a program is running in it.
- All windows are one process. Running `hearth-app` again opens a window in it.

### Fixed

- `tput init` and `tset` emptied the server's copy of the screen: the text was gone from `hearth capture`, and from the window when it was opened again.
- A steady block cursor, as nvim sets it, blinked after a window was opened again.
- A large paste into a terminal on a slow or dead link stopped all windows until it was sent.
- After a restart, shells that ended at once (a mistake in `.bashrc`) closed all restored tabs, and the saved layout was gone for good. Such a terminal stays open and shows what the shell said.
- With more than about 170 terminals (fewer with a low `ulimit -n`) no more could be opened, and those over the limit were lost on a restart.
- A `font` that is not installed gave a proportional font; now it gives the monospace one.
- After `less`, `vim` or `man`, a pane made narrower showed other rows than the server had, and others again when reopened.
- A command given a directory that does not exist, or one as `~/project` in an action's form, ran in the home directory without a word. `~/` works now, and a wrong one is an error.
- After a shell inside a shell (`fish` in `bash`) had ended, new tabs and a restart went on using its last directory.
- A "needs your attention" notification stayed on the desktop when the question was answered somewhere else or the terminal closed.
- The first letters typed right after opening the find bar were lost.
- What is typed right after "new tab", "split" or "focus left" goes to the pane meant, also when the
  server is far away: it went to the old one until the answer came. A second shortcut waits as well,
  and so do Alt+1 to Alt+0 and Ctrl+Tab. With the find bar in use, it went there.
  An action of your own is told the new pane too, not the old one.
- Enter ends a new name or an action's argument at once: letters typed right after it were added.
- `hearth kill -- b2` ended the terminal it was typed in. What follows `--` is an argument like any other.
- `hearth run -- make` typed in a directory that is gone ran in the home directory.
- A new tab opens at home when the directory of the old one cannot be entered, as after `sudo -s`: it failed.
- With the find bar left open, a tab that ended gave the keyboard to the wrong pane of the one before it.
- A message sent right before its terminal closed ("build finished") could be lost.
- A terminal could go on saying that it is blocked or working when its program had ended.
- What needs you while the connection is down is told once it is back.
- After a lost connection, the first letters typed in a tab not looked at since were lost.
- What is typed right after pasting no longer comes before what is pasted.
- The find bar keeps the keyboard when the session shown is closed from elsewhere: letters and Enter went into the shell of the next one.
- A second question in the same terminal, from another helper of an agent, was not told, or with the text of the first.
- A click on a notification goes to a window that shows that host, when the one named shows another by now.
- Closing the last window on a host takes its notifications away: nothing would have done so any more.
- An old error or "done" was told again each time another helper in the same terminal had been answered.
- After another viewer had sized a terminal, a shell showed other rows than the server had, and a menu drawn at the cursor came out in the wrong place.
- Two windows on a far host no longer take the size from each other without end when a program (vim, tmux) asks for focus reports.
- Pane → Take Size also shows the rows the server has, not only from the next key on.
- On a slow link, a program that prints many short lines no longer ends the connection again and again, and Ctrl+C after a lot of output is heard after about 8 s at 1 Mbit/s, not a minute.
- A server on another host stays stopped while a window is open on it, until Start it is pressed in one. `hearth --host ssh:… server stop` does not start one either, with the new version on that host.
- Web addresses longer than 64 characters are links again.
- After `ls` or other output with tabs and a split, fzf and others that ask for the cursor's place could draw over the wrong row.
- "Reconnect" also works while a link is silent, as after sleep, and while a try to connect has hung for 20 seconds. It did nothing then, for up to two minutes. Pressed just as the connection comes, it leaves that one alone.
- After a switch to another host, the banner went on about the one before.
- After a lost link, a window drew over the wrong rows when its size had changed meanwhile, or somebody had used the terminal at another size.
- When `hearth attach` ended, its last line and the prompt were written over old text.
- Rows copied from an editor came out as one line after its pane got another width. On a far host they still can, until the window is opened again: drawing the screen again would bring the whole history along.
- After a window was opened again, a line with a background color that had wrapped at the bottom was painted to the right edge, and copied with blanks at its end.
- After `hearth server stop --force` and Start it, all windows showed the first session: what was typed went into the wrong shell.
- When the service is stopped, programs can still save what they have, for 3 s with their terminal open, and the program a terminal was opened with for 3 s after it closed. One that ignores the hangup and waits for its terminal to close was killed instead, and one started from a shell got an error when it printed something meanwhile.
- Alt+3 with the third tab shown, or with no third tab, went to the shell, which then repeated the next letter. With more than one tab it does nothing now.
- A tab or pane chosen while the connection was away is the one shown when the window is opened again.
- `hearth-app --session NAME` says so when there is no such session. It showed another one without a word.
- A server started from inside tmux or screen no longer passes `TMUX` and `STY` on to its terminals, where tmux refused to start and `tmux kill-server` ended the one outside.
- Restarting the service, as an upgrade does, could take 90 s when the file watches of the user were used up.
- "Reload Configuration" in a window on another host also reloads this computer's config, which has the keys, font and colors.
- After `history` was made less, a terminal opened before showed less of its scrollback once a window showed it anew.
- `hearth.set`, `bind`, `mode`, `host` and `action` inside an action did nothing and did not say so.
- A key bound to `send-text` or `send-keys` left the view where it was when scrolled up.
- The arrows, Home, End, Insert and Page keys of the keypad were not known to key bindings.
- The warning of input that was not confirmed went away by itself in programs that ask for the focus or the mouse, and a move of the mouse was told as lost input.
- On the page without sessions Find took the keyboard for a bar that is not to be seen, and Close Tab and Rename Tab asked about the tab that had ended.
- What was typed right after a change of pane on a dead link was lost without a word.
- `hearth attach` did not end with its program while another terminal kept changing its title, as coding agents do.
- `hearth agent status` did nothing, without a word, when an agent ran it as a command of its own: those have no terminal, or another one.
- A window on a server that is still 0.1.3 tells every "done" and "needs you", also when one is the same as the last.
- The server's log had the whole line of a command that was given as one string, once it had ended and its pane was closed. It may hold a secret.
- With two windows on one terminal, moving the mouse over the other one gave the program that one's size, if it follows the mouse.
- With several windows on another host, one that heard late of a restart there could silence notifications for all of them.
- A directory that was missing when the server started, on a disk mounted later, was forgotten: its terminals opened at home from then on.
- A `default_cwd` reached through a link opened under the name behind the link, as did such a directory after a restart when the shell reports it.
- After a change of the letter size while a pane was zoomed the other panes kept their old number of rows and columns.
- An agent that was stopped or crashed kept "working" or "needs you" on its tab in the default bash of Ubuntu 26.04.
- What was typed before another host answered went to the "Sessions and hosts" button: Enter, also after Up or Tab, opened a menu, and the next line could make a new session.
- A large paste lost with the connection is reported like a short one.
- A tab is named after the pane you work in. After `hearth split -- CMD` it was called like CMD.
- `ctrl+shift+comma`, `ctrl+shift+period` and `ctrl+shift+minus` in config.lua are listed as mistakes, as `ctrl+shift+1` is. Where a period needs Shift, as on a French keyboard, `ctrl+period` works now.
- `hearth config reload` with an error in the file no longer lists the warnings of the file before.
- Bengali, Tamil, Malayalam and Kannada text, and soft hyphens, took less room on the server than in the window: opened again, the cursor was in the wrong place, and the line shown was not the one that ran.
- Text selected with the mouse while a program prints stays selected: it was gone with the next line, and Copy copied nothing.
- Tabs stay tabs when a window is opened again: a line copied from a Makefile came with spaces.
- Copy with nothing selected leaves the clipboard alone; it emptied it.
- After `cd proj && vim`, a split or new tab opens in `proj`, also when the shell reports its directory.
- An action that ran `hearth action run` or `hearth config reload` waited for itself, and no action or reload worked any more. The inner one fails now after `action_timeout_ms`.
- `os.exit()` in config.lua is an error. It ended the server, and all terminals with it.
- Less `history` in config.lua no longer cuts the scrollback of windows that are open.
- A tab without a title is named after its shell, not after a program that ran in it some time ago, and a session renamed to nothing gets a name again.
- A mistake in config.lua when the server starts no longer deletes the text saved by `restore_text`.
- `hearth wait --text` finds text that scrolled off the screen at once; it waited for ever.
- `hearth wait --text` finds text with a blank at its end, such as the prompt `$ `; it waited for ever.
- Tab completes `hearth` commands after `--host ssh:me@box`, `unix:…` and `tcp:…` too.
- Mistakes in the options of `hearth.bind` and a `listen` address without a port are listed by `hearth config show`, which shows `whois` and `action_timeout_ms` as well.
- `hearth new -c FILE` says that it is not a directory instead of opening at home, and a program not found in the server's `PATH` names `--shell interactive`.
- With two windows open, one could take back a question the other had just told about.
- After a pane had been smaller for a moment, `less`, `vim` or `nano` showed other rows than they should, and a shell was a few rows off from what the server had.
- A click on a notification now shows a pane that another one, zoomed, was hiding.
- A tab whose command had ended was called `b4` or the like. It keeps the name of the command.
- `hearth lua` runs scripts whose first line starts with `#!`.
- After a lost connection, `less` or `nvim` came back without the rows that the "Disconnected" banner had pushed out.
- After a dialog opened from the main menu, the keyboard stayed on the menu button instead of going back to the terminal.
- A notification stayed on the desktop when its tab was looked at but another pane there had the keyboard.
- Enter in the find bar ended the app when a script or another window had zoomed another pane over the one searched.
- Switching to another session could change which tab the one left had open.
- An action with a form ran on the pane shown when Run was pressed, not on the one it was opened for.
- A window opened again showed only the newest part of a long history, from 4 MB on and often just half of it (`history = 50000`); now up to 12 MB.
- After a program that uses an older way to the alternate screen (`less` with `TERM=rxvt`), a window opened again showed what was left of the program instead of the screen before it.
- With more tabs than fit, a window opened with the tab bar scrolled away from the tab it showed.
- The command palette ran the wrong entry when Enter came right after the last letter.
- A click on the tab that is shown already took the keyboard away from the terminal.
- What is typed into a new tab or pane in its first moments is no longer lost.
- `default_cwd` in config.lua understands `~`, and says so when there is no such directory.
- `hearth agent status` leaves the input of the script it is used in alone.
- `hearth server stop` names the option to stop anyway, and counts only programs that still run.
- `hearth ls` and error messages print control characters in names and folders as `�`, so a name cannot change the terminal it is listed in.
- `hearth server stop` just as the server was saving could lose the newest changes to the layout, or all of it.
- `hearth attach` passed a new window size on after up to a quarter of a second. What was printed meanwhile could end up in the wrong place.
- A notification could be missing when its program asked for attention while the app was connecting.
- After a program printed more than the app could show, some of its old output could stay on the screen or in the scrollback.
- Output that came just as a tab was split or its panes moved did not show until the program printed more.
- Focusing a pane that a zoomed one hides (`hearth focus`, Alt+arrow) gave the keyboard to a pane that could not be seen. It ends the zoom now.
- When the pane in use was swapped into another tab, no pane had the keyboard and shortcuts acted on the hidden tab.
- `hearth server stop` started a server that was not running, with all its saved shells.
- A missing value (`exit` of a running terminal, `zoom` of a tab without one) counted as true in Lua actions and scripts. It is `nil` now.
- `H` in a mode or after a prefix means Shift+h; it ran with the plain `h`, and `h` is what to write for that now.
- Key bindings that could never run: `ctrl+,`, `ctrl+.` and `ctrl+-`, and sequences that start with a built-in binding. Others that cannot work are listed by `hearth config show`.
- Numbers in `command` and `env` given by Lua or the API were dropped without a word.
- After closing a pane the keyboard went to the first pane of the tab, not to the one beside it.
- `hearth close-window NAME` did not wait until the programs had ended, and `session.closed` was sent twice.
- A client that took the size of a terminal it does not show kept it after it was gone.
- `hearth --json server start` prints JSON, `hearth ls` names the signal that ended a program, and `hearth lua` exits with 7 when the server is gone.
- No terminal opened when the program in `$SHELL` or the home directory was missing. The account's shell or bash, and `/`, are used then.
- The app never freed the memory and scrollback files of closed terminals, nor a closed window in which the command palette had been used.
- Clicking a notification did nothing on GNOME. It now shows the terminal, also when that is in another session or tab.
- A program that needs attention in a session no window shows now causes a notification.
- Opening a tab with several panes full of history over a slow link dropped the connection, again and again.
- A remote server's config.lua no longer replaces the key bindings of this computer: it could bind a plain key to paste.
- A window opened with `hearth-app --host` had neither this computer's key bindings nor its colors and host list.
- A window obeyed actions sent by a remote server also when remote control was off, so a hostile one could have it paste the clipboard.
- A failed connection says why ("Permission denied (publickey)"), and a host that never answers is given up on.
- A program's output could end the app and all its windows: text to copy, or a status message, with a zero byte in it.
- A very long session name made the terminals thousands of columns wide, or ended the app.
- A broken or hostile server can no longer end the app with values it does not expect.
- `listen` in config.lua follows a reload, and an address that is not there yet when the server starts (a tailnet at login) is tried again.
- Programs that ask for one of the 16 base colors get the one the app shows.
- Moving a divider (`grow-left`, `hearth resize -d left`) also works from the pane at that edge, which gets smaller.
- New terminals get the display, D-Bus and ssh agent of the current login, not those from when the server started.
- A tailnet connection whose other end vanished (sleep, another network) is noticed after about 30 seconds.
- An unreachable host was tried again about twice a second for as long as the window was open.
- `hearth attach` over a slow link kept all output in memory and scrolled on long after Ctrl-C. It now skips to the current screen, and so does the app.
- Keys typed while a pane that fell behind was catching up were lost, Ctrl-C included.
- A pane could stay frozen when it fell behind just as it was attached.
- A busy connection's byte count crept up until the server cut the link for no reason.
- A viewer that was cut off for being too slow was not always told, and kept showing a frozen screen.
- Servers started at the same moment could each replace the other's socket, leaving one running out of reach with its terminals.
- Waiting for a terminal's text or exit kept a server thread busy after the waiting client had left.
- `hearth wait --text` missed text that wraps onto the next line.
- A very large size asked for through the API could turn into a tiny one.
- After a restart, a terminal whose shell does not report its directory opened in an old one.
- A session was lost on restart when one of its directories could no longer be entered. It now opens in the home directory.
- A layout is no longer overwritten when no shell can start, and a save that failed is tried again.
- `hearth --host X kill`, typed in a Hearth terminal, ended the terminal with the same id on X. `-t` is now needed for another server.
- `hearth attach` without `-t` showed the terminal in itself, in an endless loop.
- A command for a server in `HEARTH_RUNTIME_DIR` could start the installed service.
- `hearth kill b5` ended the terminal it was typed in. Arguments and options a command does not know are now refused.
- `hearth run -- make` ran in the home directory, not where it was typed. A directory given with `-c` that does not exist is an error.
- The `hearth` command panicked when its reader left (`hearth api list | head`) or the disk was full.
- `hearth action run` refused a number for a text argument.
- Large colored output is processed about twice as fast.
- `hearth server stop` could report a lost connection although it worked, and returned before the server was gone.
- Closed terminals keep less than half the memory they did.
- `hearth run --wait --json` prints the ids too.
- `hearth attach` ends with 7 when the connection is lost, keeps the right size after catching up, and takes large piped input.
- Lines with tabs in them (`git status`, `make`) were shifted to the right after reattaching, and in `hearth capture`.
- After resizing the window with vim or less open and reattaching, the shell's screen underneath was wrapped for the old size.
- Reattaching to a full-screen program could draw its first line shifted to the right.
- Tab stops set by a program are restored on attach.
- The app could answer some terminal queries that only the server should answer.
- A directory reported by a shell on another host (inside ssh) is no longer taken for one on this computer.
- New tabs, splits and sessions open where the shell is now, also when it does not report its directory.
- The app keeps as many lines of scrollback as `history` in config.lua says, not always 10,000.
- A terminal that ended before the app opened shows how it ended.
- Sessions are listed oldest first (s10 after s2), and names with `&` or `<` show in the session menu.
- Shortcuts work while a layout without Latin letters is on (Ctrl+Shift+C with a Russian or Gujarati layout).
- Refused tailnet peers could each hold a server thread for as long as they liked.
- Escape on "Close this pane?" or "Close this tab?" closed it and ended its programs. It now cancels.
- Ctrl+Home and Ctrl+End, also with Shift, changed or moved the tab instead of reaching the program.
- A new split was not half and half (13 and 18 rows of 33), and Balance did not make panes alike.
- After a click on an arrow of the find bar Escape did not close it, and Paste went into the terminal.
- "Configuration reloaded" is no longer all it says when a line of config.lua was not taken.
- Escape did not close the command palette.
- What was typed right after the command palette, the session list or a rename box opened was lost.
- A program that switched to the full-screen view and back over and over, with a long history, held up every terminal and command for many seconds.
- An escape string that never ends (`printf '\033]'; cat big.log`), or endless accents on one character, grew the server's memory without limit.
- Reattaching to a full-screen program over a very long history lost all of that history; now only the oldest part is left out.
- A closed terminal's memory, thread and files were kept as long as a job left in its background ran.
- A new terminal in a folder on a network drive that is gone froze all the others; after two seconds it starts in the home folder.
- A viewer that was stopped (not closed) kept its connection, and the size of its terminals, for ever.
- Programs started by the config with `os.execute` could not be ended with `kill`.
- A second server started by hand with only another socket restored and overwrote the first one's saved layout.
- Typing jumped to another pane when a pane was added or closed from outside the app (`hearth split`, a coding agent, a program that ended).
- Messages and the banner were empty when their text had `<` or `&` in it, such as most config errors.
- A tab dropped on the tab bar of another Hearth window was stuck there; it now goes back.
- A clicked notification did nothing when its window was closed, though another one was open, and one came for a terminal that was in view in another window.
- Choosing a session that had just closed showed "No session" though others were open.
- `hearth attach` hung for half a minute when detaching from a dead connection, and left mouse reporting and the full-screen view on when it was ended by a signal.
- `hearth attach` lost its detach key when a program asked for other key codes, and with its output in a pipe it made the terminal 80x24 for everyone.
- `hearth lua FILE` kept options and `--` from the script.
- `hearth agent setup` crashed on unusual hooks, and could delete your own text from `AGENTS.md` when the end mark of its section was missing; it now stops and says so.
- Arguments that are not UTF-8 crashed the commands.
- Reattaching shifted the screen by a row after a line exactly as wide as the terminal with nothing under it, such as a long command being typed.
- After a window got another size, in one step or by a slow drag, the server's screen had other rows and the cursor in another place than the window: lines went missing on a reattach, and programs that ask for the cursor position (fzf, some prompts) drew in the wrong row.
- The server's idea of the screen differed from what the app shows after a program left the full-screen view twice, inserted or deleted lines, cleared up to the second row, or moved the cursor against the end of a scroll region: a reattach moved the cursor, and programs that ask for its position got a wrong answer.
- A program ringing the bell or setting its title in a loop (or a binary file printed to the terminal) cut off every viewer again and again, and the server's memory grew without limit.
- `hearth kill`, `close-window` and `close-session` returned while the programs were still ending.
- The attention mark of a tab stayed after the window was looked at again, and so did its desktop notification.
- After the session menu or the main menu closed, typing went to its button.
- Choosing the session already shown in the session menu loaded it again and lost the scroll position.
- A divider dragged slowly jumped back for a moment, and in right-to-left languages the panes were mirrored.
- With many narrow panes the app moved a divider back and forth for ever, and the server saved the layout each time.
- The session menu could not be used from the keyboard.
- Shortcuts acted on the terminal behind an open menu.
- Renaming a tab or session needed a click into the box first, and Enter did not submit an action's form.
- Backspace sent Ctrl-H: programs without line editing (`cat`, password prompts) and emacs did not take it as Backspace.
- Ctrl+Space sent nothing.
- Ctrl+click on a link did nothing.
- Ctrl+Shift+V in the find bar pasted into the terminal behind it.
- An open window started the server again half a second after `hearth server stop`. It now waits until asked.
- Remote control stayed on when a window went to another host, so that server could drive it.
- A click on a notification could go to a terminal with the same id on another host.
- Links marked by a program (OSC 8) open only the web, mail, and files of this computer.
- Programs asking for the colors got those of the app that connected last. They get those of the app they are used from.
- An action's time limit did not count in a coroutine.
- After choosing another host in the session menu, terminals stayed blank until something new was printed.
- When the server on a host reached over ssh crashed, the app and `hearth attach` went on as if connected.
- `hearth capture --history` of a very long scrollback cut the connection. It now leaves out the oldest lines and says so.
- `hearth send` and `hearth keys` said nothing when the program had already ended. They now fail with 1.
- Find went on to an older match with every letter typed after a pause, and searching again for a text that is there only once said it was not found.
- `hearth keys` ignored Shift and Ctrl on Tab, Space, Delete, the function keys and others.
- `hearth attach` left things the program had set in the terminal around it: focus reports, scroll region, cursor shape, colors.
- `hearth close-window ""` closed the only tab without a name.
- New sessions could get the name of one that exists.
- A pane moved into a tab with a zoomed pane was not visible.
- A login taken out of `allow` stays connected no longer than the reload.
- An action or config.lua that catches errors in an endless loop is ended too. It blocked all actions.
- A `hearth script` waiting for events used a full processor after the connection was lost.
- `hearth agent remove` left an empty `AGENTS.md` that `setup` had made.
- `history = 1e5` in config.lua was refused.
- The tailnet listener gives up on a `tailscale whois` that hangs, and limits how many unknown peers it looks up at once.
- Programs that ask for the background color (vim, bat, delta) were always told it is dark. They now hear the app's own colors, light or dark.
- `--help` works after a command too, and a program that cannot be started is named in the error.

## [0.1.3] - 2026-12-09

### Added

- OSC 9 and OSC 777;notify from a pane that is out of sight show a desktop notification (`terminal.notify` event).

### Changed

- The kitty keyboard protocol is no longer offered: the app's VTE cannot send its keys.
- The state file keeps each terminal's directory only, not its command line or title.
- Stopping the server ends programs that ignore SIGHUP, and keeps sessions on clients until it exits.
- The host menu lists only this computer's bookmarks; ssh destinations that start with `-` are refused.
- mlua 0.12 and other compatible dependency updates; every crate inherits the workspace's Rust 1.94 minimum.

### Fixed

- A `%` before a multi-byte character in an OSC 7 path closed the terminal.
- A terminal whose reader panicked was never sent SIGKILL, and `terminal.wait` on it never answered.
- `hearth attach` never ended when the program exited; it now exits with the program's status (128 + signal when killed).
- `hearth send a -- -b` sent `a-b`.
- New Window opened an existing session instead of a new one.
- Attaching to a terminal with a very large history closed the connection and retried forever.
- A paste could end its own bracket with a nested end marker.
- Swapping panes across windows left focus and zoom pointing at the other window.
- A Lua action blocked in a waiting `hearth.call` never timed out.
- `hearth agent setup` crashed on a non-object `hooks`, replaced a symlinked settings file, lost its permissions, and dropped status messages with newlines.
- Detaching gave a block's size ownership back only on disconnect.
- Down and Up in the command palette took focus from the search box.
- HTML capture lost the underline on struck-through cells.

## [0.1.2] - 2026-11-09

### Added

- CI, contributing guide, issue templates, this changelog and a demo GIF.

### Removed

- Claude status hooks. Claude Code reports its own state over OSC 7501. `hearth agent setup` removes the hooks an earlier version installed.

## [0.1.1] - 2026-11-08

### Added

- Claude's state shows on its tab, and notifications name the agent.

## [0.1.0] - 2026-11-07

First version.

### Added

- `hearthd` per-user server, `hearth` CLI and the `hearth.v1` protocol.
- GTK desktop app, `.deb` packaging and GUI tests.
- Tailnet listener that refuses connections from other local accounts.
- Snapshot tests against output recorded from real programs.
- A log line for every close, with what was closed and who asked.

### Fixed

- One terminal failing no longer takes the server down.
- Closed terminals release their threads, files and memory.
- The app only wakes when there is work.

[Unreleased]: https://github.com/jayhemnani9910/hearth/compare/v0.1.3...HEAD
[0.1.3]: https://github.com/jayhemnani9910/hearth/releases/tag/v0.1.3
[0.1.2]: https://github.com/jayhemnani9910/hearth/releases/tag/v0.1.2
