//! A module whose contents come from another process.
//!
//! One instance per `[[extensions]]` entry in the config. All this holds is the
//! last frame the program sent and the pipe back to it, so drawing an extension
//! costs the same as drawing a built-in module: no interval, no shelling out per
//! frame, and the popup's rows are built only while the popup is open. There is
//! no per-second clock either: an extension sends a frame when it has something
//! to say, including a countdown it wants ticking.
//!
//! The protocol lives in [`crate::extension`].

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cosmic::Element;
use cosmic::app::Task;
use cosmic::iced::futures::{Stream, StreamExt};
use cosmic::iced::{Alignment, Padding, Subscription};
use cosmic::{Apply, widget};

use crate::bar::Message;
use crate::confirm::{Confirm, Press, Token};
use crate::extension::{
    self, Command, Frame, Item, Line, Row, SliderValue, ToggleValue, WheelValue,
};
use crate::modules::pointer::Pointer;
use crate::modules::{Ctx, ModuleEvent};
use crate::plot::Plot;

#[derive(Debug, Clone)]
pub enum Event {
    /// Source events carry the command revision across async delivery.
    Source {
        revision: u64,
        event: extension::Event,
    },
    /// The user did something to the cell or the popup. Stamped with the
    /// process it was drawn for, so a click on a frame left over from the last
    /// run never reaches the next one.
    Input {
        revision: u64,
        run: u64,
        input: Input,
    },
    /// The armed confirmation's cancel chip, or Esc.
    Disarm,
    /// An armed confirmation's window ran out.
    Expire(Token),
}

#[derive(Debug, Clone)]
pub enum Input {
    /// A button: sent at once, or armed first if it asks for confirmation.
    Press(String),
    /// A right-click on the cell. Carries nothing: the id is read from the
    /// frame when it arrives, so drawing the cell clones no string.
    RightClick,
    /// Wheel notches over the cell; the id is the frame's, as above.
    Wheel(f32),
    /// A slider moved to a position (see [`extension::Slider::position`]).
    Slide { id: String, position: u32 },
    /// The gesture on the slider being moved has ended.
    Settle,
    /// A switch was pressed; `on` is the state asked for.
    Toggle { id: String, on: bool },
}

/// Island role: an extension is one flat cell beside its neighbours, the way
/// the built-in single-cell modules are.
pub const ISLAND: crate::theme::Island = crate::theme::Island::Flat;

// Module indices are interned for the process lifetime, but module states can
// disappear and be recreated. An epoch must never identify both incarnations.
fn epoch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut current = NEXT.load(Ordering::Relaxed);
    loop {
        let next = current.checked_add(1).expect("extension epochs exhausted");
        match NEXT.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return current,
            Err(updated) => current = updated,
        }
    }
}

/// A row's meter: the height of the built-in modules' per-item meters.
const PROGRESS_HEIGHT: f32 = 4.0;
/// A row's sparkline: tall enough to show a trend's shape, short enough to
/// sit under two lines of text without becoming the row.
const SPARKLINE_HEIGHT: f32 = 16.0;

/// A slider the user is moving. Drawn in place of the frame's value, because a
/// knob that waited for the extension's answer would lag the pointer by a
/// round trip and jump back on every frame sent mid-drag.
#[derive(Debug, Clone, PartialEq)]
struct Moving {
    id: String,
    value: f64,
    /// The gesture is still going: frames do not move the knob yet.
    held: bool,
    /// The last value sent, so a gesture that ends where `live` already put it
    /// is not sent twice.
    sent: Option<f64>,
}

#[derive(Debug)]
pub struct State {
    /// Name-table index of this module's config name: the routing key for its
    /// events and half of its subscription's identity.
    index: u32,
    /// Program and arguments. Changing them restarts the process, because the
    /// command is the other half of the subscription's identity, and it is
    /// shared rather than cloned because iced rebuilds subscriptions after
    /// every message the bar handles.
    command: Arc<[String]>,
    revision: u64,
    run: u64,
    frame: Option<Arc<Frame>>,
    /// The cell sparkline's geometry, kept across frames of the bar until the
    /// next frame of the extension. Popup rows draw only while the popup is
    /// open and go uncached.
    cell_plot: Plot,
    /// Pipe to the running program, absent while it is being restarted.
    commands: Option<tokio::sync::mpsc::Sender<Command>>,
    /// A restarted process must supply its own frame before old controls can
    /// become active; its action IDs may differ from the frame kept on screen.
    ready: bool,
    /// Whether this module's popup is on screen. Kept here because the
    /// extension has to be *told*, and a restart has to be told again.
    open: bool,
    /// The button armed for confirmation, by id. The bar keeps it, not the
    /// extension: the extension sees the press only once it is confirmed.
    confirm: Confirm<String>,
    moving: Option<Moving>,
    /// Wheel notches not yet a whole step: a high-resolution wheel reports
    /// fractions, and an extension is sent only whole ones.
    wheel: f32,
}

impl State {
    pub fn new(index: u32, command: Arc<[String]>) -> Self {
        Self {
            index,
            command,
            revision: epoch(),
            run: 0,
            frame: None,
            cell_plot: Plot::default(),
            commands: None,
            ready: false,
            open: false,
            confirm: Confirm::default(),
            moving: None,
            wheel: 0.0,
        }
    }

    /// Adopt a reloaded config's command. The running process keeps going while
    /// the command is unchanged; a different one restarts it on the next
    /// subscription rebuild, since the command is part of the identity.
    pub fn set_command(&mut self, command: Arc<[String]>) {
        if self.command != command {
            self.revision = epoch();
            self.commands = None;
            self.ready = false;
            self.forget_gestures();
        }
        self.command = command;
    }

    /// The program is spawned once and left running: it is a push source like
    /// any other, and restarting it whenever a popup opened would make an
    /// extension the most expensive module on the bar. `open` reaches the
    /// program as a command instead.
    pub fn subscription(&self) -> Subscription<Message> {
        let source =
            Subscription::run_with((self.index, self.revision, self.command.clone()), spawn);
        // Esc is listened for only while a confirmation is armed.
        match self.confirm.armed() {
            None => source,
            Some(_) => Subscription::batch([source, self.confirm.escape_for(self.index, disarm)]),
        }
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Source { revision, event } if revision == self.revision => match event {
                extension::Event::Started(commands) => {
                    self.run = epoch();
                    self.ready = false;
                    self.forget_gestures();
                    // A fresh process must learn whether its popup is open.
                    let _ = commands.try_send(Command::Popup { popup: self.open });
                    self.commands = Some(commands);
                }
                extension::Event::Frame(frame) => {
                    self.adopt(frame);
                    self.ready = true;
                }
                // Retain the last frame while restarting, with its controls disabled.
                extension::Event::Stopped => {
                    self.commands = None;
                    self.ready = false;
                    self.forget_gestures();
                }
            },
            Event::Input {
                revision,
                run,
                input,
            } if revision == self.revision && run == self.run && self.connected() => {
                return self.input(input);
            }
            Event::Disarm => self.confirm.cancel(),
            Event::Expire(token) => self.confirm.expire(token),
            // Cancellation cannot retract an event already queued by the old
            // subscription, nor a click from the view shown before a reload.
            _ => {}
        }
        Task::none()
    }

    /// A new frame from the program. It is the answer to whatever the user last
    /// did, so a settled slider gives its knob back to the frame, and an armed
    /// button the frame no longer offers is no longer a question.
    fn adopt(&mut self, frame: Arc<Frame>) {
        if self.moving.as_ref().is_some_and(|moving| !moving.held) {
            self.moving = None;
        }
        if let Some(armed) = self.confirm.armed()
            && !frame
                .button(armed)
                .is_some_and(|(_, action)| action.enabled && action.confirms())
        {
            self.confirm.cancel();
        }
        self.cell_plot.invalidate();
        self.frame = Some(frame);
    }

    /// Whatever the user was in the middle of belongs to the process it was
    /// drawn for.
    fn forget_gestures(&mut self) {
        self.confirm.cancel();
        self.moving = None;
        self.wheel = 0.0;
    }

    fn input(&mut self, input: Input) -> Task<Message> {
        let Some(frame) = self.frame.clone() else {
            return Task::none();
        };
        match input {
            Input::Press(id) => {
                // A button the frame no longer has is a click on a stale view.
                let Some((_, action)) = frame.button(&id).filter(|(_, action)| action.enabled)
                else {
                    return Task::none();
                };
                if !action.confirms() {
                    // Pointing at something else is a change of mind.
                    self.confirm.cancel();
                    self.send(Command::Action { action: id });
                    return Task::none();
                }
                match self.confirm.press(id.clone()) {
                    Press::Armed(token) => {
                        let index = self.index;
                        return crate::confirm::expiry_with(token, move |token| {
                            message(index, Event::Expire(token))
                        });
                    }
                    Press::Settling => {}
                    Press::Confirmed => self.send(Command::Action { action: id }),
                }
            }
            Input::RightClick => {
                if let Some(id) = frame
                    .cell
                    .as_ref()
                    .and_then(|cell| cell.right_click.clone())
                {
                    self.send(Command::Action { action: id });
                }
            }
            Input::Wheel(notches) => {
                let Some(id) = frame.cell.as_ref().and_then(|cell| cell.wheel.as_ref()) else {
                    return Task::none();
                };
                // A reversal starts over: what was left of the other direction
                // must not eat the first notch of this one.
                if self.wheel * notches < 0.0 {
                    self.wheel = 0.0;
                }
                self.wheel += notches;
                let steps = self.wheel.trunc();
                if steps != 0.0 {
                    self.wheel -= steps;
                    self.send(Command::Wheel {
                        wheel: WheelValue {
                            id: id.clone(),
                            steps: steps as i32,
                        },
                    });
                }
            }
            Input::Slide { id, position } => {
                let Some(slider) = frame.slider(&id).filter(|slider| slider.enabled) else {
                    return Task::none();
                };
                let value = slider.value_at(position);
                let sent = self
                    .moving
                    .take()
                    .filter(|moving| moving.id == id)
                    .and_then(|moving| moving.sent);
                let mut moving = Moving {
                    id,
                    value,
                    held: true,
                    sent,
                };
                if slider.live && sent != Some(value) {
                    moving.sent = Some(value);
                    self.send(Command::Slider {
                        slider: SliderValue {
                            id: moving.id.clone(),
                            value,
                        },
                    });
                }
                self.moving = Some(moving);
            }
            Input::Settle => {
                if let Some(moving) = &mut self.moving {
                    moving.held = false;
                    if moving.sent != Some(moving.value) {
                        moving.sent = Some(moving.value);
                        let command = Command::Slider {
                            slider: SliderValue {
                                id: moving.id.clone(),
                                value: moving.value,
                            },
                        };
                        self.send(command);
                    }
                }
            }
            Input::Toggle { id, on } => {
                if frame
                    .toggle(&id)
                    .is_some_and(|toggle| toggle.enabled && toggle.on != on)
                {
                    self.send(Command::Toggle {
                        toggle: ToggleValue { id, on },
                    });
                }
            }
        }
        Task::none()
    }

    /// Tell the extension whether its popup is on screen, so detail nothing can
    /// see is never gathered.
    pub fn set_open(&mut self, open: bool) {
        if self.open == open {
            return;
        }
        self.open = open;
        if !open {
            // A question asked in the popup is answered "no" by closing it.
            self.confirm.cancel();
            self.moving = None;
        }
        self.send(Command::Popup { popup: open });
    }

    fn send(&self, command: Command) {
        let Some(commands) = &self.commands else {
            return;
        };
        if let Err(error) = commands.try_send(command) {
            // A full queue means the extension has stopped reading its stdin.
            log::debug!("extension: dropping command: {error}");
        }
    }

    fn connected(&self) -> bool {
        self.ready
            && self
                .commands
                .as_ref()
                .is_some_and(|commands| !commands.is_closed())
    }

    /// `input` stamped for the running process, when there is one to send to.
    fn input_message(&self, input: Input) -> Option<Message> {
        self.connected().then(|| {
            message(
                self.index,
                Event::Input {
                    revision: self.revision,
                    run: self.run,
                    input,
                },
            )
        })
    }

    fn action_message(&self, action: &extension::Action) -> Option<Message> {
        match action.enabled {
            true => self.input_message(Input::Press(action.id.clone())),
            false => None,
        }
    }

    /// Esc belongs to an armed confirmation, which it cancels.
    pub fn claims(&self) -> crate::focus::Claims {
        crate::focus::Claims {
            escape: self.confirm.armed().is_some(),
            ..Default::default()
        }
    }

    /// The cell's right-click, when the frame names one. The registry asks
    /// this of every placed module on every frame, so it allocates nothing.
    pub fn right_click(&self) -> Option<Message> {
        self.frame.as_ref()?.cell.as_ref()?.right_click.as_ref()?;
        self.input_message(Input::RightClick)
    }

    /// `None` hides the module: an extension with nothing to report takes no bar
    /// space, and neither does one whose program has never sent a frame.
    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let cell = self.frame.as_ref()?.cell.as_ref()?;
        let connected = self.connected();
        let class = cosmic::theme::Text::Color(match connected {
            true => cell.color.color(&ctx.palette),
            false => ctx.palette.muted(),
        });
        let content = match &cell.sparkline {
            None => crate::theme::label(
                cell.glyph.as_str(),
                cell.text.as_str(),
                ctx.font_size,
                class,
            ),
            Some(sparkline) => {
                let color = match connected {
                    true => sparkline.color.color(&ctx.palette),
                    false => ctx.palette.muted(),
                };
                let (width, height) = crate::plot::cell_sparkline_size(ctx.font_size);
                let strip = crate::plot::sparkline(&sparkline.values, color, height, ctx.scale)
                    .min(sparkline.min)
                    .max(sparkline.max)
                    .width(width)
                    .cache(&self.cell_plot);
                widget::Row::new()
                    .push_maybe((!cell.glyph.is_empty()).then(|| {
                        crate::theme::glyph_text(cell.glyph.as_str(), ctx.font_size).class(class)
                    }))
                    .push(strip)
                    .push_maybe((!cell.text.is_empty()).then(|| {
                        crate::theme::text(cell.text.as_str())
                            .size(ctx.font_size)
                            .class(class)
                    }))
                    .spacing(crate::theme::GLYPH_GAP)
                    .align_y(Alignment::Center)
                    .into()
            }
        };
        let content = match cell.progress {
            Some(progress) => crate::progress::underline(
                content,
                progress.playhead(),
                ctx.palette.surface0,
                // The accent, not the cell's own colour: a line in the text's
                // colour under that text reads as part of it (a green run over
                // a green line), not as how far along it is. A role tints it
                // for a state worth noticing, a run near its limit.
                match (connected, progress.color) {
                    (true, Some(role)) => role.color(&ctx.palette),
                    _ => ctx.palette.accent(),
                },
                ctx.height as f32,
                ctx.scale,
            ),
            None => content,
        };
        if cell.wheel.is_none() || !connected {
            return Some(content);
        }
        let (index, revision, run) = (self.index, self.revision, self.run);
        Some(
            Pointer::new(content)
                .on_wheel(move |notches| {
                    message(
                        index,
                        Event::Input {
                            revision,
                            run,
                            input: Input::Wheel(notches),
                        },
                    )
                })
                .wrap(),
        )
    }

    /// Mirrors `popup`'s own test: a frame with nothing in its popup is a cell
    /// that does not click.
    pub fn has_popup(&self) -> bool {
        self.frame
            .as_ref()
            .is_some_and(|frame| frame.header.is_some() || !frame.popup.is_empty())
    }

    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let frame = self.frame.as_ref()?;
        if frame.header.is_none() && frame.popup.is_empty() {
            return None;
        }
        let mut card = crate::popup::Card::new();
        if let Some(header) = &frame.header {
            let header = self.row(header, ctx, true);
            card = if self.connected() {
                card.block(header)
            } else {
                card.block(
                    crate::popup::lines()
                        .push(header)
                        .push(crate::popup::detail(
                            "reconnecting · showing last update",
                            ctx,
                        )),
                )
            };
        } else if !self.connected() {
            card = card.block(crate::popup::detail(
                "reconnecting · showing last update",
                ctx,
            ));
        }
        if !frame.popup.is_empty() {
            let mut list = crate::popup::column();
            for (index, item) in frame.popup.iter().enumerate() {
                list = list.push(match item {
                    Item::Divider => widget::divider::horizontal::default().into(),
                    Item::Text(line) => self.line(line, ctx, false),
                    Item::Row(row) => self.row(row, ctx, false),
                    // A group's label sits closer to the rows under it than to
                    // the group above, or it reads as the last row of that one.
                    Item::Section(title) => crate::popup::section(title.as_str(), ctx)
                        .apply(widget::container)
                        .padding(Padding {
                            top: if index == 0 { 0.0 } else { crate::popup::GAP },
                            ..Padding::ZERO
                        })
                        .into(),
                });
            }
            // How long the list is belongs to the extension: the card scrolls
            // it rather than asking the program to guess what fits.
            card = card.list(list);
        }
        Some(card.build())
    }

    /// One row: its lines, meter, sparkline and slider stacked on the left, its
    /// buttons and switch on the right. In the header the first line is the
    /// card's title, which is what makes a `header` worth sending instead of a
    /// first row.
    ///
    /// A row whose button is armed is drawn as the confirmation instead, in the
    /// row's own place, so the question is asked where the button was.
    fn row<'a>(&self, row: &'a Row, ctx: &Ctx, header: bool) -> Element<'a, Message> {
        if let Some(armed) = self.confirm.armed()
            && let Some(action) = row.buttons().iter().find(|action| action.id == *armed)
        {
            return self.confirmation(row, action, ctx);
        }
        // Clear of the text above it, the way a built-in meter sits.
        let under = |element: Element<'a, Message>| -> Element<'a, Message> {
            element
                .apply(widget::container)
                .padding(Padding {
                    top: crate::popup::GAP - crate::popup::LINE_GAP,
                    ..Padding::ZERO
                })
                .into()
        };
        let mut lines = crate::popup::lines();
        for (index, line) in row.lines.iter().enumerate() {
            lines = lines.push(self.line(line, ctx, header && index == 0));
        }
        if let Some(progress) = &row.progress {
            lines = lines.push(under(crate::popup::meter(
                progress.value,
                progress.color.color(&ctx.palette),
                &ctx.palette,
                PROGRESS_HEIGHT,
            )));
        }
        if let Some(sparkline) = &row.sparkline {
            lines = lines.push(under(
                crate::plot::sparkline(
                    &sparkline.values,
                    sparkline.color.color(&ctx.palette),
                    SPARKLINE_HEIGHT,
                    ctx.scale,
                )
                .min(sparkline.min)
                .max(sparkline.max)
                .into(),
            ));
        }
        if let Some(slider) = &row.slider {
            lines = lines.push(under(self.slider(slider, ctx)));
        }
        let buttons = row.buttons().iter().map(|action| self.button(action, ctx));
        let toggle = row.toggle.as_ref().map(|toggle| {
            let on_press = match toggle.enabled {
                true => self.input_message(Input::Toggle {
                    id: toggle.id.clone(),
                    on: !toggle.on,
                }),
                false => None,
            };
            crate::toggle::toggle(toggle.on, on_press, ctx.palette).into()
        });
        crate::popup::split(lines, buttons.chain(toggle)).into()
    }

    fn button<'a>(&self, action: &'a extension::Action, ctx: &Ctx) -> Element<'a, Message> {
        let style = match action.danger {
            true => crate::popup::Chip::Danger,
            false => crate::popup::Chip::Plain,
        };
        let on_press = self.action_message(action);
        // A button with neither still needs a face to be pressed by.
        match (action.glyph.as_str(), action.label.as_str()) {
            ("", "") => crate::popup::chip(action.id.as_str(), style, ctx, on_press),
            ("", label) => crate::popup::chip(label, style, ctx, on_press),
            (glyph, _) => crate::popup::icon_chip(glyph, style, ctx, on_press),
        }
    }

    fn slider<'a>(&self, slider: &'a extension::Slider, ctx: &Ctx) -> Element<'a, Message> {
        let shown = match &self.moving {
            Some(moving) if moving.id == slider.id => moving.value,
            _ => slider.value,
        };
        let (positions, position) = (slider.positions(), slider.position(shown));
        // Disabled, or nobody to send to: a track that only reports.
        if !slider.enabled || !self.connected() {
            return crate::slider::Slider::new(0..=positions, position, ctx.palette).into();
        }
        let (index, revision, run) = (self.index, self.revision, self.run);
        let id = slider.id.as_str();
        let stamped = move |input| {
            message(
                index,
                Event::Input {
                    revision,
                    run,
                    input,
                },
            )
        };
        crate::popup::slider(
            0..=positions,
            position,
            move |position| {
                stamped(Input::Slide {
                    id: id.to_owned(),
                    position,
                })
            },
            ctx,
        )
        .on_release(stamped(Input::Settle))
        .into()
    }

    /// An armed button's row: the shared inline confirmation, worded by the
    /// extension where it chose to, and otherwise from the button and its row.
    fn confirmation<'a>(
        &self,
        row: &'a Row,
        action: &'a extension::Action,
        ctx: &Ctx,
    ) -> Element<'a, Message> {
        let ask = action.ask();
        let title: Cow<'a, str> = match ask.and_then(|ask| ask.title.as_deref()) {
            Some(title) => title.into(),
            None => question(action, row).into(),
        };
        let verb: Cow<'a, str> = match ask.and_then(|ask| ask.verb.as_deref()) {
            Some(verb) => verb.into(),
            None if !action.label.is_empty() => action.label.as_str().into(),
            None => "confirm".into(),
        };
        let on_confirm = self
            .action_message(action)
            .unwrap_or_else(|| message(self.index, Event::Disarm));
        let mut confirmation =
            crate::popup::confirm(title, verb, on_confirm, message(self.index, Event::Disarm));
        if !action.glyph.is_empty() {
            confirmation = confirmation.glyph(action.glyph.as_str());
        }
        if let Some(detail) = ask.and_then(|ask| ask.detail.as_deref()) {
            confirmation = confirmation.detail(detail);
        }
        confirmation.view(ctx)
    }

    fn line<'a>(&self, line: &'a Line, ctx: &Ctx, title: bool) -> Element<'a, Message> {
        let size = match (title, line.small) {
            (true, _) => ctx.font_size,
            (false, true) => ctx.small(),
            (false, false) => ctx.body(),
        };
        let emphasis = match (title, line.small) {
            (true, _) => crate::theme::Emphasis::Title,
            (false, true) => crate::theme::Emphasis::Quiet,
            (false, false) => crate::theme::Emphasis::Strong,
        };
        crate::theme::text_as(line.text.as_str(), emphasis)
            .size(size)
            .class(cosmic::theme::Text::Color(line.color.color(&ctx.palette)))
            .into()
    }
}

/// A confirmation's default title: the button's word as a question
/// (`Cancel?`), or for a glyph-only button the row's own title (`sweep?`).
fn question(action: &extension::Action, row: &Row) -> String {
    let subject = match action.label.as_str() {
        "" => row.lines.first().map_or("", |line| line.text.as_str()),
        label => label,
    };
    let mut chars = subject.chars();
    match chars.next() {
        None => "Are you sure?".to_owned(),
        Some(first) => first.to_uppercase().chain(chars).chain(['?']).collect(),
    }
}

fn message(index: u32, event: Event) -> Message {
    Message::Module(ModuleEvent::Extension(index, event))
}

fn disarm(index: u32) -> Message {
    message(index, Event::Disarm)
}

/// One extension's event stream, tagged with the module it belongs to.
///
/// `Subscription::run_with` takes a plain function, so the name travels in the
/// subscription's identity rather than in a captured variable — which is also
/// what makes an edited command restart that one program and no others.
fn spawn(input: &(u32, u64, Arc<[String]>)) -> impl Stream<Item = Message> + use<> {
    let (index, revision, command) = input;
    let (index, revision) = (*index, *revision);
    extension::stream(command.clone()).map(move |event| {
        Message::Module(ModuleEvent::Extension(
            index,
            Event::Source { revision, event },
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State::new(0, Arc::from(["test-extension".to_string()]))
    }

    fn frame() -> Arc<Frame> {
        Arc::new(serde_json::from_str(r#"{"cell":{"text":"job running"},"header":{"lines":[{"text":"queue"}],"action":{"id":"pause","label":"pause"}}}"#).unwrap())
    }

    #[test]
    fn stopped_extension_keeps_frame_but_disables_actions_until_restart_frame() {
        let mut state = state();
        let frame = frame();
        let action = frame.header.as_ref().unwrap().action.as_ref().unwrap();
        let (commands, mut inbox) = tokio::sync::mpsc::channel(4);
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Started(commands),
        });
        assert!(matches!(
            inbox.try_recv().unwrap(),
            Command::Popup { popup: false }
        ));
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Frame(frame.clone()),
        });
        assert!(state.action_message(action).is_some());
        state.set_open(true);
        assert!(matches!(
            inbox.try_recv().unwrap(),
            Command::Popup { popup: true }
        ));
        let _ = state.update(Event::Input {
            revision: state.revision,
            run: state.run,
            input: Input::Press("pause".into()),
        });
        assert!(
            matches!(inbox.try_recv().unwrap(), Command::Action { action } if action == "pause")
        );

        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Stopped,
        });
        assert!(Arc::ptr_eq(state.frame.as_ref().unwrap(), &frame));
        assert!(state.has_popup());
        assert!(state.action_message(action).is_none());
        let _ = state.update(Event::Input {
            revision: state.revision,
            run: state.run,
            input: Input::Press("pause".into()),
        });
        assert!(inbox.try_recv().is_err());

        let (commands, mut inbox) = tokio::sync::mpsc::channel(4);
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Started(commands),
        });
        assert!(matches!(
            inbox.try_recv().unwrap(),
            Command::Popup { popup: true }
        ));
        assert!(state.action_message(action).is_none());
        let _ = state.update(Event::Input {
            revision: state.revision,
            run: state.run,
            input: Input::Press("pause".into()),
        });
        assert!(inbox.try_recv().is_err());
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Frame(frame.clone()),
        });
        assert!(state.action_message(action).is_some());
        let _ = state.update(Event::Input {
            revision: state.revision,
            run: state.run,
            input: Input::Press("pause".into()),
        });
        assert!(
            matches!(inbox.try_recv().unwrap(), Command::Action { action } if action == "pause")
        );
    }

    #[test]
    fn closed_command_pipe_and_reconfigured_process_disable_retained_actions() {
        let mut state = state();
        let frame = frame();
        let action = frame.header.as_ref().unwrap().action.as_ref().unwrap();
        let (commands, inbox) = tokio::sync::mpsc::channel(4);
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Started(commands),
        });
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Frame(frame.clone()),
        });
        assert!(state.action_message(action).is_some());
        let disabled = extension::Action {
            enabled: false,
            ..action.clone()
        };
        assert!(state.action_message(&disabled).is_none());
        drop(inbox);
        assert!(state.action_message(action).is_none());

        let (commands, _inbox) = tokio::sync::mpsc::channel(4);
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Started(commands),
        });
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Frame(frame.clone()),
        });
        state.set_command(Arc::from(["replacement-extension".to_string()]));
        assert!(Arc::ptr_eq(state.frame.as_ref().unwrap(), &frame));
        assert!(state.action_message(action).is_none());
    }

    #[test]
    fn old_source_events_and_clicks_cannot_change_a_replacement_process() {
        let mut state = state();
        let old_revision = state.revision;
        let old_frame = frame();
        let action = old_frame.header.as_ref().unwrap().action.as_ref().unwrap();
        let (old_commands, _old_inbox) = tokio::sync::mpsc::channel(4);
        let _ = state.update(Event::Source {
            revision: old_revision,
            event: extension::Event::Started(old_commands.clone()),
        });
        let _ = state.update(Event::Source {
            revision: old_revision,
            event: extension::Event::Frame(old_frame.clone()),
        });
        let queued_click = state.action_message(action).unwrap();

        state.set_command(Arc::from(["replacement-extension".to_string()]));
        // Returning to the same command must still reject its previous lifetime.
        state.set_command(Arc::from(["test-extension".to_string()]));
        let new_frame = frame();
        let (commands, mut inbox) = tokio::sync::mpsc::channel(4);
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Started(commands),
        });
        let _ = inbox.try_recv().unwrap();
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Frame(new_frame.clone()),
        });

        for event in [
            extension::Event::Started(old_commands),
            extension::Event::Frame(old_frame),
            extension::Event::Stopped,
        ] {
            let _ = state.update(Event::Source {
                revision: old_revision,
                event,
            });
            assert!(Arc::ptr_eq(state.frame.as_ref().unwrap(), &new_frame));
            assert!(state.connected());
        }
        let Message::Module(ModuleEvent::Extension(_, event)) = queued_click else {
            panic!("expected extension action");
        };
        let _ = state.update(event);
        assert!(inbox.try_recv().is_err());
        let _ = state.update(Event::Input {
            revision: state.revision,
            run: state.run,
            input: Input::Press("pause".into()),
        });
        assert!(
            matches!(inbox.try_recv().unwrap(), Command::Action { action } if action == "pause")
        );
    }

    #[test]
    fn removed_and_readded_state_rejects_events_from_the_old_incarnation() {
        let old = state();
        let mut replacement = state();
        assert_ne!(old.revision, replacement.revision);
        let (commands, _inbox) = tokio::sync::mpsc::channel(4);
        let _ = replacement.update(Event::Source {
            revision: old.revision,
            event: extension::Event::Started(commands),
        });
        let _ = replacement.update(Event::Source {
            revision: old.revision,
            event: extension::Event::Frame(frame()),
        });
        assert!(replacement.commands.is_none());
        assert!(replacement.frame.is_none());
    }

    #[test]
    fn queued_click_from_previous_run_is_rejected_after_same_command_restarts() {
        let mut state = state();
        let frame = frame();
        let (commands, _inbox) = tokio::sync::mpsc::channel(4);
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Started(commands),
        });
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Frame(frame.clone()),
        });
        let old_click = state
            .action_message(frame.header.as_ref().unwrap().action.as_ref().unwrap())
            .unwrap();
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Stopped,
        });
        let (commands, mut inbox) = tokio::sync::mpsc::channel(4);
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Started(commands),
        });
        let _ = inbox.try_recv().unwrap();
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Frame(frame),
        });
        let Message::Module(ModuleEvent::Extension(_, event)) = old_click else {
            panic!("expected extension action");
        };
        let _ = state.update(event);
        assert!(inbox.try_recv().is_err());
    }

    /// A connected protocol 2 extension showing `frame`, and its stdin.
    fn running(frame: &str) -> (State, tokio::sync::mpsc::Receiver<Command>) {
        let mut state = state();
        let (commands, mut inbox) = tokio::sync::mpsc::channel(16);
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Started(commands),
        });
        let _ = inbox.try_recv();
        show(&mut state, frame);
        (state, inbox)
    }

    fn show(state: &mut State, frame: &str) {
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Frame(Arc::new(serde_json::from_str(frame).unwrap())),
        });
    }

    fn input(state: &mut State, input: Input) {
        let _ = state.update(Event::Input {
            revision: state.revision,
            run: state.run,
            input,
        });
    }

    fn sent(inbox: &mut tokio::sync::mpsc::Receiver<Command>) -> Vec<Command> {
        std::iter::from_fn(|| inbox.try_recv().ok()).collect()
    }

    const GUARDED: &str = r#"{"cell": {"text": "q", "right_click": "pause", "wheel": "volume"},
        "popup": [{"row": {"lines": [{"text": "sweep"}], "actions": [
            {"id": "retry", "label": "retry"},
            {"id": "cancel", "glyph": "x", "confirm": true}]}}]}"#;

    #[test]
    fn a_guarded_button_reaches_the_extension_only_once_confirmed() {
        let (mut state, mut inbox) = running(GUARDED);
        input(&mut state, Input::Press("cancel".into()));
        assert!(state.confirm.is_armed(&"cancel".to_string()));
        // The second click of a double click is the same gesture.
        input(&mut state, Input::Press("cancel".into()));
        assert!(sent(&mut inbox).is_empty());
        std::thread::sleep(crate::confirm::SETTLE + std::time::Duration::from_millis(20));
        input(&mut state, Input::Press("cancel".into()));
        assert_eq!(
            sent(&mut inbox),
            [Command::Action {
                action: "cancel".into()
            }]
        );
        assert_eq!(state.confirm.armed(), None);
    }

    #[test]
    fn an_armed_button_is_disarmed_by_cancel_close_another_press_or_its_absence() {
        let (mut state, mut inbox) = running(GUARDED);
        let arm = |state: &mut State| {
            input(state, Input::Press("cancel".into()));
            assert!(state.confirm.armed().is_some());
        };

        arm(&mut state);
        let _ = state.update(Event::Disarm);
        assert_eq!(state.confirm.armed(), None);

        arm(&mut state);
        state.set_open(true);
        state.set_open(false);
        assert_eq!(state.confirm.armed(), None);

        arm(&mut state);
        input(&mut state, Input::Press("retry".into()));
        assert_eq!(state.confirm.armed(), None);
        assert!(sent(&mut inbox).contains(&Command::Action {
            action: "retry".into()
        }));

        arm(&mut state);
        show(
            &mut state,
            r#"{"popup": [{"row": {"actions": [{"id": "cancel", "glyph": "x", "confirm": true, "enabled": false}]}}]}"#,
        );
        assert_eq!(
            state.confirm.armed(),
            None,
            "a spoken-for button is no question"
        );

        arm_after_restart(&mut state);
    }

    /// A restart forgets an arming: the new process's ids may mean other things.
    fn arm_after_restart(state: &mut State) {
        show(state, GUARDED);
        input(state, Input::Press("cancel".into()));
        let _ = state.update(Event::Source {
            revision: state.revision,
            event: extension::Event::Stopped,
        });
        assert_eq!(state.confirm.armed(), None);
    }

    #[test]
    fn cell_verbs_send_the_frames_ids() {
        let (mut state, mut inbox) = running(GUARDED);
        assert!(state.right_click().is_some());
        input(&mut state, Input::RightClick);
        input(&mut state, Input::Wheel(0.4));
        input(&mut state, Input::Wheel(0.4));
        assert_eq!(
            sent(&mut inbox),
            [Command::Action {
                action: "pause".into()
            }]
        );
        input(&mut state, Input::Wheel(0.4));
        input(&mut state, Input::Wheel(2.0));
        // A reversal does not spend what was left of the other direction.
        input(&mut state, Input::Wheel(-1.0));
        let steps: Vec<i32> = sent(&mut inbox)
            .into_iter()
            .map(|command| match command {
                Command::Wheel { wheel } if wheel.id == "volume" => wheel.steps,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(steps, [1, 2, -1]);

        show(&mut state, r#"{"cell": {"text": "q"}}"#);
        assert!(state.right_click().is_none());
        input(&mut state, Input::Wheel(3.0));
        assert!(sent(&mut inbox).is_empty());
    }

    const SLIDERS: &str = r#"{"popup": [
        {"row": {"slider": {"id": "fan", "value": 0.5, "max": 1, "step": 0.1}}},
        {"row": {"slider": {"id": "volume", "value": 20, "live": true}}}]}"#;

    fn slider_values(inbox: &mut tokio::sync::mpsc::Receiver<Command>) -> Vec<(String, f64)> {
        sent(inbox)
            .into_iter()
            .map(|command| match command {
                Command::Slider { slider } => (slider.id, slider.value),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_slider_sends_where_the_gesture_ends_and_holds_its_knob_until_answered() {
        let (mut state, mut inbox) = running(SLIDERS);
        for position in [6, 7, 8] {
            input(
                &mut state,
                Input::Slide {
                    id: "fan".into(),
                    position,
                },
            );
        }
        assert!(slider_values(&mut inbox).is_empty(), "not live");
        // A frame mid-drag does not pull the knob back.
        show(&mut state, SLIDERS);
        assert_eq!(state.moving.as_ref().map(|moving| moving.value), Some(0.8));
        input(&mut state, Input::Settle);
        assert_eq!(slider_values(&mut inbox), [("fan".into(), 0.8)]);
        input(&mut state, Input::Settle);
        assert!(slider_values(&mut inbox).is_empty(), "sent once");
        assert!(state.moving.is_some(), "held until the extension answers");
        show(&mut state, SLIDERS);
        assert!(state.moving.is_none());
    }

    #[test]
    fn a_live_slider_sends_along_the_drag_and_not_twice_at_its_end() {
        let (mut state, mut inbox) = running(SLIDERS);
        for position in [30, 40] {
            input(
                &mut state,
                Input::Slide {
                    id: "volume".into(),
                    position,
                },
            );
        }
        input(&mut state, Input::Settle);
        assert_eq!(
            slider_values(&mut inbox),
            [("volume".into(), 30.0), ("volume".into(), 40.0)]
        );
    }

    #[test]
    fn a_switch_asks_for_the_other_state_and_never_flips_itself() {
        let frame = r#"{"popup": [{"row": {"toggle": {"id": "quiet", "on": false}}},
            {"row": {"toggle": {"id": "locked", "on": true, "enabled": false}}}]}"#;
        let (mut state, mut inbox) = running(frame);
        let flip =
            |state: &mut State, id: &str, on| input(state, Input::Toggle { id: id.into(), on });
        flip(&mut state, "quiet", true);
        // A press drawn before the frame that already says so asks for nothing.
        flip(&mut state, "quiet", false);
        flip(&mut state, "locked", false);
        flip(&mut state, "gone", true);
        assert_eq!(
            sent(&mut inbox),
            [Command::Toggle {
                toggle: ToggleValue {
                    id: "quiet".into(),
                    on: true
                }
            }]
        );
        let frame = state.frame.as_ref().unwrap();
        assert_eq!(frame.toggle("quiet").map(|toggle| toggle.on), Some(false));
    }

    #[test]
    fn a_default_question_comes_from_the_button_or_its_row() {
        let row: Row = serde_json::from_str(r#"{"lines": [{"text": "sweep"}]}"#).unwrap();
        let action = |json: &str| -> extension::Action { serde_json::from_str(json).unwrap() };
        assert_eq!(
            question(&action(r#"{"id": "x", "label": "kill"}"#), &row),
            "Kill?"
        );
        assert_eq!(
            question(&action(r#"{"id": "x", "glyph": "x"}"#), &row),
            "Sweep?"
        );
        let empty: Row = serde_json::from_str("{}").unwrap();
        assert_eq!(question(&action(r#"{"id": "x"}"#), &empty), "Are you sure?");
    }
}
