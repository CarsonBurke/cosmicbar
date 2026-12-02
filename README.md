# cosmicbar

A Wayland status bar built as one Rust program on
[libcosmic](https://github.com/pop-os/libcosmic) and `wlr-layer-shell`. Every
module reads its own source in-process and is driven by events; only CPU,
memory and GPU are sampled, every two seconds.
Clicking a cell opens a popup with working controls: join a network, switch
the audio sink, kill a process, cancel a queued job.

![the bar](docs/bar.png)

![quick settings, with the sound menu open](docs/control-center.png)

| cpu, memory and gpu | calendar |
| --- | --- |
| ![the system group's cpu tab](docs/system.png) | ![the date popup with the day's events](docs/calendar.png) |

## Why not waybar

waybar is configured as text: a JSON module list, a CSS file, and `exec`
scripts on timers. That is portable, and it costs a fork per reading, tooltips
where an interface belongs, and layout tricks for anything that isn't a label.

- **Push, not poll.** niri's IPC, D-Bus (NetworkManager, BlueZ, UPower, logind,
  MPRIS, mako, the tray) and PulseAudio all deliver events, so no module sits
  on an interval. What the kernel has no event for (CPU, memory, GPU) is read
  in-process every two seconds with no fork, and detail like per-process CPU
  or DDC values is only gathered while its popup is open.
- **Real popups.** A cell opens a surface with sliders, switches, lists and
  buttons, reachable from a keybind as well as the pointer. Things that belong
  to another program (your launcher, `nmtui`, the upgrade, your locker) are handed
  off to it, not reimplemented.
- **Cheap.** About 0.3% of one core and under 40 MB resident, idling on a busy
  niri desktop. The waybar setup it replaced used 2.4% on the same machine.
- **Typed configuration.** One `config.toml`, checked on load. A mistake logs
  and falls back to the defaults instead of leaving you without a bar, and
  saving the file re-lays out the running bar.

## Install

### Release binary

x86_64 Linux with glibc 2.39 or newer: Arch, Fedora 40+, Debian 13, Ubuntu
24.04+.

```bash
curl -L https://github.com/CarsonBurke/cosmicbar/releases/latest/download/cosmicbar-x86_64-linux-gnu.tar.gz | tar -xz
install -Dm755 -t ~/.local/bin cosmicbar/cosmicbar cosmicbar/cosmicbar-calendar cosmicbar/cosmicbar-mlq
```

It needs `libpulse` and `libxkbcommon`. Keep the three binaries together: the
bar finds its calendar worker beside itself.

### From source

```bash
cargo install --locked --git https://github.com/CarsonBurke/cosmicbar --tag v2.1.0
```

Rust 1.93+, plus build dependencies. On Arch:
`pacman -S --needed clang pkgconf libpulse libxkbcommon evolution-data-server`.
On Debian 13 or Ubuntu 25.04+, run `sudo contrib/debian-deps.sh` from a clone.

### What the modules use

Icons come from **CommitMono Nerd Font Mono** (`otf-commit-mono-nerd` on
Arch) unless `icon_font` names another Nerd Font; text uses your system
interface font unless `font` names one. Everything else is optional, and
a module whose source is missing hides or says so:

| for | install |
| --- | --- |
| network, bluetooth, battery | NetworkManager, BlueZ, UPower |
| notifications | [mako](https://github.com/emersion/mako) |
| calendar agenda | Evolution Data Server 3.56+, accounts set up in GNOME Calendar |
| external monitor brightness | `ddcutil` |
| updates | pacman with `checkupdates` (pacman-contrib), optionally an AUR helper |
| launcher | an application launcher: walker, fuzzel, anyrun, rofi, wofi or tofi, or the one `launcher` names |
| GPU | the NVIDIA driver's NVML, or amdgpu |
| TUI buttons | a terminal: `$TERMINAL`, `xdg-terminal-exec` or a common one, or the one `terminal` names |

## Run

```kdl
spawn-at-startup "cosmicbar"   // niri
```

`exec-once = cosmicbar` on Hyprland, `exec cosmicbar` on sway. If the
compositor's PATH lacks `~/.local/bin` (or `~/.cargo/bin`), give the absolute
path. Or use the systemd user unit, `contrib/cosmicbar.service` (also in the
tarball): copy it to `~/.config/systemd/user/`, then run
`systemctl --user enable --now cosmicbar`. It expects `~/.local/bin`; after a
`cargo install`, change its two paths to `~/.cargo/bin`.

The bar talks to itself over a socket per Wayland display, so a keybind can
open any popup:

```kdl
Mod+Shift+D { spawn "cosmicbar" "toggle" "date"; }
Mod+Shift+S { spawn "cosmicbar" "toggle" "group:status"; }
Mod+Shift+Escape { spawn "cosmicbar" "close"; }
```

A popup opened from a key takes the keyboard (Tab, arrows, Enter, Esc) and
hands it back when it closes. `cosmicbar --help` lists the commands, and
[`contrib/niri.kdl`](contrib/niri.kdl) has more binds.

## Configure

`~/.config/cosmicbar/config.toml`. With no file you get this layout, and a
file only needs the keys it changes:

```toml
left = ["launcher", "workspaces"]
center = ["group:system", "date", "time", "updates", "notifications", "tray"]
right = ["mpris", "group:status", "battery", "power"]
```

`group:system` is cpu, memory and gpu as tabs over a shared process table.
`group:status` is network, bluetooth, volume and brightness, each with its own
popup, ending in a control-center cell: Wi-Fi, Bluetooth and stay awake
(idle_inhibitor) as tiles, with the sound and display levels. On a bar too narrow for everything, the least
important cells fold into a `⋯` cell rather than overlapping.

| module | cell | popup |
| --- | --- | --- |
| `launcher` | your distribution's logo | quick-launch card, opens your launcher |
| `workspaces` | per-output capsules of window icons | window list with type-to-filter |
| `taskbar` | this output's windows (opt-in) | window list |
| `cpu` | usage sparkline, percent, temperature | per-core load, 3-minute chart, processes |
| `memory` | meter and GiB used | breakdown, chart, processes |
| `gpu` | VRAM meter, utilization, temperature | clocks, power, fans, per-process VRAM |
| `date` | date | month grid and the day's GNOME Calendar events |
| `time` | clock | |
| `updates` | a glyph while updates are pending | the list and an upgrade button |
| `notifications` | bell | mako's notifications by app, do not disturb |
| `tray` | StatusNotifierItem icons | the items' own menus |
| `mpris` | what's playing | album art, progress, transport |
| `network` | link | addresses, profiles, Wi-Fi scan |
| `bluetooth` | connected devices | scan, connect, device batteries |
| `volume` | sink and source levels | sliders and device switching |
| `brightness` | level | a slider per display, saved modes |
| `idle_inhibitor` | stay-awake toggle; in `group:status`, a tile shown on the bar only while on | |
| `battery` | charge and time left | peripherals too |
| `power` | power glyph | lock, log out, suspend, hibernate, reboot, off |

The programs buttons hand off to are found on `PATH`, and the clock is
24-hour; both are keys like the layout:

```toml
terminal = "foot"
launcher = "fuzzel"
time_format = "%I:%M %p"
```

[docs/configuration.md](docs/configuration.md) is the full reference.

## Extensions

Anything the bar doesn't ship can be another program. It prints one JSON frame
per line, the bar draws it with its own widgets and palette, and clicks come
back on stdin:

```toml
right = ["extension:mlq", "mpris", "group:status", "battery", "power"]

[[extensions]]
name = "mlq"
command = ["cosmicbar-mlq"]
```

`cosmicbar-mlq`, a queue monitor for a local ML job runner, ships as a
worked example. The protocol is in [docs/extensions.md](docs/extensions.md).

## Compositors

Developed on niri. The bar is plain `wlr-layer-shell`, so Hyprland, sway and
river should work, though they're untested. Three modules use niri's IPC:
`workspaces` and `taskbar` hide on other compositors, and `power`'s log out
asks niri to quit. Everything else is compositor-agnostic.

## Hacking

`src/modules/<name>.rs` is one module: its state, subscriptions, cell and
popup. `src/bar.rs` lays the regions out into islands, `src/theme.rs` holds the
palette and glyph metrics, `src/control.rs` is the socket and
`src/extension.rs` the extension protocol. CI runs rustfmt, clippy with
warnings denied, and the tests.

MIT.
