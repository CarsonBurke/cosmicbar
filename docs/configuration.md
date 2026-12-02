# Configuration and behaviour

The reference behind the [README](../README.md): every config key, how the
layout behaves on a narrow bar, and what each module does beyond what its cell
shows.

## The file

`~/.config/cosmicbar/config.toml` (`$XDG_CONFIG_HOME` is honoured). Saving it
applies layout, output, layer and font changes to the running bar, including
on outputs that were hidden.

Every key is optional. An unrecognised key is rejected rather than ignored,
and a file that fails to parse is logged and replaced by the defaults, so a typo
never leaves you without a bar. `height` must be positive, `font_size`
finite and positive, and both formats valid. The one tolerated leftover is `next_event`, a removed
option: the bar logs a warning, ignores it and loads the rest.

| key | default | |
| --- | --- | --- |
| `height` | `24` | bar height in logical pixels, also the exclusive zone |
| `font_size` | `16.0` | base text size in logical pixels |
| `font_weight_bold` | `true` | bold system text and icons |
| `font` | unset | text font family; unset means the system interface font. Popup buttons and text fields keep the old family until a restart |
| `icon_font` | `"CommitMono Nerd Font Mono"` | the font the glyphs come from; another Nerd Font Mono works, though the bar's glyph spacing is measured on CommitMono |
| `palette` | `"system"` | `system` follows the COSMIC theme; also `catppuccin-mocha` (`mocha`) and `catppuccin-latte` (`latte`); an unknown name falls back to `system` |
| `time_format` | `"%H:%M"` | the clock, in [strftime](https://docs.rs/jiff/latest/jiff/fmt/strtime/) syntax; `"%I:%M %p"` for 12-hour. A format with seconds makes the clock tick every second |
| `date_format` | `"%m-%d"` | the date cell, the same way; it may hold a time too |
| `terminal` | found on `PATH` | runs the TUI buttons; see [Programs](#programs) |
| `launcher` | found on `PATH` | the launcher card's Applications entry; see [Programs](#programs) |
| `launcher_icon` | your distribution's logo | the launcher cell's glyph |
| `overlay_layer` | `false` | draw over fullscreen windows |
| `outputs` | `[]` | connector names to put a bar on; empty means every output |
| `taskbar_scope` | `"output"` | `workspace` lists only the visible workspace's windows |
| `workspace_windows` | unset | window icons in the workspace strip; unset means on unless `taskbar` is placed |
| `workspace_title` | `false` | with `workspace_windows`, the shown window's title beside the strip, on outputs 1600 logical px or wider |
| `left`, `center`, `right` | see the README | what each region places |
| `[groups.<name>]` | `system`, `status` | see [Groups](#groups) |
| `[overflow_priority]` | see [Narrow bars](#narrow-bars) | fold order |
| `[[extensions]]` | none | see [extensions.md](extensions.md) |

A region places a module by name (`cpu`), a group (`group:status`), an
extension (`extension:mlq`) or the overflow cell (`overflow`). Placing a module
is what starts its subscription; leaving it out costs nothing.

The center splits in two at an island boundary: the one nearest the middle of
the islands `center` places, counted from the config (with an odd count, the
middle island goes right). The gap there sits on the bar's center line, the
islands before it grow leftward and the ones after it rightward, so one side
changing width, or a module on it appearing or folding, doesn't move the
other. That holds while each side fits between its edge region and the center
line; a side wider than that pushes both sides over, together, into the free
space. A center of a single island is centered whole.

## Programs

Some buttons hand off to other programs. `nmtui`, `bluetoothctl`, the upgrade
and the launcher card's system monitor run in a terminal, and the card's
Applications entry opens an application launcher. Unset, each is the first one
installed:

- terminal: `$TERMINAL`, `xdg-terminal-exec`, then `kitty`, `foot`,
  `alacritty`, `ghostty`, `wezterm`, `gnome-terminal`, `konsole`,
  `xfce4-terminal`, `terminator`, `x-terminal-emulator`, `xterm`
- launcher: `walker`, `fuzzel`, `anyrun`, `rofi -show drun`,
  `wofi --show drun`, `tofi-drun --drun-launch=true`

A string is one program's name. A terminal given by name gets the arguments it
expects before the command: `terminal = "gnome-terminal"` runs
`gnome-terminal --wait -- nmtui`, and a terminal not on the list above gets
`-e`. The terminal has to stay open until the command exits, which is how the
bar knows the upgrade is over; the arguments above ask that of the terminals
that would otherwise hand the window to a server. A list is used as written,
with the command appended, and without its trailing `-e`, `-x` or `--` for the
card's plain Terminal entry:

```toml
terminal = ["uwsm", "app", "--", "kitty", "-e"]
launcher = ["rofi", "-show", "drun", "-theme", "launcher"]
```

`launcher = []` leaves the Applications entry out. `$TERMINAL` may carry
options of its own, such as `alacritty --class term`; they go before the `-e`.

The launcher cell shows the logo for `ID` in `/etc/os-release`, or for the
first `ID_LIKE` it knows, so a derivative gets its parent's mark; with neither
known, Tux. `launcher_icon` takes any text, such as a Nerd Font glyph.

## Groups

A group draws several modules as one island:

```toml
right = ["group:media", "group:status", "power"]

[groups.status]                # replaces the shipped `status`
members = ["network", "volume", "brightness", "updates"]

[groups.media]                 # a new group
members = ["mpris", "tray"]
layout = "tabs"
```

Two groups are always declared: `system` (cpu, memory and gpu, as tabs) and
`status` (network, bluetooth, volume, brightness and idle_inhibitor, as quick
settings). A `[groups.<name>]` with either name replaces that group whole and
leaves the other alone; any other name adds a group. A group no region places
costs nothing.

Each member keeps its own cell, wheel and right-click. `layout` defaults to
`quick` for a group named `status` and `tabs` for any other.

**`quick`** islands end in a control-center cell. A member's cell, or
`cosmicbar toggle <member>`, opens that member's own popup, if it has one; the control-center
cell, or `cosmicbar toggle group:<name>`, opens the control center. It has
tiles for Wi-Fi, Bluetooth, do not disturb and stay awake; a sound section with
output and input sliders; a display section with a slider per display and the
brightness modes as chips; the other members as rows; and pending updates as a
footer. A tile's chevron, a section's heading and the device chip beside a
sound slider open that member's menu in a second column on its left (networks, Bluetooth
devices, sound devices, displays and their modes), and pressing the same one
again puts it away. The popup hangs with its right edge at the control-center
cell's and grows leftward, so opening a menu never moves the control center. A member that is only a switch,
with no popup of its own (`idle_inhibitor`), is its tile, and shows on the bar
only while it is on.

A `quick` group drops `mpris` and `extension:` members and logs a warning.
No group can hold a `group:` or `overflow`.

**`tabs`** has one tab per member, labelled with its bar cell. A left click on
a member, or `cosmicbar toggle <member>`, opens the popup on its tab; another
member's cell switches the tab without moving the popup, and the same one again
closes it. `cosmicbar toggle group:<name>` opens it on its first tab. The cpu, memory
and gpu tabs chart the last three minutes, with mlq jobs' starts and ends
marked, over one process table (CPU, resident memory, VRAM) sorted by the
open tab. A process an mlq job launched is named by its job. Only the visible
tab's detail is read, and the process table only while one of those tabs is
open.

## Narrow bars

The center region stays centered when it fits between the edges. On a narrow
output it moves into the free space; if the regions still don't fit, the
least important cells fold into a `⋯` cell one at a time until the rest do.
The `⋯` cell shows how many it holds, and its popup lists them as they would
read on the bar: click a row for that cell's popup, right-click it for the
cell's own right-click action. A folded cell comes back once there is room
for it with some to spare, so a reading whose width wobbles can't fold and
unfold it over and over.

Cells fold lowest `overflow_priority` first, and among equals the one placed
further right goes first:

| priority | modules |
| --- | --- |
| 1 | `tray` |
| 2 | `mpris`, `updates` |
| 3 | `idle_inhibitor`, extensions |
| 4 | `cpu`, `memory`, `gpu` |
| 5 | `bluetooth` |
| 6 | `taskbar`, `network`, `brightness` |
| 7 | `volume`, `notifications`, `battery` |
| 8 | `date`, `workspaces` |
| 9 | `time`, `launcher`, `power` |

```toml
[overflow_priority]
tray = 1
"extension:mlq" = 5
"group:system" = 6
```

A group folds as one cell, under `group:<name>` or else as late as its most
important member. The `⋯` cell sits first in the `status` group's island when
there is one, else at the inner end of the right region, unless a region
places `overflow` itself. `cosmicbar toggle overflow` opens it.

If the regions still don't fit with everything folded, each becomes its own
horizontal scroll area. Scroll over passive cells or drag the small scrollbar
to reach hidden controls. Volume and brightness keep their wheel actions, and
popups follow the visible part of a scrolled cell.

## Keyboard

`cosmicbar toggle <module>`, `close`, `reload` and `brightness-mode [name]`
talk to the running bar over a socket per Wayland display, so the same binds
work in a nested session. A popup opened that way takes the keyboard while
it's up and gives it back to the window you were in when it closes. In any
popup, however it was opened:

| key | does |
| --- | --- |
| Esc | close the popup, or first cancel an armed confirmation |
| Tab, Shift+Tab | next and previous control, wrapping |
| ↑ ↓ | the control in the line above or below |
| ← → | step a focused slider, otherwise the control beside this one |
| Home, End | first and last control, or a focused slider's ends |
| Enter, Space | press the focused control |

The focus ring only appears once you use the keyboard.

In the window list, typing filters windows by title or app id. While there is
a filter, Backspace erases (a word with Ctrl), Esc clears the filter before it
closes anything, and Enter presses the focused row or, with none focused,
focuses the first window shown.

## Modules

### Workspaces and taskbar

With `workspace_windows` on, each occupied workspace is a capsule of its
windows' icons in niri's column order, up to four and then `+N`; empty
workspaces stay dots. The focused workspace is filled and the focused window
underlined, and a window asking for attention is ringed in red. Click an icon
to focus its window, middle-click to close it, click the capsule to switch
workspace, scroll to walk workspaces, and right-click for the window list,
grouped by workspace.

Left unset, `workspace_windows` is on unless a region places `taskbar`, so
placing the taskbar brings the dots back and no window shows twice; setting
the key either way overrides that. The strip
keeps to the taskbar's share of the bar, folding icons into `+N` evenly when
it would not fit. `workspaces` and `taskbar` share one niri event stream.

### Calendar

The date popup shows the selected day's events beside the month grid, from
the enabled, selected calendars shared with GNOME Calendar. Each event carries
its calendar's colour, its location and calendar name; all-day events come
first, and today's list has a line at the current time and an "in 14m" tag on
the next event. Days with events get up to three dots in their calendars'
colours, and the footer summarises the following day. The date follows local
midnight until you pick a day; "today" puts it back.

The whole visible grid is read in one query when the popup opens or the month
changes, so clicking a day costs nothing. Changes to events and calendars
update it while it's open, and closing the popup stops the worker.

Recurring events, exceptions and time zones are resolved by Evolution Data
Server, through the `cosmicbar-calendar` worker, which loads
`libecal-2.0.so.3` when the popup opens. Configure accounts, colours and
visibility in GNOME Calendar. Without EDS the grid still works and the agenda
says why it's empty.

### Notifications

The popup groups mako's notifications by app with their arrival times, and
can restore the latest dismissed one. Do not disturb runs for an hour or until
8:00. The bar keeps its end time in `$XDG_STATE_HOME/cosmicbar/state.toml` and
turns mako's mode off when it passes, including on the next start if it passed
while the bar wasn't running. `dismiss all` asks for confirmation; a
right-click on the bell dismisses everything at once.

### Updates

`checkupdates` (pacman-contrib) and the first AUR helper found (`aura`,
`paru`, `pikaur`, `trizen`, `yay`), every 30 minutes. Without pacman-contrib
it falls back to `pacman -Qu`, which only knows what the last `pacman -Sy`
fetched; without pacman the cell stays hidden. A failed check stays
visible instead of reading as up to date. The upgrade runs in `terminal`, stops
if a package manager fails, and reports completion only once every step has
succeeded.

### Brightness

Internal panels (sysfs) and external monitors (DDC/CI through `ddcutil`) are
discovered together, at startup, on reload and while the popup is open; with
none found, discovery retries once a minute. Background DDC reads stop when
the popup closes. Internal panels keep a minimum of one hardware step.

Modes (`day`, `night`, …) store a level per display. To add one, set the
sliders, press + in the popup, type a name and press Enter. The pencil applies
a mode and opens it for editing: rename it, adjust the sliders and save, or
delete it. Clicking a mode applies it. The cycle button, a right-click on the
cell and `cosmicbar brightness-mode` step to the next mode, and
`cosmicbar brightness-mode <name>` applies one. A display a mode doesn't name
keeps its level. Modes live in `~/.config/cosmicbar/brightness-modes.toml`,
which isn't watched: run `cosmicbar reload` after editing it by hand.

### Tray

The bar hosts its own StatusNotifierWatcher, or uses one already running,
including KDE's. Exited apps and withdrawn items disappear at once, and an
item that fails to answer doesn't block the ones after it.

### Power

Lock asks logind, and starts `swaylock`, `hyprlock`, `gtklock` or `waylock`
if nothing answers. Log out, reboot and power off take two presses: the first
turns the row into a confirmation, the second does it. Cancel, Esc, closing
the popup or eight seconds without the second press put the row back. Each
action answers in its own row: pending, then the result or why it failed. One
that succeeds closes the popup, since it takes you away from the desktop.
Joining or dropping a network answers in its row the same way.

While mlq, a local job queue, has jobs running, the reboot and power-off
confirmations (and log out, unless the user lingers) list the
jobs they would kill and offer *when the queue drains*: mlq stops starting
jobs, the cell reads `reboot after 2 jobs`, and the action runs once the last
one exits. Cancel resumes intake; after the action, intake stays paused so
nothing starts on the way down. The bar talks to mlqd only while that
confirmation is open or a wait is pending.

### Media

The mpris popup shows what's playing with album art, a progress line and
working transport controls. Art fetched over http(s) is cached, downscaled,
in `$XDG_CACHE_HOME/cosmicbar/art`. The bar's clock goes to one second only
while a playing popup is on screen.
