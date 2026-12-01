# cosmicbar

A Wayland status bar written as an application instead of a shell-script
harness: Rust and [libcosmic](https://github.com/pop-os/libcosmic) on
`wlr-layer-shell`. Every module reads its own source in-process, and a cell
opens a popup you can click instead of a tooltip you cannot.

![the whole bar](docs/bar-strip.png)

The same bar in three rows, so the cells are readable:

![the bar, wrapped](docs/bar.png)

| a module's popup | an extension's popup |
| --- | --- |
| ![gpu](docs/gpu.png) | ![queue](docs/popup.png) |

## Why

Bars like waybar are configured as text: a JSON module list, a CSS file, and a
row of `exec` scripts on timers. That is portable, and it costs an `nvidia-smi`
fork every five seconds, tooltips where an interface belongs, and layout tricks
for anything that is not a label.

- **Push, not poll.** D-Bus, niri's IPC, logind, BlueZ, UPower, NetworkManager,
  MPRIS, the tray and inotify for the config file all deliver events, so no
  module sits on an interval and no `exec` script runs on a timer. The bar's own
  clock is a minute-aligned tick for the cells that show wall-clock time, and it
  only goes to one second while a playing MPRIS popup is on screen.
  What the kernel exposes no event for is sampled
  in-process instead - `/proc` for CPU and memory, NVML or amdgpu's sysfs for the GPU, every 2s, no
  fork per reading - and detail nobody is looking at (per-process CPU share,
  per-process VRAM, DDC values) is only gathered while its popup is open. Three
  things run a program because there is no library to call: `ddcutil` for
  external monitors, discovered at startup, on reload and while the brightness
  popup is open (retrying once a minute when no display is found), and
  `checkupdates` plus your AUR helper's `-Qua` every 30 minutes.
- **Real widgets.** A cell opens a popup surface with working controls: pick a
  wifi network, connect a headset, switch audio sink, kill a process, jump to a
  window, cancel a queued job. Keybinds can open them without the pointer, and
  the buttons that belong to another program (`walker`, `nmtui`, `bluetoothctl`,
  the upgrade, your locker) hand off to it instead of reimplementing it.
- **Cheap.** Both bars running on the same desktop for 150s
  (`cargo run --release --example measure-bar -- target/release/cosmicbar mine 150`): **0.28% CPU against waybar's 2.43%**, and 59 MB RSS
  against 28 MB at the end of the window. It trades memory for CPU - one process
  with a GPU-less renderer and its own font atlas, instead of GTK plus a script
  per module.
- **Typed configuration.** One `config.toml` and palette roles instead of a CSS
  cascade. A bad file logs and falls back rather than leaving you barless, and
  saving it re-lays out the running bar.

## Install

```bash
cargo install --path . --locked   # cosmicbar, cosmicbar-calendar, cosmicbar-mlq
```

Rust 1.93+, a Wayland session, `libpulse`, `libxkbcommon`, Evolution Data Server
development libraries, `pkg-config`, and libclang at build time; libcosmic itself
is fetched from git. The bar inherits the system interface font for text and
uses `CommitMono Nerd Font Mono` for Nerd Font icons.

Start it from your compositor:

```kdl
spawn-at-startup "/home/you/.cargo/bin/cosmicbar"   # niri
```

`exec-once = cosmicbar` on Hyprland, `exec cosmicbar` on sway.
`contrib/cosmicbar.service` is a systemd user unit, `contrib/niri.kdl` the
keybinds.

## Configure

`~/.config/cosmicbar/config.toml`, re-read when it changes. Every field is
optional and shown below at its default; an unrecognised key is rejected rather
than ignored, and the bar logs and runs on defaults. The one exception is
`next_event`, a removed option: the bar logs a warning, ignores it, and loads the
rest of the file. Height must be positive
and font size finite and positive. Saving applies output filters, layer and
font changes to the running bar, including outputs that were previously hidden.

```toml
height = 24
font_size = 16.0
font_weight_bold = true
palette = "system"             # or catppuccin-mocha / catppuccin-latte
terminal = "kitty"
overlay_layer = false          # true to draw over fullscreen windows
outputs = []                   # empty = every monitor
taskbar_scope = "output"       # or "workspace"
workspace_windows = true       # unset: true unless a region places `taskbar`
workspace_title = false        # with it, the shown window's title beside them

left = ["launcher", "workspaces"]
center = ["group:system", "date", "time", "updates", "notifications", "tray"]
right = ["mpris", "group:status", "battery", "power"]

[groups.system]                # shipped; see Groups
members = ["cpu", "memory", "gpu"]

[groups.status]                # shipped; see Groups
members = ["network", "bluetooth", "volume", "brightness", "idle_inhibitor"]

[overflow_priority]            # lower folds first on a narrow bar; see below
tray = 1
```

Placing a module is what starts its subscription; leaving it out costs nothing.

| module | cell | fed by |
| --- | --- | --- |
| `time` | clock | the bar's own tick |
| `date` | date, month grid with busy days, the day's GNOME Calendar events | system clock, Evolution Data Server |
| `workspaces` | per-output pills, or capsules of window icons, click to focus | niri IPC events |
| `taskbar` | this output's windows (opt-in; the workspace strip shows them by default) | niri IPC events |
| `cpu` | 2-minute usage sparkline and percent, coloured by CPU pressure; temperature, yellow near its limit; per-core popup with a 3-minute chart | `/proc/stat`, `/proc/pressure/cpu`, hwmon |
| `memory` | meter and GiB used, coloured by memory pressure; breakdown popup with a 3-minute chart | `/proc/meminfo`, `/proc/pressure/memory` |
| `gpu` | VRAM meter and GiB used; utilization below 90%; temperature, yellow near its limit; per-process VRAM and a 3-minute chart | NVML, or amdgpu sysfs, hwmon and DRM fdinfo |
| `network` | link and addresses, profiles, wifi scan | NetworkManager |
| `bluetooth` | connected count, battery at 35% or below, scan, connect | BlueZ |
| `volume` | sink and source levels, device switching | libpulse |
| `mpris` | what is playing with a progress line, album art, raise, working transport | MPRIS2 signals |
| `notifications` | notifications grouped by app with arrival times, timed do-not-disturb, restore | mako's D-Bus interface |
| `tray` | tray icons with real menus | StatusNotifierItem host |
| `updates` | a glyph while updates are pending, coloured by how many; the count and an upgrade in its popup | `checkupdates` |
| `battery` | charge and time left, peripherals too | UPower |
| `brightness` | panel and external monitor sliders, saved modes | sysfs, `ddcutil` |
| `idle_inhibitor` | stay-awake toggle | logind inhibitor lock |
| `launcher` | distro badge, quick-launch card | spawns `walker` |
| `power` | lock, log out, suspend, hibernate, reboot, off; waits for mlq jobs on request | logind, niri IPC, mlqd |

Three cells have nothing to open: `workspaces` and `idle_inhibitor` act on the
click itself, and `time` says all it has to say in the bar.

With `workspace_windows` (the default), each occupied workspace is a capsule holding
its windows' icons in niri's column order, up to four and then `+N`; empty
workspaces stay dots. The focused workspace is filled and the focused window
underlined, and a window asking for attention is ringed in red. Click an icon
to focus that window, middle-click to close it, click the capsule to switch
workspace, and scroll to walk workspaces. Right-click opens the window list,
grouped by workspace, which is why the shipped layout places no taskbar.
Left unset, `workspace_windows` is on unless a region places `taskbar`, so
placing the taskbar brings the dots back on its own and no window shows twice;
setting the key either way overrides that. The strip keeps to the taskbar's share of the bar,
folding icons into `+N` evenly when it would not fit. `workspace_title = true`
adds the title of the window each output is showing, on outputs at least
1600 logical pixels wide. `workspaces` and `taskbar` share one niri event
stream, so placing both costs one connection.

The center region stays centered when it fits between the edges. On narrow
outputs it moves into the free space; if the regions still cannot fit, the
least important cells fold into a `⋯` cell, one at a time, until the rest do.
The `⋯` cell shows how many it holds. Its popup lists them as they would read on
the bar: click a row for that cell's popup, or right-click it for the cell's
own right-click action. A folded cell comes back once there is room for it with
some to spare, so a reading whose width wobbles cannot fold and unfold it over
and over.

Cells fold lowest `overflow_priority` first, and among equals the one placed
further right goes first. The defaults run from `tray` (1); `mpris` and
`updates` (2); `idle_inhibitor` and extensions (3); `cpu`, `memory` and `gpu`
(4); `bluetooth` (5); `taskbar`, `network` and `brightness` (6); `volume`,
`notifications` and `battery` (7); `date` and `workspaces` (8) to `time`,
`launcher` and `power` (9). The shipped layout therefore gives up `tray`, then
`mpris`, then the `system` group (4), then `battery`, the `status` group (7, as
`volume` and `notifications` are), `date` and `workspaces`, and keeps `time`,
`launcher` and `power` to the last. Name a module, or `extension:<name>`, under
`[overflow_priority]` to move it. A group folds as one cell, under
`group:<name>` or else as late as its most important member. The `⋯` cell sits
first in the `status` group's island when there is one, else at the inner end
of the right region, unless a region places `overflow` itself; `cosmicbar
toggle overflow` opens its popup.

If the regions still cannot fit with everything folded, each gets a separate
horizontal scroll area. Scroll over passive cells or drag the small scrollbar
to reach hidden controls. Volume and brightness retain their normal wheel
actions, and popups follow the visible part of a scrolled cell.

The calendar popup shows the selected date's events beside the month grid, using
the enabled, selected calendars shared with GNOME Calendar. Each event carries
its calendar's colour, its location and calendar name; all-day events come
first, and today's list has a line at the current time and an "in 14m" tag on
the next event. Days with events get up to three dots in their calendars'
colours, and the footer summarises the following day. The whole visible grid
is read in one query when the popup opens or the month changes, so clicking a
day costs nothing; event and calendar changes update it while it is open, and
closing the popup stops the worker. The date follows local midnight until you
choose one; “today” restores that behavior. The popup fits its content, with
wrapping and scrolling for long event lists.

Recurring events, exceptions and timezones are resolved by Evolution Data Server.
The `cosmicbar-calendar` Rust worker links directly to Evolution Data Server
(`evolution-data-server` on Arch); no interpreter or GI runtime is used.
Configure accounts, calendar colours and visibility in GNOME Calendar. If the
backend is unavailable, the date grid still works and the agenda shows an error.
The updates module is independent of Pamac and its tray: it uses `checkupdates`
and an installed AUR helper. Failed checks remain visible instead of implying
that everything is up to date. An upgrade stops if a package manager fails and
reports completion only after every step succeeds.

The tray hosts its own StatusNotifierWatcher or uses an existing one, including
KDE's. Watcher unregister signals remove exited apps and withdrawn items
immediately, without polling; removing the selected item also closes its menu.
Unavailable items do not prevent later applications from appearing.

Log out, reboot and power off take two presses: the first turns the row into a
confirmation, the second (on its `log out`, `reboot now` or `power off` chip)
does it. Cancel, Escape, closing the popup or eight seconds without the second
press put the row back. The notifications popup's `dismiss all` asks the same
way; a right-click on the bell still dismisses everything at once.

Joining or dropping a network and the power actions keep the popup open and
answer in the row that started them: pending, then the result or the reason it
failed. A power action that succeeds closes the popup, since it takes you away
from the desktop.

When mlq is running jobs, the reboot and power-off confirmations (and log out,
unless the user lingers) list the jobs they would kill and offer *when the queue
drains*: mlq stops starting new jobs, the cell reads `reboot after 2 jobs`, and
the action runs once the last one exits. Cancel resumes intake; after the
action, intake stays paused so nothing starts on the way down. The bar only
talks to mlqd while that confirmation is open or a wait is pending.

Do not disturb can run for an hour or until 8:00. The bar keeps the end time in
`$XDG_STATE_HOME/cosmicbar/state.toml` and turns mako's mode off when it passes,
including on the next start if it passed while the bar was not running. Album
art fetched over http(s) is cached, downscaled, in
`$XDG_CACHE_HOME/cosmicbar/art`.

Brightness discovers internal panels and external monitors together. Open its
popup or reload to discover newly connected displays; background DDC reads stop
when the popup closes once displays are known. Internal panels retain a minimum
of one hardware step.

Brightness modes (`day`, `night`, …) store a level for each display, so
monitors can differ. To add one, set the sliders, press + in the brightness
popup, type a name and press Enter. The pencil applies a mode and opens it for
editing: rename it, adjust the sliders and save it at the new levels, or delete
it. Escape cancels. Clicking a mode applies it. Once a mode exists, the cycle
button, a right-click on the cell and `cosmicbar brightness-mode` each step to
the next one, and `cosmicbar brightness-mode <name>` applies one by name. A
display a mode doesn't name keeps its level. Modes are saved to
`~/.config/cosmicbar/brightness-modes.toml`. That file is not watched: after
editing it by hand, run `cosmicbar reload`.

## Groups

A group draws several modules as one island with one popup. Declare it and
place it by name:

```toml
right = ["group:media", "group:status", "power"]

[groups.status]                # replaces the shipped `status`
members = ["network", "volume", "brightness", "updates"]

[groups.media]                 # a new group, tabs
members = ["mpris", "tray"]
```

Two groups ship declared: `system` (cpu, memory and gpu, as tabs) and
`status` (network, bluetooth, volume, brightness and idle_inhibitor, as
quick settings), with the members shown in the
config above. Placing `group:system` or `group:status` without declaring it
places the shipped one. A `[groups.<name>]` of either name replaces that group
whole, members and layout, and leaves the other as shipped; any other name adds
a group. A shipped group that no region places puts nothing on the bar and
costs nothing.

Each member keeps its own cell, wheel and right-click. A left click on one, or
`cosmicbar toggle <member>`, opens the group's popup with that member's part
expanded; another member's cell switches the part without moving the popup, and
the same one again closes it. `cosmicbar toggle group:<name>` opens it on its
first part. `layout` is `quick` for a group named `status` and `tabs` for any
other, unless set.

- `quick`: two columns, the control center on the left and the expanded
  member's menu on the right. The control center has tiles for Wi-Fi,
  Bluetooth, do not disturb and stay awake; a sound section with the output
  and input sliders; a display section with a slider per display and the
  brightness modes as chips; the other members as rows; and pending updates as
  a footer. The menus are the members' own: networks, Bluetooth devices, the
  sound devices to switch to, the displays and their modes. A tile's chevron,
  a section's heading, the device chip beside a sound slider and a member's
  cell each open that member's menu. Pressing the same chevron, heading or
  chip again puts the menu away; the same cell again closes the popup. The popup is placed for both columns from the start, its right edge at
  the island's, so opening a menu never moves the control center. Quick
  settings are the system's controls, not its media: what is playing is the
  mpris popup's, and a quick group drops an `mpris` or
  `extension:` member with a warning in the log.
- `tabs`: one tab per member with its bar cell as the label. The cpu, memory
  and gpu tabs chart their history with mlq jobs' starts and ends marked on it,
  over one process table (CPU, resident memory, VRAM) sorted by the tab; a
  process an mlq job launched is named by its job. Only the visible tab's
  detail is read, and the table only while one of those tabs is open.

## Popups from a keybind

```kdl
Mod+Shift+D { spawn "cosmicbar" "toggle" "date"; }
Mod+Shift+Escape { spawn "cosmicbar" "close"; }
Mod+Shift+B { spawn "cosmicbar" "brightness-mode"; }
Mod+Shift+N { spawn "cosmicbar" "brightness-mode" "night"; }
```

`cosmicbar toggle <module>`, `close`, `reload` and `brightness-mode [name]` talk
to the running bar over a per-display socket, so the same binds work in a nested
session.

A popup opened this way takes the keyboard while it is up and gives it back to
the window you were in when it closes. In any popup, however it was opened:

| Key | Does |
|---|---|
| Esc | close the popup (or cancel an armed confirmation first) |
| Tab, Shift+Tab | next and previous control, wrapping |
| ↑ ↓ | the control in the line above or below |
| ← → | step a focused slider, otherwise the control beside this one |
| Home, End | first and last control, or a focused slider's ends |
| Enter, Space | press the focused control |

The focus ring only appears once you use the keyboard.

In the window list (the taskbar's popup, or the workspaces' with
`workspace_windows`), typing filters the windows by title or app id. While
there is a filter, Backspace erases (a word with Ctrl), Esc clears the filter
before it closes anything, and Enter presses the focused row or, with none
focused, focuses the first window shown.

## Extensions

Anything the bar does not ship can be another program: it prints one JSON frame
per line and reads popup and click events back. Frames are drawn with the bar's
own widgets and palette, so an extension does not look bolted on.

```toml
right = ["extension:mlq", "volume", "power"]

[[extensions]]
name = "mlq"
command = ["cosmicbar-mlq"]
```

`cosmicbar-mlq` is a bundled native Rust extension: it subscribes to a local ML
job queue and gives the bar a cell plus a popup that groups running, queued and recent jobs -
the second screenshot above. Install it with
`cargo install --path . --bin cosmicbar-mlq` (together with the bar, whose
frame protocol it tracks) and ensure Cargo's bin directory is
on the bar's `PATH`, or configure the installed binary's absolute path. Source:
[`src/bin/cosmicbar-mlq/`](src/bin/cosmicbar-mlq/). Protocol:
[docs/extensions.md](docs/extensions.md).

## Compositor support

Developed and run on niri. The bar itself is plain `wlr-layer-shell`, so
Hyprland, sway and river should work too - untested. Three modules speak niri's
IPC: `workspaces` and `taskbar`, which need compositor state and stay hidden
elsewhere, and `power`, whose *log out* button asks niri to quit (the rest of
that popup is logind). Everything else - D-Bus, `/proc`, sysfs, NVML,
PulseAudio/PipeWire, NetworkManager, BlueZ, UPower - is compositor-agnostic.

## Layout

`src/modules/<name>.rs` is one module: its state, its subscriptions, its bar cell
and its popup, with no shared plumbing to edit. `src/bar.rs` lays regions out
into islands, `src/theme.rs` holds the palette and glyph metrics,
`src/control.rs` is the socket, `src/extension.rs` is the extension protocol.

MIT.
