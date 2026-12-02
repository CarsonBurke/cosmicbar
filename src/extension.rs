//! Extension protocol: a bar cell and its popup, driven by another process.
//!
//! An extension is a long-lived program the bar spawns once. It writes one JSON
//! object per line on stdout — a *frame*, everything the bar should draw for it
//! right now — and reads one JSON object per line on stdin: whether its popup is
//! open, and which of its controls was used.
//!
//! The shape is deliberately push-only. Nothing here has an interval, because a
//! bar that polls is the thing this program exists to replace: an extension
//! sends a frame when its own source told it something changed, and the bar
//! draws exactly what it was last sent.
//!
//! ```text
//! ext  -> {"hello":{"protocol":3}}          optional, first line only
//! bar  -> {"hello":{"protocol":3}}          the version the bar will read
//! bar  -> {"popup":true}                    the popup just opened
//! ext  -> {"cell":{"glyph":"","text":"2 running"},"popup":[...]}
//! bar  -> {"action":"cancel:2910"}          a popup button was pressed
//! ext  -> {"cell":...,"popup":[...]}        the answer is the next frame
//! ```
//!
//! A frame's `header` is the one part of a popup that does not scroll: what the
//! popup is and the verb that acts on all of it — a queue and its pause, an
//! adapter and its switch — belong there rather than at the bottom of a list
//! that walks away from them.
//!
//! The protocol is a drawing contract, not a widget toolkit: colours are palette
//! roles rather than hex, so an extension inherits the bar's theme, and every
//! control is drawn and debounced by the bar.
//!
//! ## Versions
//!
//! Protocol 1 is what an extension speaks unless it says otherwise: text, rows
//! with a meter, one button per row. Protocol 2 is opted into with a
//! `{"hello":{"protocol":2}}` first line and adds sliders, toggles, sparklines,
//! several buttons per row, buttons the bar confirms before sending, cell
//! right-click and wheel verbs, and three more palette roles. Protocol 3 adds a
//! progress line under the cell, which can run on the bar's clock.
//!
//! One set of types parses all three. A frame is then [`Frame::check`]ed against the
//! version the extension asked for, so a protocol 1 program still has every
//! field it did not know about rejected — a typo is a malformed frame, not a
//! silently missing control — and a protocol 2 field in a protocol 1 frame says
//! which hello it is missing.
//!
//! `src/bin/cosmicbar-mlq/` holds a working native example.

use std::sync::Arc;
use std::time::Duration;

use cosmic::iced::futures::{SinkExt, Stream};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as Process;
use tokio::sync::mpsc;

/// The newest protocol this bar reads. An extension asking for a later one is
/// answered with this, and can fall back or exit.
pub const PROTOCOL: u32 = 3;

/// Ladder for an extension that exits: a program that cannot start must not be
/// respawned in a loop, but one that crashed should come back.
const RESTART_BACKOFF_SECS: [u64; 5] = [1, 2, 5, 15, 60];
/// A run this long was healthy, so the next failure starts the ladder over.
const STABLE_RUN: Duration = Duration::from_secs(60);
/// A frame longer than this is a runaway writer, not a bar cell.
const MAX_FRAME_BYTES: usize = 1 << 18;
/// Commands buffered for an extension that is not reading its stdin. Deeper than
/// any burst of clicks a pointer can produce, shallow enough that a wedged
/// extension is noticed instead of growing a queue.
const COMMAND_QUEUE: usize = 16;
/// Points in one sparkline. Each is a vertex of the line the bar draws, and a
/// popup is a few hundred pixels wide: more points than that is drawing the
/// same pixel twice.
pub const MAX_SPARKLINE: usize = 256;
/// Positions on one slider. Past this a slider is a float the pointer cannot
/// place anyway, and the bar steps through positions as integers.
pub const MAX_SLIDER_STEPS: f64 = 10_000.0;

/// One frame: everything the bar draws for this extension until the next one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    /// The bar cell. `null` hides the module: an extension with nothing to say
    /// takes no bar space, the way the built-in modules do.
    #[serde(default)]
    pub cell: Option<Cell>,
    /// The popup's header: its title, the state under it, and the action that
    /// applies to the whole thing. Drawn above the list and pinned there, so a
    /// hundred rows cannot scroll it away.
    #[serde(default)]
    pub header: Option<Row>,
    /// Popup body, top to bottom. Empty means the cell is not clickable.
    #[serde(default)]
    pub popup: Vec<Item>,
}

/// The bar cell: a nerd-font glyph, text beside it, and one colour for both.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cell {
    #[serde(default)]
    pub glyph: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub color: Role,
    /// v2: a trend between the glyph and the text.
    #[serde(default)]
    pub sparkline: Option<Box<Sparkline>>,
    /// v2: the id a right-click on the cell sends as an action. It replaces the
    /// bar's default of opening the popup, like a built-in module's verb does.
    #[serde(default)]
    pub right_click: Option<String>,
    /// v2: the id the wheel over the cell sends, with whole notches.
    #[serde(default)]
    pub wheel: Option<String>,
    /// v3: a line filling in under the cell.
    #[serde(default)]
    pub progress: Option<CellProgress>,
}

/// v3: how far along the cell's subject is: a fixed `value`, or a span of wall
/// clock from `start` to `end` that the bar advances on its own, so a timed
/// run moves without the extension sending a frame per pixel.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellProgress {
    /// From 0 to 1; anything outside is clamped.
    #[serde(default)]
    pub value: Option<f32>,
    /// Unix milliseconds at which the line is empty. A JSON number of either
    /// kind: `Date.now()` is an integer, `time.time() * 1000` is not.
    #[serde(default)]
    pub start: Option<f64>,
    /// Unix milliseconds at which the line is full.
    #[serde(default)]
    pub end: Option<f64>,
    /// Tints the line toward a role, for a state worth noticing (a run near
    /// its limit). Absent, it is the accent: a cell's colour is its text's,
    /// and a line in that colour under that text reads as part of it.
    #[serde(default)]
    pub color: Option<Role>,
}

impl CellProgress {
    /// As the player's [`crate::progress::Playhead`]: a span runs at real time
    /// from its start, a fixed value stands still. Only for a checked frame.
    pub fn playhead(&self) -> crate::progress::Playhead {
        use crate::progress::Playhead;
        match (self.start, self.end, self.value) {
            // Float to integer casts saturate, so no span overflows here.
            (Some(start), Some(end), _) => Playhead {
                position_us: 0,
                sampled_ms: start as i64,
                rate: 1.0,
                length_us: (((end - start) * 1000.0) as i64).max(1),
            },
            (_, _, value) => Playhead {
                position_us: (f64::from(value.unwrap_or(0.0).clamp(0.0, 1.0)) * 1e6) as i64,
                sampled_ms: 0,
                rate: 0.0,
                length_us: 1_000_000,
            },
        }
    }
}

/// One entry in a popup, in the order the extension listed them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Item {
    /// A line of text on its own.
    Text(Line),
    /// Lines stacked on the left, with optional controls on the right: a job
    /// with a cancel, a device with a connect, a setting with its switch.
    Row(Row),
    /// The small label over a group of rows: `running`, `up next`, `recent`.
    Section(String),
    /// A hairline between sections.
    Divider,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Line {
    pub text: String,
    #[serde(default)]
    pub color: Role,
    /// Draw at the popup's secondary size, for detail under a title.
    #[serde(default)]
    pub small: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    #[serde(default)]
    pub lines: Vec<Line>,
    /// A meter under the lines: a run against its time limit, a transfer.
    #[serde(default)]
    pub progress: Option<Progress>,
    /// v2: a trend under the lines. The v2 parts of a row are boxed: most rows
    /// have none of them, and an `Item` is as large as its largest row.
    #[serde(default)]
    pub sparkline: Option<Box<Sparkline>>,
    /// v2: a level the user sets, under the lines.
    #[serde(default)]
    pub slider: Option<Box<Slider>>,
    /// One button on the right.
    #[serde(default)]
    pub action: Option<Action>,
    /// v2: several buttons on the right, in order. Not with `action`.
    #[serde(default)]
    pub actions: Option<Vec<Action>>,
    /// v2: a switch on the right, after any buttons.
    #[serde(default)]
    pub toggle: Option<Box<Toggle>>,
}

impl Row {
    /// The row's buttons, whichever field carried them.
    pub fn buttons(&self) -> &[Action] {
        match (&self.actions, &self.action) {
            (Some(actions), _) => actions,
            (None, Some(action)) => std::slice::from_ref(action),
            (None, None) => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Progress {
    /// How full, from 0 to 1; anything outside is clamped.
    pub value: f32,
    #[serde(default = "accent")]
    pub color: Role,
}

fn accent() -> Role {
    Role::Accent
}

/// A run of values drawn as a filled line, oldest on the left.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sparkline {
    /// `null` is a slot with no reading, held as `NaN`: the line breaks there
    /// rather than bridging the gap (see [`crate::plot`]).
    #[serde(deserialize_with = "gappy")]
    pub values: Vec<f32>,
    #[serde(default = "accent")]
    pub color: Role,
    /// The value at the bottom edge. Defaults to the smaller of 0 and the
    /// lowest value, so a load reads against zero rather than its own minimum.
    #[serde(default)]
    pub min: Option<f32>,
    /// The value at the top edge. Defaults to the highest value.
    #[serde(default)]
    pub max: Option<f32>,
}

/// Sparkline values, with `null` read as a gap.
fn gappy<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<f32>, D::Error> {
    let values = Vec::<Option<f32>>::deserialize(deserializer)?;
    Ok(values.into_iter().map(|v| v.unwrap_or(f32::NAN)).collect())
}

/// A level the user sets. The bar moves the knob itself while it is dragged
/// and sends the value when the gesture ends (or along it, with `live`); the
/// extension answers with a frame carrying the value it settled on.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slider {
    pub id: String,
    pub value: f64,
    #[serde(default)]
    pub min: f64,
    #[serde(default = "hundred")]
    pub max: f64,
    #[serde(default = "one")]
    pub step: f64,
    /// Send every value along a drag rather than only where it ends: a volume
    /// you want to hear move, not a DDC write per pixel.
    #[serde(default)]
    pub live: bool,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
}

fn hundred() -> f64 {
    100.0
}

fn one() -> f64 {
    1.0
}

impl Slider {
    /// Positions from `min` to `max`, as the bar's integer slider counts them.
    pub fn positions(&self) -> u32 {
        ((self.max - self.min) / self.step).round() as u32
    }

    /// `value` as a position, clamped into range.
    pub fn position(&self, value: f64) -> u32 {
        (((value - self.min) / self.step).round().max(0.0) as u32).min(self.positions())
    }

    /// The value a position stands for. The top position is `max` itself, even
    /// when the range is not a whole number of steps.
    pub fn value_at(&self, position: u32) -> f64 {
        match position >= self.positions() {
            true => self.max,
            false => self.min + f64::from(position) * self.step,
        }
    }
}

/// A switch. Pressing it sends the state it would switch *to*; the bar does
/// not flip it until a frame says so, so a refused switch never shows as on.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Toggle {
    pub id: String,
    pub on: bool,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
}

/// A button on a popup row. Pressing it sends `id` back to the extension, which
/// answers with the next frame — the bar never guesses what a press did.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub id: String,
    /// The button's word. A button with a `glyph` shows the glyph instead: the
    /// quiet form for a verb repeated down a list, where a column of words is
    /// the loudest thing in the popup.
    #[serde(default)]
    pub label: String,
    /// A nerd-font glyph, drawn in place of the label.
    #[serde(default)]
    pub glyph: String,
    /// Paint it as a destructive action: cancel, disconnect, kill.
    #[serde(default)]
    pub danger: bool,
    /// A disabled button still reads as an affordance that is spoken for — a
    /// cancel already requested — instead of vanishing.
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// v2: the bar arms this button inline on its first press and sends it only
    /// once confirmed, so the extension never sees an unconfirmed press.
    #[serde(default)]
    pub confirm: Option<Confirmation>,
}

impl Action {
    /// Whether the bar confirms this button before sending it.
    pub fn confirms(&self) -> bool {
        matches!(
            self.confirm,
            Some(Confirmation::Flag(true) | Confirmation::Ask(_))
        )
    }

    /// The confirmation's words, where the extension chose any.
    pub fn ask(&self) -> Option<&Ask> {
        match &self.confirm {
            Some(Confirmation::Ask(ask)) => Some(ask),
            _ => None,
        }
    }
}

/// `"confirm": true` for the bar's own words, or an object for the
/// extension's. Kept as written, rather than folded to an `Option`, so that a
/// protocol 1 frame carrying `"confirm": false` is still a field it does not
/// have.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum Confirmation {
    Flag(bool),
    Ask(Box<Ask>),
}

/// What an armed button says. Every field falls back to something built from
/// the button and its row.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ask {
    /// The question: `Cancel sweep?`. Defaults to the button's label, or the
    /// row's title, with a question mark.
    #[serde(default)]
    pub title: Option<String>,
    /// What it will cost: `52 minutes of training are lost`.
    #[serde(default)]
    pub detail: Option<String>,
    /// The confirming chip's word: `cancel run`. Defaults to the label, or
    /// `confirm`.
    #[serde(default)]
    pub verb: Option<String>,
}

fn enabled_by_default() -> bool {
    true
}

/// Palette roles, so an extension colours by meaning and follows the theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[default]
    Fg,
    Muted,
    /// Faintest readable text: a path or an id under a name.
    Faint,
    Accent,
    Green,
    Yellow,
    Peach,
    Red,
    /// v2.
    Blue,
    /// v2: the bar's colour for memory, VRAM included.
    Mauve,
    /// v2.
    Teal,
}

impl Role {
    pub fn color(self, palette: &crate::theme::Palette) -> cosmic::iced::Color {
        match self {
            Role::Fg => palette.fg(),
            Role::Muted => palette.muted(),
            Role::Faint => palette.faint(),
            Role::Accent => palette.accent(),
            Role::Green => palette.green,
            Role::Yellow => palette.yellow,
            Role::Peach => palette.peach,
            Role::Red => palette.red,
            Role::Blue => palette.blue,
            Role::Mauve => palette.mauve,
            Role::Teal => palette.teal,
        }
    }

    fn since(self) -> u32 {
        match self {
            Role::Blue | Role::Mauve | Role::Teal => 2,
            _ => 1,
        }
    }
}

/// Why a frame that parsed is still not drawn.
#[derive(Debug, Clone, PartialEq)]
pub enum Invalid {
    /// A field from a later protocol than the one the extension asked for.
    Version { field: &'static str, since: u32 },
    /// A value the bar cannot draw: an empty id, a slider with no range.
    Value(String),
}

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Version { field, since } => write!(
                f,
                "`{field}` needs protocol {since}: send {{\"hello\":{{\"protocol\":{since}}}}} as the first line"
            ),
            Self::Value(why) => f.write_str(why),
        }
    }
}

impl Frame {
    /// Hold the frame to the protocol the extension negotiated, and to what the
    /// bar can draw. Run once per frame on the reader, never per view.
    pub fn check(&self, protocol: u32) -> Result<(), Invalid> {
        let check = Check { protocol };
        if let Some(cell) = &self.cell {
            check.cell(cell)?;
        }
        if let Some(header) = &self.header {
            check.row(header)?;
        }
        for item in &self.popup {
            match item {
                Item::Text(line) => check.line(line)?,
                Item::Row(row) => check.row(row)?,
                Item::Section(_) | Item::Divider => {}
            }
        }
        Ok(())
    }

    /// Every row, header first, in the order they are drawn.
    fn rows(&self) -> impl Iterator<Item = &Row> {
        self.header
            .iter()
            .chain(self.popup.iter().filter_map(|item| match item {
                Item::Row(row) => Some(row),
                _ => None,
            }))
    }

    /// The button `id` names, and its row. The first one, when an extension
    /// gives two buttons the same id: they say the same thing to it anyway.
    pub fn button(&self, id: &str) -> Option<(&Row, &Action)> {
        self.rows().find_map(|row| {
            row.buttons()
                .iter()
                .find(|action| action.id == id)
                .map(|action| (row, action))
        })
    }

    /// The slider `id` names.
    pub fn slider(&self, id: &str) -> Option<&Slider> {
        self.rows()
            .filter_map(|row| row.slider.as_deref())
            .find(|slider| slider.id == id)
    }

    /// The switch `id` names.
    pub fn toggle(&self, id: &str) -> Option<&Toggle> {
        self.rows()
            .filter_map(|row| row.toggle.as_deref())
            .find(|toggle| toggle.id == id)
    }
}

struct Check {
    protocol: u32,
}

impl Check {
    fn since(&self, field: &'static str, since: u32) -> Result<(), Invalid> {
        match self.protocol >= since {
            true => Ok(()),
            false => Err(Invalid::Version { field, since }),
        }
    }

    fn role(&self, role: Role) -> Result<(), Invalid> {
        self.since("color", role.since())
    }

    fn id(id: &str, what: &str) -> Result<(), Invalid> {
        match id.is_empty() {
            true => Err(Invalid::Value(format!("a {what} needs a non-empty `id`"))),
            false => Ok(()),
        }
    }

    fn cell(&self, cell: &Cell) -> Result<(), Invalid> {
        self.role(cell.color)?;
        if let Some(sparkline) = &cell.sparkline {
            self.since("sparkline", 2)?;
            self.sparkline(sparkline)?;
        }
        if let Some(id) = &cell.right_click {
            self.since("right_click", 2)?;
            Self::id(id, "right_click")?;
        }
        if let Some(id) = &cell.wheel {
            self.since("wheel", 2)?;
            Self::id(id, "wheel")?;
        }
        if let Some(progress) = &cell.progress {
            self.since("progress", 3)?;
            if let Some(color) = progress.color {
                self.role(color)?;
            }
            match (progress.value, progress.start, progress.end) {
                (Some(value), None, None) if value.is_finite() => {}
                (None, Some(start), Some(end))
                    if start.is_finite() && end.is_finite() && start < end => {}
                _ => {
                    return Err(Invalid::Value(
                        "a cell's `progress` has a finite `value`, or a `start` before its `end`"
                            .into(),
                    ));
                }
            }
        }
        Ok(())
    }

    fn line(&self, line: &Line) -> Result<(), Invalid> {
        self.role(line.color)
    }

    fn row(&self, row: &Row) -> Result<(), Invalid> {
        for line in &row.lines {
            self.line(line)?;
        }
        if let Some(progress) = &row.progress {
            self.role(progress.color)?;
        }
        if let Some(sparkline) = &row.sparkline {
            self.since("sparkline", 2)?;
            self.sparkline(sparkline)?;
        }
        if let Some(slider) = &row.slider {
            self.since("slider", 2)?;
            Self::id(&slider.id, "slider")?;
            let sane = [slider.value, slider.min, slider.max, slider.step]
                .iter()
                .all(|value| value.is_finite());
            if !sane || slider.min >= slider.max || slider.step <= 0.0 {
                return Err(Invalid::Value(format!(
                    "slider `{}` needs finite numbers, `min` below `max` and a positive `step`",
                    slider.id
                )));
            }
            if (slider.max - slider.min) / slider.step > MAX_SLIDER_STEPS {
                return Err(Invalid::Value(format!(
                    "slider `{}` has more than {MAX_SLIDER_STEPS} steps",
                    slider.id
                )));
            }
        }
        // An empty `actions` is allowed: it is how a row says it has no buttons
        // right now without switching field.
        if row.actions.is_some() {
            self.since("actions", 2)?;
            if row.action.is_some() {
                return Err(Invalid::Value(
                    "a row has `action` or `actions`, not both".into(),
                ));
            }
        }
        for action in row.buttons() {
            Self::id(&action.id, "button")?;
            if action.confirm.is_some() {
                self.since("confirm", 2)?;
            }
        }
        if let Some(toggle) = &row.toggle {
            self.since("toggle", 2)?;
            Self::id(&toggle.id, "toggle")?;
        }
        Ok(())
    }

    fn sparkline(&self, sparkline: &Sparkline) -> Result<(), Invalid> {
        self.role(sparkline.color)?;
        if sparkline.values.len() > MAX_SPARKLINE {
            return Err(Invalid::Value(format!(
                "a sparkline has at most {MAX_SPARKLINE} values"
            )));
        }
        // `NaN` can only be a `null` gap; an infinity is a number too large
        // for an `f32`.
        let mut bounds = sparkline.min.iter().chain(&sparkline.max);
        if sparkline.values.iter().any(|v| v.is_infinite()) || !bounds.all(|v| v.is_finite()) {
            return Err(Invalid::Value("sparkline values must be finite".into()));
        }
        if let (Some(min), Some(max)) = (sparkline.min, sparkline.max)
            && min >= max
        {
            return Err(Invalid::Value(
                "a sparkline's `min` must be below its `max`".into(),
            ));
        }
        Ok(())
    }
}

/// The first line an extension may send: the protocol it speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub hello: Version,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Version {
    pub protocol: u32,
}

/// The version both sides speak, or `None` for a hello that asks for none.
fn negotiate(asked: u32) -> Option<u32> {
    (asked >= 1).then(|| asked.min(PROTOCOL))
}

/// What the bar tells an extension. One line of JSON each, same as frames.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Command {
    /// The answer to a hello: the protocol the bar will hold frames to.
    Hello { hello: Version },
    /// The popup opened or closed. An extension that has expensive detail —
    /// a process list, a device scan — reads this and gathers it only while the
    /// popup is on screen, exactly as the built-in modules do.
    Popup { popup: bool },
    /// A button was pressed (and confirmed, if it asks for that), or the cell
    /// right-clicked.
    Action { action: String },
    /// v2: a slider settled on a value.
    Slider { slider: SliderValue },
    /// v2: a switch was pressed; `on` is the state asked for.
    Toggle { toggle: ToggleValue },
    /// v2: the wheel turned over the cell.
    Wheel { wheel: WheelValue },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SliderValue {
    pub id: String,
    pub value: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToggleValue {
    pub id: String,
    pub on: bool,
}

/// Whole notches, positive away from the user. A high-resolution wheel's
/// fractions are added up by the bar, so an extension never sees `0.04`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WheelValue {
    pub id: String,
    pub steps: i32,
}

/// One line from an extension, read against the protocol it negotiated.
#[derive(Debug, PartialEq)]
enum Decoded {
    /// A first-line hello; the version agreed on.
    Hello(u32),
    Frame(Box<Frame>),
    Malformed(String),
}

/// Decode one non-blank line. `protocol` is `None` until the first line has
/// been seen: a hello there sets it, and anything else settles on protocol 1
/// and is read as a frame. A hello after that is a frame with an unknown field.
fn decode(protocol: &mut Option<u32>, line: &[u8]) -> Decoded {
    let speaks = match *protocol {
        Some(speaks) => speaks,
        None => match serde_json::from_slice::<Hello>(line) {
            Ok(hello) => {
                let agreed = negotiate(hello.hello.protocol).unwrap_or_else(|| {
                    log::warn!(
                        "extension asked for protocol {}, which does not exist; reading protocol 1",
                        hello.hello.protocol
                    );
                    1
                });
                *protocol = Some(agreed);
                return Decoded::Hello(agreed);
            }
            Err(_) => *protocol.insert(1),
        },
    };
    match serde_json::from_slice::<Frame>(line) {
        Err(error) => Decoded::Malformed(error.to_string()),
        Ok(frame) => match frame.check(speaks) {
            Ok(()) => Decoded::Frame(Box::new(frame)),
            Err(invalid) => Decoded::Malformed(invalid.to_string()),
        },
    }
}

/// What a running extension hands the bar.
#[derive(Debug, Clone)]
pub enum Event {
    /// The process is up; this is the pipe to its stdin.
    Started(mpsc::Sender<Command>),
    Frame(Arc<Frame>),
    /// The process exited or could not be started; the ladder is retrying.
    Stopped,
}

/// Run one extension, restarting it when it exits.
///
/// The command is the identity of this subscription: editing it in the config
/// stops the old program and starts the new one.
pub fn stream(command: Arc<[String]>) -> impl Stream<Item = Event> {
    cosmic::iced::stream::channel(8, async move |mut sender| {
        let mut attempt = 0usize;
        loop {
            let started = std::time::Instant::now();
            match run(&command, &mut sender).await {
                // The bar dropped the subscription.
                Ok(false) => return,
                Ok(true) => log::debug!("extension {:?} exited", command.first()),
                Err(error) => log::warn!("extension {:?}: {error}", command.first()),
            }
            if sender.send(Event::Stopped).await.is_err() {
                return;
            }
            if started.elapsed() >= STABLE_RUN {
                attempt = 0;
            }
            let delay = RESTART_BACKOFF_SECS[attempt.min(RESTART_BACKOFF_SECS.len() - 1)];
            attempt = attempt.saturating_add(1);
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    })
}

/// One run of the program. `Ok(false)` means the bar is gone and the stream
/// should end; `Ok(true)` means the program exited and the caller should retry.
async fn run(
    command: &[String],
    sender: &mut cosmic::iced::futures::channel::mpsc::Sender<Event>,
) -> anyhow::Result<bool> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| anyhow::anyhow!("empty command"))?;
    let mut command = Process::new(program);
    let mut child = crate::session::die_with_bar(&mut command)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        // stderr is the extension's log; it belongs in the bar's journal.
        .stderr(std::process::Stdio::inherit())
        // A bar that goes away must not leave its extensions running.
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin piped");
    let stdout = child.stdout.take().expect("stdout piped");

    let (commands, mut inbox) = mpsc::channel(COMMAND_QUEUE);
    // Kept to answer a hello: the reader is the one that sees it.
    let answer = commands.clone();
    if sender.send(Event::Started(commands)).await.is_err() {
        return Ok(false);
    }
    // Writing to the child is its own task: an extension that stops reading
    // must not block the bar's frames behind a full pipe.
    let writer = tokio::spawn(async move {
        while let Some(command) = inbox.recv().await {
            let Ok(mut line) = serde_json::to_vec(&command) else {
                continue;
            };
            line.push(b'\n');
            if stdin.write_all(&line).await.is_err() || stdin.flush().await.is_err() {
                return;
            }
        }
    });

    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    let mut last: Option<Arc<Frame>> = None;
    // Undecided until the first line: a hello there, or protocol 1.
    let mut protocol: Option<u32> = None;
    let alive = loop {
        line.clear();
        // Capped while the line is being read, not once it is already resident:
        // a writer that never sends a newline must not grow the bar's heap.
        let read = (&mut reader)
            .take(MAX_FRAME_BYTES as u64)
            .read_until(b'\n', &mut line)
            .await;
        match read {
            // Clean EOF, or a pipe that broke: the process is done either way.
            Ok(0) => break true,
            Ok(_) => {}
            Err(error) => {
                log::debug!("extension {program}: {error}");
                break true;
            }
        }
        if !line.ends_with(b"\n") {
            // The cap, or EOF mid-line. The tail of an over-long frame is not a
            // frame either, and resynchronising to the writer's garbage is worth
            // less than the restart ladder.
            log::warn!("extension {program}: frame over {MAX_FRAME_BYTES} bytes");
            break true;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match decode(&mut protocol, &line) {
            Decoded::Hello(agreed) => {
                // Answered even for a version the bar cannot speak, so an
                // extension waiting on the answer learns what it got.
                let _ = answer.try_send(Command::Hello {
                    hello: Version { protocol: agreed },
                });
            }
            // A malformed frame is the extension's bug: keep the last good one
            // on screen and say so, rather than tearing the module down.
            Decoded::Malformed(error) => log::warn!("extension {program}: {error}"),
            Decoded::Frame(frame) => {
                // A frame identical to the one on screen is not a repaint. An
                // extension that re-emits its whole state per source event is
                // well within the protocol; it must not cost the bar a layout
                // and a redraw apiece.
                if last.as_deref() == Some(&*frame) {
                    continue;
                }
                let frame = Arc::new(*frame);
                last = Some(frame.clone());
                if sender.send(Event::Frame(frame)).await.is_err() {
                    break false;
                }
            }
        }
    };

    writer.abort();
    // The child is killed on drop, but reaping it here keeps a restart loop from
    // leaving zombies behind between attempts.
    let _ = child.kill().await;
    Ok(alive)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grouped_popup_parses() {
        let frame: Frame = serde_json::from_str(
            r#"{"cell": null, "popup": [
                {"section": "running"},
                {"row": {
                    "lines": [{"text": "train"}, {"text": "50m of 1h", "color": "green", "small": true}],
                    "progress": {"value": 0.83, "color": "peach"},
                    "action": {"id": "cancel:1", "glyph": "󰅖"}
                }},
                {"row": {"lines": [{"text": "sweep"}], "action": {"id": "cancel:2", "label": "cancel?", "danger": true}}},
                "divider"
            ]}"#,
        )
        .unwrap();
        assert_eq!(frame.popup[0], Item::Section("running".into()));
        let Item::Row(row) = &frame.popup[1] else {
            panic!("{:?}", frame.popup[1]);
        };
        assert_eq!(
            row.progress,
            Some(Progress {
                value: 0.83,
                color: Role::Peach
            })
        );
        let action = row.action.as_ref().unwrap();
        assert_eq!(
            (action.label.as_str(), action.glyph.as_str()),
            ("", "\u{f0156}")
        );
    }

    #[test]
    fn a_progress_defaults_to_the_accent() {
        let row: Row = serde_json::from_str(r#"{"progress": {"value": 1.5}}"#).unwrap();
        assert_eq!(row.progress.unwrap().color, Role::Accent);
    }

    #[test]
    fn older_frames_still_parse() {
        let frame: Frame = serde_json::from_str(
            r#"{"popup": [{"row": {"lines": [{"text": "a"}], "action": {"id": "x", "label": "go"}}}]}"#,
        )
        .unwrap();
        assert_eq!(frame.popup.len(), 1);
    }

    /// Decode `lines` in order, as the reader would.
    fn session(lines: &[&str]) -> Vec<Decoded> {
        let mut protocol = None;
        lines
            .iter()
            .map(|line| decode(&mut protocol, line.as_bytes()))
            .collect()
    }

    fn malformed(decoded: &Decoded) -> &str {
        match decoded {
            Decoded::Malformed(error) => error,
            other => panic!("expected a malformed frame, got {other:?}"),
        }
    }

    const V2_ROW: &str = r#"{"popup": [{"row": {
        "lines": [{"text": "fan", "color": "teal"}],
        "sparkline": {"values": [1, 2, 3], "color": "mauve"},
        "slider": {"id": "speed", "value": 40, "live": true},
        "actions": [{"id": "auto", "label": "auto"},
                    {"id": "off", "glyph": "x", "danger": true, "confirm": {"title": "Stop the fan?"}}],
        "toggle": {"id": "quiet", "on": true}
    }}]}"#;

    #[test]
    fn a_hello_negotiates_and_is_answered() {
        let decoded = session(&[r#"{"hello":{"protocol":2}}"#, V2_ROW]);
        assert_eq!(decoded[0], Decoded::Hello(2));
        let Decoded::Frame(frame) = &decoded[1] else {
            panic!("{:?}", decoded[1]);
        };
        let Item::Row(row) = &frame.popup[0] else {
            panic!()
        };
        assert_eq!(row.buttons().len(), 2);
        assert!(row.buttons()[1].confirms());
        assert_eq!(
            row.buttons()[1].ask().unwrap().title.as_deref(),
            Some("Stop the fan?")
        );
        assert_eq!(frame.toggle("quiet").map(|toggle| toggle.on), Some(true));
        assert_eq!(frame.slider("speed").map(|slider| slider.max), Some(100.0));
    }

    #[test]
    fn a_later_protocol_is_answered_with_this_one() {
        assert_eq!(
            session(&[r#"{"hello":{"protocol":7}}"#])[0],
            Decoded::Hello(PROTOCOL)
        );
        // Zero is not a protocol: it is read as 1, and said so.
        let decoded = session(&[r#"{"hello":{"protocol":0}}"#, V2_ROW]);
        assert_eq!(decoded[0], Decoded::Hello(1));
        assert!(malformed(&decoded[1]).contains("needs protocol 2"));
    }

    #[test]
    fn without_a_hello_every_v2_field_is_refused() {
        let frames = [
            V2_ROW,
            r#"{"cell": {"text": "a", "color": "blue"}}"#,
            r#"{"cell": {"text": "a", "wheel": "volume"}}"#,
            r#"{"cell": {"text": "a", "right_click": "mute"}}"#,
            r#"{"cell": {"text": "a", "sparkline": {"values": []}}}"#,
            r#"{"popup": [{"text": {"text": "a", "color": "mauve"}}]}"#,
            r#"{"popup": [{"row": {"actions": []}}]}"#,
            r#"{"popup": [{"row": {"toggle": {"id": "t", "on": false}}}]}"#,
            r#"{"popup": [{"row": {"slider": {"id": "s", "value": 1}}}]}"#,
            r#"{"popup": [{"row": {"sparkline": {"values": [1]}}}]}"#,
            r#"{"popup": [{"row": {"progress": {"value": 1, "color": "teal"}}}]}"#,
            // Even a confirm that asks for nothing is a field v1 does not have.
            r#"{"header": {"action": {"id": "x", "confirm": false}}}"#,
        ];
        for frame in frames {
            let error = malformed(&session(&[frame])[0]).to_owned();
            assert!(error.contains("needs protocol 2"), "{frame}: {error}");
        }
    }

    #[test]
    fn cell_progress_needs_protocol_3_and_one_way_to_say_where_it_is() {
        let span = r#"{"cell": {"text": "a", "progress": {"start": 1000, "end": 61000.0, "color": "green"}}}"#;
        let decoded = session(&[r#"{"hello":{"protocol":2}}"#, span]);
        assert!(malformed(&decoded[1]).contains("needs protocol 3"));

        let decoded = session(&[r#"{"hello":{"protocol":3}}"#, span]);
        assert_eq!(decoded[0], Decoded::Hello(3));
        let Decoded::Frame(frame) = &decoded[1] else {
            panic!("{:?}", decoded[1]);
        };
        let playhead = frame.cell.as_ref().unwrap().progress.unwrap().playhead();
        assert!((playhead.fraction(31_000) - 0.5).abs() < 1e-9);
        assert_eq!(playhead.fraction(0), 0.0);
        assert_eq!(playhead.fraction(120_000), 1.0);

        let fixed = session(&[
            r#"{"hello":{"protocol":3}}"#,
            r#"{"cell": {"progress": {"value": 0.25}}}"#,
        ]);
        let Decoded::Frame(frame) = &fixed[1] else {
            panic!("{:?}", fixed[1]);
        };
        let progress = frame.cell.as_ref().unwrap().progress.unwrap();
        assert_eq!(progress.color, None);
        assert!((progress.playhead().fraction(i64::MAX / 2) - 0.25).abs() < 1e-9);

        // A span too wide to measure in microseconds is still a line.
        let huge = session(&[
            r#"{"hello":{"protocol":3}}"#,
            r#"{"cell": {"progress": {"start": -9.2e18, "end": 9.2e18}}}"#,
        ]);
        let Decoded::Frame(frame) = &huge[1] else {
            panic!("{:?}", huge[1]);
        };
        let playhead = frame.cell.as_ref().unwrap().progress.unwrap().playhead();
        assert!((0.0..=1.0).contains(&playhead.fraction(0)));

        for bad in [
            r#"{"cell": {"progress": {}}}"#,
            r#"{"cell": {"progress": {"start": 5, "end": 5}}}"#,
            r#"{"cell": {"progress": {"start": 5}}}"#,
            r#"{"cell": {"progress": {"value": 0.5, "start": 1, "end": 2}}}"#,
        ] {
            let decoded = session(&[r#"{"hello":{"protocol":3}}"#, bad]);
            assert!(malformed(&decoded[1]).contains("`progress`"), "{bad}");
        }
    }

    #[test]
    fn v1_still_rejects_unknown_fields_and_late_hellos() {
        let decoded = session(&[
            r#"{"cell": {"text": "a"}}"#,
            r#"{"hello":{"protocol":2}}"#,
            r#"{"cell": {"txt": "a"}}"#,
        ]);
        assert!(matches!(decoded[0], Decoded::Frame(_)));
        assert!(malformed(&decoded[1]).contains("unknown field `hello`"));
        assert!(malformed(&decoded[2]).contains("unknown field `txt`"));
        // And v2 rejects them the same way.
        let decoded = session(&[r#"{"hello":{"protocol":2}}"#, r#"{"cell": {"txt": "a"}}"#]);
        assert!(malformed(&decoded[1]).contains("unknown field `txt`"));
    }

    #[test]
    fn values_the_bar_cannot_draw_are_refused() {
        let bad = [
            r#"{"popup": [{"row": {"slider": {"id": "s", "value": 1, "min": 5, "max": 5}}}]}"#,
            r#"{"popup": [{"row": {"slider": {"id": "s", "value": 1, "step": 0}}}]}"#,
            r#"{"popup": [{"row": {"slider": {"id": "s", "value": 1, "max": 1e9}}}]}"#,
            r#"{"popup": [{"row": {"slider": {"id": "", "value": 1}}}]}"#,
            r#"{"popup": [{"row": {"action": {"id": "a"}, "actions": [{"id": "b"}]}}]}"#,
            r#"{"popup": [{"row": {"actions": [{"id": ""}]}}]}"#,
            r#"{"popup": [{"row": {"sparkline": {"values": [1], "min": 2, "max": 1}}}]}"#,
            r#"{"popup": [{"row": {"sparkline": {"values": [1e39]}}}]}"#,
            r#"{"popup": [{"row": {"sparkline": {"values": [1], "max": null, "min": 1e39}}}]}"#,
            r#"{"cell": {"wheel": ""}}"#,
            r#"{"header": {"action": {"id": "x", "confirm": {"title": "?", "colour": "red"}}}}"#,
        ];
        for frame in bad {
            let decoded = session(&[r#"{"hello":{"protocol":2}}"#, frame]);
            malformed(&decoded[1]);
        }
        let long = format!(
            r#"{{"popup": [{{"row": {{"sparkline": {{"values": [{}]}}}}}}]}}"#,
            vec!["1"; MAX_SPARKLINE + 1].join(",")
        );
        let decoded = session(&[r#"{"hello":{"protocol":2}}"#, &long]);
        assert!(malformed(&decoded[1]).contains("at most"));
    }

    #[test]
    fn a_null_sparkline_value_is_a_gap() {
        let decoded = session(&[
            r#"{"hello":{"protocol":2}}"#,
            r#"{"cell": {"sparkline": {"values": [1, null, 3]}}}"#,
        ]);
        let Decoded::Frame(frame) = &decoded[1] else {
            panic!("{decoded:?}");
        };
        let values = &frame
            .cell
            .as_ref()
            .unwrap()
            .sparkline
            .as_ref()
            .unwrap()
            .values;
        assert_eq!(values[0], 1.0);
        assert!(values[1].is_nan());
        assert_eq!(values[2], 3.0);
    }

    #[test]
    fn a_slider_counts_whole_positions_and_ends_on_its_max() {
        let slider = |min, max, step| Slider {
            id: "s".into(),
            value: 0.0,
            min,
            max,
            step,
            live: false,
            enabled: true,
        };
        let tenths = slider(0.0, 1.0, 0.1);
        assert_eq!(tenths.positions(), 10);
        assert_eq!(tenths.position(0.55), 6);
        assert_eq!(tenths.position(-4.0), 0);
        assert_eq!(tenths.position(9.0), 10);
        assert!((tenths.value_at(3) - 0.3).abs() < 1e-9);
        assert_eq!(tenths.value_at(10), 1.0);
        // A range that is not a whole number of steps still reaches its end.
        let thirds = slider(0.0, 10.0, 3.0);
        assert_eq!(thirds.positions(), 3);
        assert_eq!(thirds.value_at(2), 6.0);
        assert_eq!(thirds.value_at(3), 10.0);
    }

    #[test]
    fn commands_serialize_as_one_object_each() {
        let cases = [
            (
                Command::Hello {
                    hello: Version { protocol: 2 },
                },
                r#"{"hello":{"protocol":2}}"#,
            ),
            (Command::Popup { popup: true }, r#"{"popup":true}"#),
            (
                Command::Action {
                    action: "cancel:3".into(),
                },
                r#"{"action":"cancel:3"}"#,
            ),
            (
                Command::Slider {
                    slider: SliderValue {
                        id: "fan".into(),
                        value: 0.5,
                    },
                },
                r#"{"slider":{"id":"fan","value":0.5}}"#,
            ),
            (
                Command::Toggle {
                    toggle: ToggleValue {
                        id: "quiet".into(),
                        on: false,
                    },
                },
                r#"{"toggle":{"id":"quiet","on":false}}"#,
            ),
            (
                Command::Wheel {
                    wheel: WheelValue {
                        id: "volume".into(),
                        steps: -2,
                    },
                },
                r#"{"wheel":{"id":"volume","steps":-2}}"#,
            ),
        ];
        for (command, json) in cases {
            assert_eq!(serde_json::to_string(&command).unwrap(), json);
        }
    }

    #[test]
    fn confirm_takes_a_flag_or_words() {
        let action = |confirm: &str| -> Action {
            serde_json::from_str(&format!(r#"{{"id": "x", "confirm": {confirm}}}"#)).unwrap()
        };
        assert!(action("true").confirms());
        assert!(action("true").ask().is_none());
        assert!(!action("false").confirms());
        let worded = action(r#"{"verb": "kill", "detail": "unsaved work is lost"}"#);
        assert!(worded.confirms());
        assert_eq!(worded.ask().unwrap().verb.as_deref(), Some("kill"));
        assert_eq!(worded.ask().unwrap().title, None);
    }
}
