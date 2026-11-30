//! A level control drawn in the bar's own palette.
//!
//! The stock iced/COSMIC slider takes its rail and handle colours from the
//! desktop theme, so on a Catppuccin card it was the one control in the popup
//! that did not belong to it, beside meters that all do. This one paints a
//! `surface0` track, an accent fill and a knob in the text colour, ringed in
//! the card's own background so it reads as lifted off the track.
//!
//! The pointer semantics are the stock slider's, on purpose, because the
//! modules that use it are built around them:
//!
//! * a press jumps to the pointer and starts a drag; every move while dragging
//!   publishes `on_change` with the new value, and only a *changed* value is
//!   published at all;
//! * the release after a drag publishes `on_release` (mpris seeks there, so a
//!   drag is one seek rather than one per pixel);
//! * the wheel only moves the value with Ctrl held, so a plain wheel keeps
//!   scrolling the card the slider sits in.
//!
//! What it adds is keyboard operation. The slider is a [`Focusable`]: iced's
//! `focus_next`/`focus_previous` operations reach it like any other focusable
//! widget, and a press on it focuses it too. While focused, Left/Right step by
//! one step, Page Up/Down by ten and Home/End go to either end. Up and Down are
//! deliberately left alone: in a popup of rows they belong to moving between
//! rows, and a slider that swallowed them would trap the focus. A key step, like
//! a Ctrl+wheel notch, is a whole gesture, so it is followed by `on_release` -
//! otherwise a stepped seek bar would wait for a release that never comes.
//!
//! The keys rarely arrive at the slider itself, though. niri leaves keyboard
//! focus on the bar's layer surface while a popup is open (see
//! `popup::field`), and iced delivers a key only to the surface that has
//! focus, so the popup's widgets never see one. The bar hands such keys on
//! with [`route`]: a widget operation, which iced runs over every surface's
//! widget tree, asks the focused slider for the messages the key means and
//! returns them to the bar. Nothing is polled and nothing runs between keys.
//!
//! Ctrl has the same problem: iced reports a modifier change only to the
//! focused surface, so a slider in the popup never saw Ctrl go down and the
//! Ctrl+wheel gesture did nothing there. Modifiers belong to the seat, not to
//! a surface, so the bar records them wherever they land (see
//! [`modifiers_changed`]) and the slider reads that.

use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, Ordering};

use cosmic::iced::advanced::widget::operation::{Focusable, Outcome};
use cosmic::iced::advanced::widget::{Operation, Tree, tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, renderer};
use cosmic::iced::keyboard::{self, key::Named};
use cosmic::iced::{
    Background, Border, Color, Element as IcedElement, Event, Length, Point, Rectangle, Shadow,
    Size, touch,
};
use cosmic::{Element, Renderer, Theme};

use crate::bar::Message;
use crate::theme::Palette;

/// Track thickness and the knob's radius at rest, in logical pixels.
const TRACK: f32 = 6.0;
const KNOB: f32 = 7.0;
/// The knob grows by this much under the pointer and while held, which is the
/// only hover state it has: the fill already says where the value is.
const KNOB_GROWTH: f32 = 1.0;
/// Ring around the knob in the card's colour, or in the accent while the
/// slider has keyboard focus.
const RING: f32 = 3.0;
/// Laid-out height: the largest knob and its ring.
const HEIGHT: f32 = 2.0 * (KNOB + KNOB_GROWTH + RING);
/// Keys that step further than one step at a time.
const PAGE: u32 = 10;

/// A palette-themed slider over `u32` values. Without [`Slider::on_change`] it
/// is read-only: a progress track with no knob, which is what a player that
/// cannot seek shows.
pub struct Slider<'a> {
    range: RangeInclusive<u32>,
    value: u32,
    step: u32,
    on_change: Option<Box<dyn Fn(u32) -> Message + 'a>>,
    on_release: Option<Message>,
    muted: bool,
    palette: Palette,
    width: Length,
}

impl<'a> Slider<'a> {
    pub fn new(range: RangeInclusive<u32>, value: u32, palette: Palette) -> Self {
        let value = value.clamp(*range.start(), *range.end().max(range.start()));
        Self {
            range,
            value,
            step: 1,
            on_change: None,
            on_release: None,
            muted: false,
            palette,
            width: Length::Fill,
        }
    }

    /// What a new value means. A slider without it cannot be moved.
    pub fn on_change(mut self, on_change: impl Fn(u32) -> Message + 'a) -> Self {
        self.on_change = Some(Box::new(on_change));
        self
    }

    /// Sent once a gesture ends: the release after a drag, or right after a
    /// key or Ctrl+wheel step.
    pub fn on_release(mut self, message: Message) -> Self {
        self.on_release = Some(message);
        self
    }

    pub fn step(mut self, step: u32) -> Self {
        self.step = step.max(1);
        self
    }

    /// Draws the fill in the quiet role: a muted device keeps its level, and
    /// the level should not read as live.
    pub fn muted(mut self, muted: bool) -> Self {
        self.muted = muted;
        self
    }

    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    fn start(&self) -> u32 {
        *self.range.start()
    }

    fn end(&self) -> u32 {
        (*self.range.end()).max(self.start())
    }

    /// The span the knob's centre travels: inset by the knob, so the knob never
    /// hangs off either end of the track.
    fn travel(bounds: Rectangle) -> Rectangle {
        let inset = KNOB + KNOB_GROWTH;
        Rectangle {
            x: bounds.x + inset,
            width: (bounds.width - 2.0 * inset).max(0.0),
            ..bounds
        }
    }

    fn fraction(&self) -> f32 {
        match self.end() - self.start() {
            0 => 0.0,
            span => (self.value - self.start()) as f32 / span as f32,
        }
    }
}

/// `x` within `track`, rounded to the nearest multiple of `step` from `start`.
fn value_at(start: u32, end: u32, step: u32, track: Rectangle, x: f32) -> u32 {
    if x <= track.x || track.width <= 0.0 {
        return start;
    }
    if x >= track.x + track.width {
        return end;
    }
    let fraction = f64::from((x - track.x) / track.width);
    let steps = (fraction * f64::from(end - start) / f64::from(step)).round();
    (u64::from(start) + steps as u64 * u64::from(step)).min(u64::from(end)) as u32
}

/// The value `key` moves a slider at `current` to, or `None` for a key that
/// means nothing to a slider.
fn stepped(key: &keyboard::Key, current: u32, start: u32, end: u32, step: u32) -> Option<u32> {
    let value = match key {
        keyboard::Key::Named(Named::ArrowLeft) => current.saturating_sub(step),
        keyboard::Key::Named(Named::ArrowRight) => current.saturating_add(step),
        keyboard::Key::Named(Named::PageDown) => current.saturating_sub(step.saturating_mul(PAGE)),
        keyboard::Key::Named(Named::PageUp) => current.saturating_add(step.saturating_mul(PAGE)),
        keyboard::Key::Named(Named::Home) => start,
        keyboard::Key::Named(Named::End) => end,
        _ => return None,
    };
    Some(value.clamp(start, end))
}

/// Whether `key` means anything to a slider, so the bar only runs an
/// operation over the popup for keys that can do something.
pub fn steps(key: &keyboard::Key) -> bool {
    stepped(key, 0, 0, 0, 1).is_some()
}

/// Hand `key` to whichever slider has keyboard focus, on any surface. The task
/// yields the messages the slider would have published had the key reached it
/// directly: the new value, then the end of the gesture.
pub fn route(key: keyboard::Key) -> cosmic::app::Task<Message> {
    cosmic::iced::advanced::widget::operate(Route {
        key,
        answer: Vec::new(),
    })
    // A stream, not a batch: a batch makes no promise about order, and the
    // gesture's end (mpris seeks on it) must come after the value it ends.
    .then(|messages| {
        cosmic::app::Task::stream(futures::stream::iter(
            messages.into_iter().map(cosmic::Action::App),
        ))
    })
}

/// What a focused slider and a [`Route`] operation say to each other through
/// `Operation::custom`.
enum Probe {
    /// The slider asks whether the operation carries a key.
    Asking,
    /// The operation's answer.
    Key(keyboard::Key),
    /// The slider's answer: what the key published.
    Answer(Vec<Message>),
}

struct Route {
    key: keyboard::Key,
    answer: Vec<Message>,
}

impl Operation<Vec<Message>> for Route {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Vec<Message>>)) {
        operate(self);
    }

    fn custom(
        &mut self,
        _id: Option<&cosmic::iced::advanced::widget::Id>,
        _bounds: Rectangle,
        state: &mut dyn std::any::Any,
    ) {
        match state.downcast_mut::<Probe>() {
            Some(probe @ Probe::Asking) => *probe = Probe::Key(self.key.clone()),
            Some(Probe::Answer(messages)) => self.answer.append(messages),
            _ => {}
        }
    }

    fn finish(&self) -> Outcome<Vec<Message>> {
        Outcome::Some(self.answer.clone())
    }
}

#[derive(Debug, Default)]
struct State {
    dragging: bool,
    hovered: bool,
    focused: bool,
}

/// Whether Ctrl is held, as last reported to any of the bar's surfaces.
static CONTROL: AtomicBool = AtomicBool::new(false);

/// Whether a popup is open, so the bar's listener knows a slider key has
/// somewhere to go; see [`set_routing`].
static ROUTING: AtomicBool = AtomicBool::new(false);

/// Tell the key listener whether a popup is open. The listener is a plain
/// function run off the UI thread, so it cannot read the bar's state; the bar
/// mirrors the one bit it needs here after every update.
pub fn set_routing(open: bool) {
    ROUTING.store(open, Ordering::Relaxed);
}

/// Whether a key that could step a slider should be carried to the popup.
pub fn routing() -> bool {
    ROUTING.load(Ordering::Relaxed)
}

/// Record the seat's modifiers, from whichever surface iced reported them to.
/// Called from the bar's event listener rather than sent as a message: Ctrl
/// going down is not worth rebuilding every surface for.
pub fn modifiers_changed(modifiers: keyboard::Modifiers) {
    CONTROL.store(modifiers.control(), Ordering::Relaxed);
}

impl Focusable for State {
    fn is_focused(&self) -> bool {
        self.focused
    }

    fn focus(&mut self) {
        self.focused = true;
    }

    fn unfocus(&mut self) {
        self.focused = false;
    }
}

impl Widget<Message, Theme, Renderer> for Slider<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(self.width, Length::Fixed(HEIGHT))
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, self.width, HEIGHT)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        // A read-only track is not a control, so it is not a focus stop.
        let Some(on_change) = self.on_change.as_ref() else {
            return;
        };
        let state = tree.state.downcast_mut::<State>();
        operation.focusable(None, layout.bounds(), state);
        if !state.focused {
            return;
        }
        // A key routed from the bar: ask the operation for it, and hand back
        // what it means. Any other operation ignores both probes.
        let mut probe = Probe::Asking;
        operation.custom(None, layout.bounds(), &mut probe);
        let Probe::Key(key) = probe else {
            return;
        };
        let (start, end) = (self.start(), self.end());
        let Some(value) = stepped(&key, self.value, start, end, self.step) else {
            return;
        };
        let mut messages = Vec::new();
        if value != self.value {
            messages.push(on_change(value));
            messages.extend(self.on_release.clone());
        }
        operation.custom(None, layout.bounds(), &mut Probe::Answer(messages));
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let Some(on_change) = self.on_change.as_ref() else {
            return;
        };
        let bounds = layout.bounds();
        let track = Self::travel(bounds);
        let (start, end, step) = (self.start(), self.end(), self.step);
        let current = self.value;
        // Publishes only a value that differs from what is shown, exactly as
        // the stock slider did; returns whether it published.
        let mut change = |value: u32, shell: &mut Shell<'_, Message>| {
            if value == self.value {
                return false;
            }
            self.value = value;
            shell.publish(on_change(value));
            true
        };

        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            | Event::Touch(touch::Event::FingerPressed { .. }) => {
                if let Some(at) = cursor.position_over(bounds) {
                    change(value_at(start, end, step, track, at.x), shell);
                    state.dragging = true;
                    state.focused = true;
                    shell.capture_event();
                    shell.request_redraw();
                } else if state.focused {
                    state.focused = false;
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
            | Event::Touch(touch::Event::FingerLifted { .. })
            | Event::Touch(touch::Event::FingerLost { .. }) => {
                if state.dragging {
                    state.dragging = false;
                    if let Some(message) = self.on_release.clone() {
                        shell.publish(message);
                    }
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { .. })
            | Event::Touch(touch::Event::FingerMoved { .. }) => {
                if state.dragging {
                    if let Some(Point { x, .. }) = cursor.land().position() {
                        change(value_at(start, end, step, track, x), shell);
                    }
                    shell.capture_event();
                }
                let hovered = cursor.is_over(bounds);
                if hovered != state.hovered {
                    state.hovered = hovered;
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::CursorLeft) if state.hovered => {
                state.hovered = false;
                shell.request_redraw();
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta })
                if CONTROL.load(Ordering::Relaxed) && cursor.is_over(bounds) =>
            {
                let y = match delta {
                    mouse::ScrollDelta::Lines { y, .. } | mouse::ScrollDelta::Pixels { y, .. } => {
                        *y
                    }
                };
                let value = match y < 0.0 {
                    true => current.saturating_sub(step).max(start),
                    false => current.saturating_add(step).min(end),
                };
                if change(value, shell)
                    && let Some(message) = self.on_release.clone()
                {
                    shell.publish(message);
                }
                shell.capture_event();
            }
            Event::Keyboard(keyboard::Event::KeyPressed { key, .. }) if state.focused => {
                let Some(value) = stepped(key, current, start, end, step) else {
                    return;
                };
                if change(value, shell)
                    && let Some(message) = self.on_release.clone()
                {
                    shell.publish(message);
                }
                shell.capture_event();
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<State>();
        match () {
            _ if self.on_change.is_none() => mouse::Interaction::default(),
            _ if state.dragging => mouse::Interaction::Grabbing,
            _ if cursor.is_over(layout.bounds()) => mouse::Interaction::Grab,
            _ => mouse::Interaction::default(),
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        use cosmic::iced::advanced::Renderer as _;

        let state = tree.state.downcast_ref::<State>();
        let bounds = layout.bounds();
        let travel = Self::travel(bounds);
        let centre_y = bounds.y + bounds.height / 2.0;
        let knob_x = travel.x + travel.width * self.fraction();
        let interactive = self.on_change.is_some();
        let fill = match self.muted || !interactive {
            true => self.palette.overlay0,
            false => self.palette.accent(),
        };

        let mut quad = |rect: Rectangle, radius: f32, color: Color| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds: rect,
                    border: Border {
                        radius: radius.into(),
                        width: 0.0,
                        color: Color::TRANSPARENT,
                    },
                    shadow: Shadow::default(),
                    snap: false,
                },
                Background::Color(color),
            );
        };

        // The track runs the full width; the fill reaches the knob's centre,
        // or the track's far end for a read-only bar at 100%.
        let track = Rectangle {
            x: bounds.x,
            y: centre_y - TRACK / 2.0,
            width: bounds.width,
            height: TRACK,
        };
        quad(track, TRACK / 2.0, self.palette.surface0);
        let filled = match interactive {
            true => knob_x - track.x,
            false => track.width * self.fraction(),
        };
        if filled > 0.0 {
            quad(
                Rectangle {
                    width: filled.max(TRACK),
                    ..track
                },
                TRACK / 2.0,
                fill,
            );
        }

        if !interactive {
            return;
        }
        let radius = match state.dragging || state.hovered {
            true => KNOB + KNOB_GROWTH,
            false => KNOB,
        };
        let circle = |radius: f32| Rectangle {
            x: knob_x - radius,
            y: centre_y - radius,
            width: 2.0 * radius,
            height: 2.0 * radius,
        };
        let ring = match state.focused {
            true => self.palette.accent(),
            false => self.palette.base,
        };
        quad(circle(radius + RING), radius + RING, ring);
        quad(circle(radius), radius, self.palette.fg());
    }
}

impl<'a> From<Slider<'a>> for Element<'a, Message> {
    fn from(slider: Slider<'a>) -> Self {
        IcedElement::new(slider)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> Rectangle {
        Rectangle {
            x: 10.0,
            y: 0.0,
            width: 100.0,
            height: HEIGHT,
        }
    }

    #[test]
    fn the_ends_of_the_track_clamp_to_the_range() {
        assert_eq!(value_at(0, 100, 1, track(), -5.0), 0);
        assert_eq!(value_at(0, 100, 1, track(), 10.0), 0);
        assert_eq!(value_at(0, 100, 1, track(), 110.0), 100);
        assert_eq!(value_at(0, 100, 1, track(), 500.0), 100);
    }

    #[test]
    fn a_position_rounds_to_the_nearest_step() {
        assert_eq!(value_at(0, 100, 1, track(), 60.0), 50);
        assert_eq!(value_at(0, 100, 1, track(), 60.4), 50);
        assert_eq!(value_at(0, 100, 5, track(), 62.0), 50);
        assert_eq!(value_at(0, 100, 5, track(), 63.0), 55);
        // A step that does not divide the range stays on its grid short of
        // the end, and the end itself is still reachable.
        assert_eq!(value_at(0, 10, 4, track(), 109.0), 8);
        assert_eq!(value_at(0, 10, 4, track(), 110.0), 10);
    }

    #[test]
    fn keys_step_within_the_range() {
        let key = |named| keyboard::Key::Named(named);
        assert_eq!(stepped(&key(Named::ArrowRight), 5, 0, 10, 2), Some(7));
        assert_eq!(stepped(&key(Named::ArrowLeft), 1, 0, 10, 2), Some(0));
        assert_eq!(stepped(&key(Named::PageUp), 5, 0, 100, 1), Some(15));
        assert_eq!(stepped(&key(Named::PageUp), 95, 0, 100, 1), Some(100));
        assert_eq!(stepped(&key(Named::PageDown), 25, 20, 100, 1), Some(20));
        assert_eq!(stepped(&key(Named::Home), 50, 20, 100, 1), Some(20));
        assert_eq!(stepped(&key(Named::End), 50, 20, 100, 1), Some(100));
        // Up and Down move between rows, not along the slider.
        assert_eq!(stepped(&key(Named::ArrowUp), 50, 0, 100, 1), None);
        assert!(!steps(&key(Named::ArrowDown)));
        assert!(steps(&key(Named::End)));
    }

    #[test]
    fn a_routed_key_reaches_only_a_focused_slider() {
        use cosmic::iced::advanced::widget::operation::{self, Outcome};
        use cosmic::iced::{Font, Pixels};

        let renderer = Renderer::new(Font::DEFAULT, Pixels(14.0));
        let surface = cosmic::iced::window::Id::unique();
        let mut slider: Element<'_, Message> = Slider::new(0..=100, 40, Palette::MOCHA)
            .on_change(move |value| Message::Sized(surface, value as f32))
            .on_release(Message::CursorLeft)
            .into();
        let mut tree = Tree::new(&slider);
        let limits = layout::Limits::new(Size::ZERO, Size::new(200.0, 40.0));
        let node = slider.as_widget_mut().layout(&mut tree, &renderer, &limits);
        // Run the way iced runs it: mapped down to a unit operation, the
        // answer leaving through the map.
        let mut route = |tree: &mut Tree, key| {
            let answer = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = answer.clone();
            let mut operation = operation::map(
                Route {
                    key: keyboard::Key::Named(key),
                    answer: Vec::new(),
                },
                move |messages| *sink.lock().unwrap() = messages,
            );
            slider
                .as_widget_mut()
                .operate(tree, Layout::new(&node), &renderer, &mut operation);
            assert!(matches!(operation.finish(), Outcome::Some(())));
            std::mem::take(&mut *answer.lock().unwrap())
        };

        assert!(
            route(&mut tree, Named::ArrowRight).is_empty(),
            "not focused"
        );
        tree.state.downcast_mut::<State>().focused = true;
        let answer = route(&mut tree, Named::ArrowRight);
        assert!(matches!(
            answer.as_slice(),
            [Message::Sized(_, value), Message::CursorLeft] if *value == 41.0
        ));
        assert!(
            route(&mut tree, Named::ArrowUp).is_empty(),
            "not a slider key"
        );
    }

    #[test]
    fn an_offset_range_counts_from_its_start() {
        assert_eq!(value_at(20, 40, 1, track(), 60.0), 30);
    }

    #[test]
    fn a_degenerate_track_or_range_is_its_start() {
        let empty = Rectangle {
            width: 0.0,
            ..track()
        };
        assert_eq!(value_at(0, 100, 1, empty, 50.0), 0);
        assert_eq!(value_at(7, 7, 1, track(), 60.0), 7);
    }

    #[test]
    fn a_value_outside_the_range_is_clamped_on_construction() {
        let slider = Slider::new(0..=100, 150, Palette::MOCHA);
        assert_eq!(slider.value, 100);
        assert_eq!(slider.fraction(), 1.0);
        // A seek bar built from a track length that went to zero.
        #[allow(clippy::reversed_empty_ranges)]
        let inverted = Slider::new(10..=5, 3, Palette::MOCHA);
        assert_eq!(inverted.value, 10);
        assert_eq!(inverted.fraction(), 0.0);
    }
}
