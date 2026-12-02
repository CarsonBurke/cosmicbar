# Extensions

An extension is a program that draws one bar cell and its popup. cosmicbar
spawns it once, sends it JSON lines on stdin, and reads JSON lines from its
stdout. It can be written in any language that can print a line.

Nothing in the protocol has an interval: the bar draws the last frame it was
sent, and an extension sends a frame when its own source told it something
changed. [`src/bin/cosmicbar-mlq/`](../src/bin/cosmicbar-mlq/) is a complete
native Rust example that streams the local ML job queue.

## Protocol versions

There are three. **Protocol 1** is what a program speaks unless it says
otherwise: a cell, text, rows with a meter and one button each. **Protocol 2**
adds sliders, switches, sparklines, several buttons per row, buttons the bar
confirms before sending, cell right-click and wheel verbs, and the `blue`,
`mauve` and `teal` roles. **Protocol 3** adds a progress line under the cell,
which can run on the bar's own clock.

To speak protocol 3, make your first line

```json
{"hello": {"protocol": 3}}
```

The bar answers on your stdin with the version it will hold your frames to:
`{"hello": {"protocol": 3}}`, or a lower number from an older bar. Frames you
send before the answer arrives are held to what was agreed, so leave out
anything newer than the oldest bar you support until it does. Asking for a
later version than the bar knows gets its newest. The hello is only read as the
first line; anywhere else it is a malformed frame.

A program that sends no hello is protocol 1 and keeps working unchanged. Its
frames are still held to protocol 1 exactly: a protocol 2 field in one is
rejected, with a log line naming the field and the hello it is missing, the same
way an unknown field is.

## Declaring one

```toml
# ~/.config/cosmicbar/config.toml
right = ["extension:mlq", "volume", "power"]

[[extensions]]
name = "mlq"
command = ["cosmicbar-mlq"]
```

A region places the module as `extension:<name>`; the same string addresses it
from a keybind, `cosmicbar toggle extension:mlq`. A declared extension runs only
while it is placed in `left`/`center`/`right`: the bar spawns it on startup,
restarts it with backoff (1s → 60s) if it exits, and kills it when the bar exits.
Its stderr goes to the bar's log, so use it for diagnostics.

On a config reload, editing `command` restarts that program, and removing or
renaming the entry - or dropping it from every region - stops it. Editing
anything else leaves it running.

## The bar → extension

One object per line on your stdin:

| Line | Meaning |
|---|---|
| `{"hello": {"protocol": 3}}` | The answer to your hello. |
| `{"popup": true}` / `{"popup": false}` | Your popup opened / closed. |
| `{"action": "<id>"}` | A button was pressed (and confirmed, if it asks for that), or the cell right-clicked (v2). |
| `{"slider": {"id": "<id>", "value": 0.7}}` | v2: a slider settled on a value. |
| `{"toggle": {"id": "<id>", "on": true}}` | v2: a switch was pressed; `on` is the state asked for. |
| `{"wheel": {"id": "<id>", "steps": -1}}` | v2: the wheel turned over the cell, in whole notches, positive away from the user. |

All of them are advisory: answer an action by sending the frame that reflects it, and
use `popup` to gather expensive detail (a process list, a device scan) only
while it is on screen. Reaching EOF means the bar is gone — exit.

`popup` is state, not an event stream: it is sent when the state changes, so a
program that misses one is told the truth by the next one. Both kinds are
dropped rather than queued without bound if you stop reading stdin, so read it
from a thread that never blocks on your own work.

## The extension → bar

One *frame* per line on stdout. A frame is everything to draw until the next
one:

```json
{"cell": {"glyph": "󰁹", "text": "sweep +2 · 4m", "color": "green"},
 "header": {"lines": [{"text": "3 running"}, {"text": "3 of 4 slots busy", "color": "muted", "small": true}],
            "action": {"id": "pause", "label": "pause"}},
 "popup": [{"section": "running"},
           {"row": {"lines": [{"text": "sweep"}, {"text": "4m of 1h · #12", "color": "muted", "small": true}],
                    "progress": {"value": 0.07, "color": "green"},
                    "action": {"id": "cancel:12", "glyph": "󰅖"}}}]}
```

| Field | Type | Notes |
|---|---|---|
| `cell` | object or `null` | `null` (or absent) hides the module: no island, no space taken. |
| `cell.glyph` | string | Nerd Font glyph, drawn at icon size before the text. |
| `cell.text` | string | May be empty for an icon-only cell. |
| `cell.color` | role | Colours glyph and text alike. |
| `cell.sparkline` | sparkline | v2: a small trend between the glyph and the text. |
| `cell.right_click` | string | v2: the action id a right-click on the cell sends. Replaces the default of opening the popup. Sent at once, never confirmed. |
| `cell.wheel` | string | v2: the id the wheel over the cell sends as `{"wheel": …}`. |
| `cell.progress` | cell progress | v3: a line filling in under the cell. |
| `header` | row or `null` | The popup's header, pinned above the list. Its first line is the card's title. |
| `popup` | array | The list under the header. Empty (or absent) means the cell is not clickable unless a `header` is sent. |

The popup is a card: the `header` stays on screen and the `popup` list scrolls
under it. Put what the popup *is* and the verb that acts on all of it in the
header — a queue and its pause, a device and its switch — and one row per thing
in the list. A header line is drawn at the popup's title size unless it sets
`small`, so `lines` reads as a title with its state under it.

Unknown fields are rejected, not ignored: a frame with a typo in a key is a
malformed frame.

Popup items:

| Item | Shape |
|---|---|
| Text | `{"text": <text>}` |
| Row | `{"row": {"lines": [<text>, …], "progress": <progress>, "sparkline": <sparkline>, "slider": <slider>, "action": <action>, "actions": [<action>, …], "toggle": <toggle>}}`, every field optional |
| Section | `{"section": "up next"}`: a small label over the rows after it |
| Divider | `"divider"` |

A `<text>` is `{"text": "…", "color": <role>, "small": false}`; `small` picks the
secondary text size.

A `<progress>` is `{"value": 0.5, "color": <role>}`, a thin meter under the
row's lines: a run against its time limit, a transfer. `value` runs from 0 to 1
and is clamped; `color` defaults to `accent`.

A cell's progress (v3) is a hairline under the cell, filling from its left
edge, as under the player's track. It is either `{"value": 0.5}`, a fill that
stands where it is put, or `{"start": <ms>, "end": <ms>}`, in Unix milliseconds
(integer or not), a fill the bar advances itself: empty at `start`, full at
`end`. Use the span for anything that moves with time (a run against its time
limit, a timer): the bar redraws the cell only when the fill crosses a device
pixel, and you send nothing until the span or colour changes. Exactly one of
`value` or both `start` and `end`, with `start` before `end`. The line is the
accent; an optional `"color": <role>` tints it, for a state worth noticing (a
run near its limit). Leave it out otherwise: the cell's `color` already says
how things are, and a line in the text's own colour reads as part of the text.

An action is `{"id": …, "label": …, "glyph": …, "danger": false, "enabled":
true}`. Pressing it sends `{"action": "<id>"}`; `enabled: false` keeps a
spoken-for button visible instead of vanishing (a cancel already requested), and
`danger` paints it as destructive. A `glyph` (a Nerd Font icon) is drawn instead
of the `label`: use it for a verb repeated down a list, where a column of words
would be the loudest thing in the popup, and a label for a one-off or a
question. Send at least one; a button with neither shows its `id`.

Protocol 2 fills a row out. Under its lines, in this order, a row draws its
`progress`, a `sparkline` and a `slider`; on its right, its buttons and then a
`toggle`.

- `actions` is a list of buttons, drawn left to right. A row has `action` or
  `actions`, not both. An empty list is allowed.
- A `<sparkline>` is `{"values": [3, 5, 4], "color": <role>, "min": 0, "max":
  100}`: a filled line through the values, oldest first, at most 256 of them;
  `null` is a missing reading and breaks the line. `color`
  defaults to `accent`. Without `min` the floor is the smaller of 0 and the
  lowest value, and without `max` the top is the highest value.
- A `<slider>` is `{"id": …, "value": 40, "min": 0, "max": 100, "step": 1,
  "live": false, "enabled": true}` (those are the defaults, apart from `id` and
  `value`). `min` must be below `max`, `step` positive, and the range at most
  10000 steps; the top position is always `max`. The bar moves the knob itself
  while it is dragged and sends `{"slider": …}` once the gesture ends, or on
  every change along the drag with `live: true`. A keyboard step is a whole
  gesture. Answer with a frame carrying the value you settled on: until a
  frame arrives after the gesture, the knob stays where the user left it.
- A `<toggle>` is `{"id": …, "on": false, "enabled": true}`. Pressing it sends
  the state it would switch to. The bar does not flip it on its own: it shows
  whatever your next frame says, so a switch you refuse never shows as on.

### Confirmed buttons (v2)

An action with `"confirm"` is armed by the bar on its first press, and sent only
once confirmed: the row is replaced in place by the bar's own confirmation
block, the one power and notifications use, with cancel and a red confirming
chip. A press within 400 ms of arming is the same double click and is ignored;
cancel, Esc, the popup closing, the button disappearing or being disabled in a
later frame, or 8 seconds without an answer all disarm it. You see nothing until
it is confirmed, and then a plain `{"action": "<id>"}`.

`"confirm": true` uses the bar's own words: the label as a question (`Kill?`),
or for a glyph-only button the row's title (`Sweep?`), confirmed by a chip
reading the label, or `confirm`. Or say it yourself:

```json
{"id": "cancel:12", "glyph": "󰅖",
 "confirm": {"title": "Cancel sweep?", "detail": "Stops the run 6m in.", "verb": "cancel run"}}
```

Group rows with sections rather than prefixes: `running`, `up next`, `recent`
say once what each row would otherwise repeat.

Colours are palette roles, never hex, so an extension follows the bar's theme:
`fg`, `muted`, `faint`, `accent`, `green`, `yellow`, `peach`, `red`, and in
protocol 2 `blue`, `mauve` (the bar's colour for memory and VRAM) and `teal`.
The `faint` role keeps secondary text readable in both light and dark palettes.

While an extension reconnects, its last frame stays visible with a reconnecting
status and disabled controls. A restarted or reconfigured program must send a
fresh frame before its actions become available again.

## Rules that keep the bar cheap

- Send a frame only when the pixels would change. A frame identical to the one
  already on screen is dropped, so re-emitting whole state costs nothing but
  your own work; anything else is a repaint.
- Do not poll on a timer to see whether something changed; subscribe to the
  thing itself (a socket, a D-Bus signal, `inotify`). A timer is only for
  something that genuinely moves on its own, like an elapsed time — and then at
  the resolution you actually display.
- Keep a frame under 256 KiB, newline included. A longer line is a runaway
  writer, not a bar cell: the bar stops reading and restarts the program.
- A malformed frame is logged and ignored; the last good frame stays on screen.

## Native worked example

Install the bundled extension from the repository:

```sh
cargo install --path . --bin cosmicbar-mlq
```

Ensure Cargo's installation directory (normally `~/.cargo/bin`) is on the
bar's `PATH`, or use the installed binary's absolute path in `command`.
Install it alongside the bar it came with: frames use the protocol items of
their version, and a bar rejects a frame with items it does not know.

The complete implementation is
[`src/bin/cosmicbar-mlq/`](../src/bin/cosmicbar-mlq/), and speaks protocol 3
(2 against a bar that answers 2). It subscribes to mlqd's
version-8 length-prefixed JSON socket protocol, accepting frames up to 1 MiB.
It looks for `$XDG_RUNTIME_DIR/mlqueue/mlqd.sock`, falling back to
`$XDG_STATE_HOME/mlqueue/runtime/mlqd.sock` (or
`~/.local/state/mlqueue/runtime/mlqd.sock` when `XDG_STATE_HOME` is unset).
No queue polling or external interpreter is involved.

The cell shows the longest-running job and its elapsed time, with `+N` for
the other jobs running or queued behind it (`ppo +3 · 12m`) and, when that job
has a time limit, a line filling in under the cell across it that turns peach at 80%. With nothing
running what is left (`2 queued`, `1 held`, `1 lost`); an empty queue hides
it. The popup's header counts running, queued and held jobs over the slot use
or the reason nothing starts (paused, admission blocked), beside a pinned
pause/resume button. Under it, sections list:

- **lost contact**: runs mlqd can no longer supervise (its `needs_attention`
  state). The command may still be alive and its slot stays taken until
  `mlq recover` settles it; the header counts these first.
- **running**: longest first, with elapsed time and, for a job with a time
  limit, a meter that turns peach at 80%. While the popup is open each row
  also shows the job's VRAM and cpu (`12.7G vram · 96% cpu`, where 100% is one
  core), and the header what all jobs hold together.
- **up next**: in the order the scheduler will take them, each with what it
  waits for in words (`next · when a slot frees`, `after <job>`) rather than
  mlqd's eligibility code.
- **held**: jobs that start only once released, kept apart from the ones that
  are coming. A held job's button releases it rather than cancelling it;
  `mlq cancel` still does that.
- **recent**: the last three jobs finished in the past day, with their outcome
  (`failed · exit 1 · 13:08`); a failed or lost one can be retried.

Cancel is a confirmed button: the bar asks in the row (`Cancel sweep?`, with
how long the run has been going) and sends the cancel only once confirmed. A
separate task serializes mutations so a slow response cannot
hold up popup notifications. Failed mutations appear in the popup until a
successful mutation or a new snapshot clears the error.

Per-job usage is read only while the popup is open with a job running, every
two seconds (the first cpu reading half a second after opening, since cpu is a
difference between two samples). A process belongs to a job when its
environment carries the `MLQ_JOB_ID` mlqd gives every attempt, which children
inherit. Its cpu comes from `/proc/<pid>/stat`; VRAM from the DRM `fdinfo` of
its render node descriptors (`drm-resident-vram`: amdgpu and most kernel
drivers, each DRM client counted once per job) and from NVML for NVIDIA. With
the popup shut none of this runs.

Elapsed times refresh at the next displayed digit: seconds for the first
minute, then minutes. With the popup closed only the cell's headline controls
that cadence; opening it includes every visible run. Job start estimates stay
fixed through unrelated status updates. A disconnected daemon leaves the last
snapshot visible, mutes a running cell and marks the header as reconnecting.
Reconnections back off through 1, 2, 5, 10 and 30 seconds, resetting after a
60-second healthy session. Stdin EOF or a broken stdout pipe ends the extension.
