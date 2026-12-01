//! Keyboard operation of popups.
//!
//! Every popup is wrapped in a [`scope`]. Inside it:
//!
//! * Esc closes the popup;
//! * Tab and Shift+Tab walk every control in reading order, wrapping at the
//!   ends;
//! * ↑/↓ move to the nearest control in the line above or below, and ←/→ to
//!   the nearest one beside the focused control - unless a focused slider takes
//!   them first, and in a [`tabs`] strip landing on a tab also selects it;
//! * Home and End go to the first and last control;
//! * Enter and Space press the focused control.
//!
//! The focusable controls are the ones iced already knows: every
//! `cosmic::widget::button` and every [`crate::slider::Slider`] registers itself
//! with `Operation::focusable`. A button only ever gains focus from an
//! operation (a click unfocuses it), which makes the button's own `focused`
//! style flag mean exactly "focused from the keyboard", and the focus ring in
//! `theme` is drawn from it. A button that cannot be pressed is wrapped in
//! [`inert`] so it is not a stop.
//!
//! **Where the keys come from.** niri keeps keyboard focus on the bar's layer
//! surface while a popup is open (see `popup::field`), and iced hands a key only
//! to the surface that has focus. So the popup's widgets usually never see a
//! key. The bar's event listener picks out the keys a popup wants ([`wanted`]),
//! and the bar answers each with [`deliver`]: a widget operation that hands the
//! key to the scope. The runtime runs it right after that update, against the
//! rebuilt interfaces; the scope replays the key into its own subtree as if it
//! had arrived there and moves focus if nothing took it, so the frame the
//! update asks for already shows the move. Whatever the key did - a press, a
//! slider step, `ClosePopup` - comes back as the task's output, which the
//! event loop takes on its next turn like any other task's.
//!
//! If a compositor does give the popup the keyboard, the scope sees the same
//! keys as ordinary events and does the same thing.
//!
//! **Who else wants the same keys.** An armed confirmation disarms on Esc, and
//! the brightness mode editor takes Esc, Enter and Space as text editing. Their
//! listeners run beside the bar's, on the same event, so whether Esc closes the
//! popup cannot be decided by looking at module state when the message lands:
//! by then the module may already have disarmed. The bar [`publish`]es what the
//! open popup claims after every update instead, and the listener reads that
//! snapshot - the same one every module listener's existence reflects.
//!
//! A popup that reads text (the window list's filter) claims [`Claims::text`]
//! instead. Its keys - characters and Backspace as well as Esc, Enter and
//! Space - come through the bar's own listener like any other, and the bar
//! asks the module first, in `update`, against its state as it is then: there
//! is no second listener and no snapshot to race. The module answers with a
//! [`Keyed`].

use std::any::Any;
use std::cell::Cell;
use std::sync::atomic::{AtomicU8, Ordering};

use cosmic::iced::advanced::widget::operation::scrollable::AbsoluteOffset;
use cosmic::iced::advanced::widget::operation::{Focusable, Outcome, Scrollable, TextInput};
use cosmic::iced::advanced::widget::{Id, Operation, Tree, tree};
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, clipboard, layout, mouse, overlay, renderer,
};
use cosmic::iced::keyboard::{self, Key, Modifiers, key::Named};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector};
use cosmic::{Element, Renderer, Task, Theme};

use crate::bar::Message;
use crate::modules::ModuleId;

/// What the open popup's module takes for itself, ahead of navigation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Claims {
    /// Esc means something else: an armed confirmation's cancel.
    pub escape: bool,
    /// Enter and Space are text: a field is taking typing.
    pub typing: bool,
    /// The module reads typing itself, through the bar: every character,
    /// Backspace, Esc, Enter and Space go to it first; see [`Keyed`].
    pub text: bool,
}

/// What a module that claims [`Claims::text`] made of a key.
#[derive(Debug, Clone)]
pub enum Keyed {
    /// Not the module's: the popup has it, as if nothing had claimed it.
    Pass,
    /// The module's, and it changed what the popup lists, so whatever the
    /// focus was on may now be something else.
    Taken,
    /// The popup's if one of its controls takes it, and otherwise this
    /// message: Enter presses the focused row, and with nothing focused does
    /// the module's default.
    Otherwise(Message),
}

const OPEN: u8 = 1;
const ESCAPE: u8 = 2;
const TYPING: u8 = 4;
const TEXT: u8 = 8;

/// The bar's state as the key listener needs it. The listener is a plain
/// function run off the UI thread, so it cannot read the bar; the bar mirrors
/// these bits here after every update.
static STATE: AtomicU8 = AtomicU8::new(0);

/// Record whether a popup is open and what its module claims.
pub fn publish(open: bool, claims: Claims) {
    let bits = match open {
        false => 0,
        true => {
            OPEN | (ESCAPE * u8::from(claims.escape))
                | (TYPING * u8::from(claims.typing))
                | (TEXT * u8::from(claims.text))
        }
    };
    STATE.store(bits, Ordering::Relaxed);
}

fn claims() -> Claims {
    let bits = STATE.load(Ordering::Relaxed);
    Claims {
        escape: bits & ESCAPE != 0,
        typing: bits & TYPING != 0,
        text: bits & TEXT != 0,
    }
}

/// Space is text in iced's keymap, not a named key.
fn is_space(key: &Key) -> bool {
    matches!(key, Key::Character(text) if text.as_str() == " ")
}

/// Whether a key that nothing on its surface took should be carried to the
/// open popup. Only while a popup is open, or each arrow on a focused bar would
/// rebuild every surface to do nothing; and never with Ctrl, Alt or Super held,
/// which are somebody's shortcut.
pub fn wanted(key: &Key, modifiers: Modifiers) -> bool {
    wanted_with(STATE.load(Ordering::Relaxed), key, modifiers)
}

fn wanted_with(bits: u8, key: &Key, modifiers: Modifiers) -> bool {
    let text = bits & TEXT != 0;
    if bits & OPEN == 0 || modifiers.alt() || modifiers.logo() {
        return false;
    }
    // Ctrl+Backspace erases a word; Ctrl with anything else is a shortcut.
    if modifiers.control() {
        return text && *key == Key::Named(Named::Backspace);
    }
    match key {
        Key::Named(Named::Escape) => text || bits & ESCAPE == 0,
        Key::Named(Named::Enter) => text || bits & TYPING == 0,
        key if is_space(key) => text || bits & TYPING == 0,
        Key::Character(_) | Key::Named(Named::Backspace) => text,
        Key::Named(
            Named::Tab
            | Named::ArrowUp
            | Named::ArrowDown
            | Named::ArrowLeft
            | Named::ArrowRight
            | Named::Home
            | Named::End
            | Named::PageUp
            | Named::PageDown,
        ) => true,
        _ => false,
    }
}

/// Hand a key that landed on a bar surface to `module`'s popup, which takes it
/// as if it had landed there. The task yields what the key did, or
/// `otherwise` when nothing in the popup took it.
pub fn deliver(
    module: ModuleId,
    key: Key,
    modifiers: Modifiers,
    otherwise: Option<Message>,
) -> cosmic::app::Task<Message> {
    cosmic::iced::advanced::widget::operate(Deliver {
        module,
        key: Some((key, modifiers)),
        otherwise,
        messages: Cell::new(Vec::new()),
    })
    .then(|messages: Vec<Message>| {
        Task::batch(
            messages
                .into_iter()
                .map(|message| Task::done(cosmic::Action::App(message))),
        )
    })
}

/// Take keyboard focus off every control, after a module changed what its
/// popup lists under it: the ring would mark a row that now holds something
/// else, and Enter would press it.
pub fn unfocus() -> cosmic::app::Task<Message> {
    cosmic::iced::advanced::widget::operate(
        cosmic::iced::advanced::widget::operation::focusable::unfocus(),
    )
}

/// What a [`scope`] shows a passing operation: the module it belongs to, and
/// once it has been handed a key, what the key did.
enum Mailbox {
    Open(ModuleId),
    Key(Key, Modifiers),
    Handled(Handled),
}

/// The operation behind [`deliver`].
struct Deliver {
    module: ModuleId,
    /// `None` once a scope has taken it.
    key: Option<(Key, Modifiers)>,
    /// Sent if the scope reports nothing took the key.
    otherwise: Option<Message>,
    /// A `Cell` because `finish` only borrows.
    messages: Cell<Vec<Message>>,
}

impl Operation<Vec<Message>> for Deliver {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Vec<Message>>)) {
        // Nothing left to find once the scope has the key.
        if self.key.is_some() {
            operate(self);
        }
    }

    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Any) {
        let Some(mailbox) = state.downcast_mut::<Mailbox>() else {
            return;
        };
        match mailbox {
            Mailbox::Open(module) if *module == self.module => {
                if let Some((key, modifiers)) = self.key.take() {
                    *mailbox = Mailbox::Key(key, modifiers);
                }
            }
            Mailbox::Handled(handled) => {
                let mut messages = std::mem::take(&mut handled.messages);
                if !handled.taken {
                    messages.extend(self.otherwise.take());
                }
                self.messages.set(messages);
            }
            Mailbox::Open(_) | Mailbox::Key(..) => {}
        }
    }

    fn finish(&self) -> Outcome<Vec<Message>> {
        match self.messages.take() {
            messages if messages.is_empty() => Outcome::None,
            messages => Outcome::Some(messages),
        }
    }
}

/// The popup's root: everything above happens inside it. `module` keys its
/// state, so a popup switched to another module starts with nothing focused
/// rather than with focus on whatever widget sits where the old one's was.
pub fn scope<'a>(
    content: impl Into<Element<'a, Message>>,
    module: ModuleId,
) -> Element<'a, Message> {
    Element::new(Focus {
        content: content.into(),
        role: Role::Scope(module),
    })
}

/// Content whose controls are not focus stops: a button with nothing to do
/// still draws as one, but Tab should not stop on it.
pub fn inert<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Element::new(Focus {
        content: content.into(),
        role: Role::Inert,
    })
}

/// A row of tabs: ←/→ onto another control in the strip also presses it, so the
/// arrows switch tabs the way they do in any tab list, while Tab still only
/// moves.
pub fn tabs<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Element::new(Focus {
        content: content.into(),
        role: Role::Tabs,
    })
}

/// One column of a popup laid out in columns: ↑/↓ stay inside it, and ←/→
/// are how focus crosses to the next one. Without it the arrows would go to
/// whichever control is nearest on the next line, in whichever column.
pub fn pane<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Element::new(Focus {
        content: content.into(),
        role: Role::Pane,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Scope(ModuleId),
    Inert,
    Tabs,
    Pane,
}

struct Focus<'a> {
    content: Element<'a, Message>,
    role: Role,
}

struct State {
    role: Role,
}

/// Where a key asks focus to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Move {
    Next,
    Previous,
    Up,
    Down,
    Left,
    Right,
    First,
    Last,
}

impl Move {
    fn of(key: &Key, modifiers: Modifiers) -> Option<Self> {
        Some(match key {
            Key::Named(Named::Tab) if modifiers.shift() => Self::Previous,
            Key::Named(Named::Tab) => Self::Next,
            Key::Named(Named::ArrowUp) => Self::Up,
            Key::Named(Named::ArrowDown) => Self::Down,
            Key::Named(Named::ArrowLeft) => Self::Left,
            Key::Named(Named::ArrowRight) => Self::Right,
            Key::Named(Named::Home) => Self::First,
            Key::Named(Named::End) => Self::Last,
            _ => return None,
        })
    }
}

/// One focusable control, as navigation sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Stop {
    /// Where it is drawn: its layout bounds less any scrolling above it.
    bounds: Rectangle,
    focused: bool,
    /// The [`tabs`] strip it sits in.
    group: Option<usize>,
    /// The [`pane`] it sits in.
    pane: Option<usize>,
    /// The innermost scrollable it sits in, as an index into
    /// [`Collect::viewports`].
    scroll: Option<usize>,
}

/// Slack for comparing edges, so a control a fraction of a pixel off a line
/// still counts as on it.
const EPSILON: f32 = 0.5;

fn centre(bounds: &Rectangle) -> (f32, f32) {
    (
        bounds.x + bounds.width / 2.0,
        bounds.y + bounds.height / 2.0,
    )
}

/// How far `x` is from the span `[start, start + length]`: zero inside it.
fn gap(x: f32, start: f32, length: f32) -> f32 {
    if x < start {
        start - x
    } else {
        (x - (start + length)).max(0.0)
    }
}

/// Which stop `movement` lands on, or `None` to stay put.
///
/// Tab order is tree order, which for a card is reading order. The arrows are
/// spatial, because a popup is not one list: a row carries chips on its right,
/// the calendar is a grid, a header has an action beside the title. ↓ goes to
/// the line of controls nearest below - the ones starting within half the
/// height of the nearest one - and, within that line, to the one under the focused
/// control's centre, so moving down from a row's chip lands on the next row's
/// chip and moving down from a whole row lands on the next whole row. ←/→ stay
/// on the focused control's line. A control that contains the focused one (a
/// row around its chip) is beside it in no direction, except as a last resort
/// for ←/→, so ← from a row's first chip goes back to the row. ↑/↓ never
/// leave the focused control's [`pane`].
fn target(stops: &[Stop], movement: Move) -> Option<usize> {
    let last = stops.len().checked_sub(1)?;
    let Some(current) = stops.iter().position(|stop| stop.focused) else {
        return Some(match movement {
            Move::Next | Move::Down | Move::Right | Move::First => 0,
            Move::Previous | Move::Up | Move::Left | Move::Last => last,
        });
    };
    match movement {
        Move::Next => return Some(if current == last { 0 } else { current + 1 }),
        Move::Previous => return Some(if current == 0 { last } else { current - 1 }),
        Move::First => return Some(0),
        Move::Last => return Some(last),
        _ => {}
    }
    let from = stops[current].bounds;
    let (cx, cy) = centre(&from);
    let others = || {
        stops
            .iter()
            .enumerate()
            .filter(move |(index, _)| *index != current)
            .map(|(index, stop)| (index, stop.bounds))
    };
    match movement {
        Move::Down | Move::Up => {
            let pane = stops[current].pane;
            let others = || others().filter(move |(index, _)| stops[*index].pane == pane);
            let down = movement == Move::Down;
            // Past the focused control's far edge, give or take a quarter of
            // the shorter one: whatever shares its line - a chip inside a row,
            // a short control beside a tall one - is not above or below it.
            let beyond = |bounds: &Rectangle| {
                let slack = from.height.min(bounds.height) / 4.0;
                match down {
                    true => bounds.y >= from.y + from.height - slack && centre(bounds).1 > cy,
                    false => bounds.y + bounds.height <= from.y + slack && centre(bounds).1 < cy,
                }
            };
            // The nearest line: the edge closest to the focused control, and
            // everything starting within half of that control's height of it.
            let near = |bounds: &Rectangle| match down {
                true => bounds.y,
                false => -(bounds.y + bounds.height),
            };
            let (_, nearest) = others()
                .filter(|(_, bounds)| beyond(bounds))
                .min_by(|(_, a), (_, b)| near(a).total_cmp(&near(b)))?;
            let reach = near(&nearest) + nearest.height / 2.0;
            others()
                .filter(|(_, bounds)| beyond(bounds) && near(bounds) < reach)
                .min_by(|(_, a), (_, b)| {
                    let score = |bounds: &Rectangle| {
                        (
                            gap(cx, bounds.x, bounds.width),
                            (centre(bounds).0 - cx).abs(),
                        )
                    };
                    let (a, b) = (score(a), score(b));
                    a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1))
                })
                .map(|(index, _)| index)
        }
        Move::Left | Move::Right => {
            let right = movement == Move::Right;
            // On the same line: either one's middle falls within the other.
            let level = |bounds: &Rectangle| {
                gap(cy, bounds.y, bounds.height) == 0.0
                    || gap(centre(bounds).1, from.y, from.height) == 0.0
            };
            let ahead = |bounds: &Rectangle| match right {
                true => centre(bounds).0 > cx + EPSILON,
                false => centre(bounds).0 < cx - EPSILON,
            };
            // Clear of the focused control's middle: beside it, not around it.
            let clear = |bounds: &Rectangle| match right {
                true => bounds.x >= cx - EPSILON,
                false => bounds.x + bounds.width <= cx + EPSILON,
            };
            let distance = |bounds: &Rectangle| {
                (
                    gap(cx, bounds.x, bounds.width),
                    (centre(bounds).1 - cy).abs(),
                )
            };
            let pick = |strict: bool| {
                others()
                    .filter(|(_, bounds)| level(bounds) && ahead(bounds))
                    .filter(|(_, bounds)| !strict || clear(bounds))
                    .min_by(|(_, a), (_, b)| {
                        let (a, b) = (distance(a), distance(b));
                        a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1))
                    })
                    .map(|(index, _)| index)
            };
            pick(true).or_else(|| pick(false))
        }
        _ => None,
    }
}

/// How far a scrollable showing `viewport` has to move for `bounds` to be
/// wholly visible, preferring its top edge when it is taller than the view.
fn reveal(bounds: Rectangle, viewport: Rectangle) -> f32 {
    if bounds.y < viewport.y || bounds.height > viewport.height {
        bounds.y - viewport.y
    } else if bounds.y + bounds.height > viewport.y + viewport.height {
        bounds.y + bounds.height - (viewport.y + viewport.height)
    } else {
        0.0
    }
}

/// [`tabs`] tells an operation where its strip begins and ends.
enum Group {
    Enter,
    Leave,
}

/// [`pane`] tells an operation where its column begins and ends.
enum Pane {
    Enter,
    Leave,
}

/// Gathers every focus stop in the scope, with where it is drawn.
#[derive(Default)]
struct Collect {
    stops: Vec<Stop>,
    /// The visible bounds of every scrollable met, in order.
    viewports: Vec<Rectangle>,
    /// A scrollable just announced itself; its children come with the next
    /// `traverse`. Its index and how far it is scrolled.
    pending: Option<(usize, Vector)>,
    /// Total scrolling above the current widget.
    offset: Vector,
    /// Scrollables enclosing the current widget, innermost last.
    within: Vec<usize>,
    groups: Vec<usize>,
    next_group: usize,
    panes: Vec<usize>,
    next_pane: usize,
}

impl Operation for Collect {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        match self.pending.take() {
            Some((index, translation)) => {
                self.offset += translation;
                self.within.push(index);
                operate(self);
                self.within.pop();
                self.offset -= translation;
            }
            None => operate(self),
        }
    }

    fn container(&mut self, _id: Option<&Id>, _bounds: Rectangle) {
        self.pending = None;
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        _content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn Scrollable,
    ) {
        self.pending = Some((self.viewports.len(), translation));
        self.viewports.push(bounds - self.offset);
    }

    fn focusable(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
        self.pending = None;
        self.stops.push(Stop {
            bounds: bounds - self.offset,
            focused: state.is_focused(),
            group: self.groups.last().copied(),
            pane: self.panes.last().copied(),
            scroll: self.within.last().copied(),
        });
    }

    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Any) {
        match state.downcast_ref::<Group>() {
            Some(Group::Enter) => {
                self.groups.push(self.next_group);
                self.next_group += 1;
            }
            Some(Group::Leave) => {
                self.groups.pop();
            }
            None => match state.downcast_ref::<Pane>() {
                Some(Pane::Enter) => {
                    self.panes.push(self.next_pane);
                    self.next_pane += 1;
                }
                Some(Pane::Leave) => {
                    self.panes.pop();
                }
                None => {}
            },
        }
    }
}

/// Focuses one stop, unfocuses every other, and scrolls one scrollable by
/// enough to show it. Indices are the [`Collect`] pass's, over the same tree.
struct Apply {
    target: usize,
    seen: usize,
    scroll: Option<(usize, f32)>,
    scrollables: usize,
}

impl Operation for Apply {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        _translation: Vector,
        state: &mut dyn Scrollable,
    ) {
        if let Some((index, by)) = self.scroll
            && index == self.scrollables
        {
            state.scroll_by(AbsoluteOffset { x: 0.0, y: by }, bounds, content_bounds);
        }
        self.scrollables += 1;
    }

    fn focusable(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Focusable) {
        match self.seen == self.target {
            true => state.focus(),
            false => state.unfocus(),
        }
        self.seen += 1;
    }
}

/// Passes an operation through to [`inert`] content, minus the focus stops.
struct Hidden<'a>(&'a mut dyn Operation);

impl Operation for Hidden<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        self.0
            .traverse(&mut |operation| operate(&mut Hidden(operation)));
    }

    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        self.0.container(id, bounds);
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        state: &mut dyn Scrollable,
    ) {
        self.0
            .scrollable(id, bounds, content_bounds, translation, state);
    }

    fn focusable(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Focusable) {
        // Not a stop, and never left focused by an earlier life as one.
        state.unfocus();
    }

    fn text_input(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn TextInput) {
        self.0.text_input(id, bounds, state);
    }

    fn text(&mut self, id: Option<&Id>, bounds: Rectangle, text: &str) {
        self.0.text(id, bounds, text);
    }

    fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Any) {
        self.0.custom(id, bounds, state);
    }

    fn finish(&self) -> Outcome<()> {
        self.0.finish()
    }
}

/// A key press as the runtime would have delivered it to the popup.
fn pressed(key: Key, modifiers: Modifiers) -> Event {
    Event::Keyboard(keyboard::Event::KeyPressed {
        modified_key: key.clone(),
        key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    })
}

/// What a key did inside the scope.
#[derive(Default)]
struct Handled {
    messages: Vec<Message>,
    /// Something took the key: a control, or focus moved.
    taken: bool,
}

impl Focus<'_> {
    /// Replay `event` into the subtree, outside the runtime's own event loop.
    fn dispatch(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        event: &Event,
    ) -> Handled {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            mouse::Cursor::Unavailable,
            renderer,
            &mut clipboard::Null,
            &mut shell,
            &layout.bounds(),
        );
        let taken = shell.is_event_captured();
        Handled { messages, taken }
    }

    /// A key as the popup would have handled it had it arrived there: first to
    /// the controls, then, if none took it, to navigation.
    fn handle(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        key: &Key,
        modifiers: Modifiers,
    ) -> Handled {
        let handled = self.dispatch(tree, layout, renderer, &pressed(key.clone(), modifiers));
        match handled.taken {
            true => handled,
            false => self.navigate(tree, layout, renderer, key, modifiers),
        }
    }

    /// The scope's own meaning for a key nothing inside it took.
    fn navigate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        key: &Key,
        modifiers: Modifiers,
    ) -> Handled {
        let claims = claims();
        match key {
            Key::Named(Named::Escape) if !claims.escape => {
                return Handled {
                    messages: vec![Message::ClosePopup],
                    taken: true,
                };
            }
            // Buttons press on Enter, and only on Enter.
            key if is_space(key) && !claims.typing => {
                return self.dispatch(
                    tree,
                    layout,
                    renderer,
                    &pressed(Key::Named(Named::Enter), modifiers),
                );
            }
            _ => {}
        }
        let Some(movement) = Move::of(key, modifiers) else {
            return Handled::default();
        };
        let mut collect = Collect::default();
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut collect);
        let Some(index) = target(&collect.stops, movement) else {
            return Handled::default();
        };
        let current = collect.stops.iter().position(|stop| stop.focused);
        if current == Some(index) {
            return Handled {
                messages: Vec::new(),
                taken: true,
            };
        }
        let stop = collect.stops[index];
        let scroll = stop.scroll.and_then(|viewport| {
            let by = reveal(stop.bounds, collect.viewports[viewport]);
            (by != 0.0).then_some((viewport, by))
        });
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            layout,
            renderer,
            &mut Apply {
                target: index,
                seen: 0,
                scroll,
                scrollables: 0,
            },
        );
        // An arrow along a tab strip selects as it goes.
        let along_tabs = matches!(movement, Move::Left | Move::Right)
            && stop.group.is_some()
            && current.and_then(|current| collect.stops[current].group) == stop.group;
        let messages = match along_tabs {
            true => {
                self.dispatch(
                    tree,
                    layout,
                    renderer,
                    &pressed(Key::Named(Named::Enter), Modifiers::empty()),
                )
                .messages
            }
            false => Vec::new(),
        };
        Handled {
            messages,
            taken: true,
        }
    }
}

impl Widget<Message, Theme, Renderer> for Focus<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State { role: self.role })
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<State>();
        if state.role != self.role {
            // Another module's popup on the same surface: nothing of the old
            // one's focus, scroll or press state carries over.
            tree.state = self.state();
            tree.children = self.children();
            return;
        }
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let bounds = layout.bounds();
        match self.role {
            Role::Scope(module) => {
                let mut mailbox = Mailbox::Open(module);
                operation.custom(None, bounds, &mut mailbox);
                if let Mailbox::Key(key, modifiers) = mailbox {
                    let handled = self.handle(tree, layout, renderer, &key, modifiers);
                    operation.custom(None, bounds, &mut Mailbox::Handled(handled));
                }
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    operation,
                );
            }
            Role::Inert => self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut Hidden(operation),
            ),
            Role::Tabs => {
                operation.custom(None, bounds, &mut Group::Enter);
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    operation,
                );
                operation.custom(None, bounds, &mut Group::Leave);
            }
            Role::Pane => {
                operation.custom(None, bounds, &mut Pane::Enter);
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    operation,
                );
                operation.custom(None, bounds, &mut Pane::Leave);
            }
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        // A key that reached the popup itself, on a compositor that gives a
        // popup the keyboard.
        if !matches!(self.role, Role::Scope(_)) || shell.is_event_captured() {
            return;
        }
        if let Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. }) = event {
            let handled = self.navigate(tree, layout, renderer, key, *modifiers);
            if handled.taken {
                for message in handled.messages {
                    shell.publish(message);
                }
                shell.capture_event();
                shell.request_redraw();
            }
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f32, y: f32, width: f32, height: f32) -> Rectangle {
        Rectangle {
            x,
            y,
            width,
            height,
        }
    }

    fn stops(bounds: &[Rectangle], focused: Option<usize>) -> Vec<Stop> {
        bounds
            .iter()
            .enumerate()
            .map(|(index, bounds)| Stop {
                bounds: *bounds,
                focused: Some(index) == focused,
                group: None,
                pane: None,
                scroll: None,
            })
            .collect()
    }

    /// A popup's usual shape: a header with an action beside its title, then
    /// full-width rows, the middle one carrying two chips on its right.
    fn card() -> Vec<Rectangle> {
        vec![
            rect(240.0, 8.0, 40.0, 20.0),   // 0: header action
            rect(0.0, 40.0, 300.0, 40.0),   // 1: row
            rect(0.0, 80.0, 300.0, 40.0),   // 2: row, around its chips
            rect(180.0, 90.0, 50.0, 20.0),  // 3: its first chip
            rect(240.0, 90.0, 50.0, 20.0),  // 4: its second chip
            rect(0.0, 120.0, 300.0, 40.0),  // 5: row
            rect(240.0, 170.0, 50.0, 20.0), // 6: footer chip
        ]
    }

    #[test]
    fn up_and_down_stay_in_their_pane_and_left_and_right_cross_it() {
        // Quick settings with a menu open: the control center's chip beside a
        // slider, its next line further down, and the menu's dense rows,
        // whose first starts closer below the chip than the next line does.
        let mut stops = stops(
            &[
                rect(260.0, 40.0, 90.0, 20.0),  // 0: device chip, left pane
                rect(0.0, 100.0, 360.0, 20.0),  // 1: next heading, left pane
                rect(370.0, 30.0, 360.0, 20.0), // 2: menu row, right pane
                rect(370.0, 62.0, 360.0, 20.0), // 3: menu row, right pane
            ],
            Some(0),
        );
        for (index, stop) in stops.iter_mut().enumerate() {
            stop.pane = Some(usize::from(index >= 2));
        }
        assert_eq!(target(&stops, Move::Down), Some(1));
        assert_eq!(target(&stops, Move::Right), Some(2));
        stops[0].focused = false;
        stops[2].focused = true;
        assert_eq!(target(&stops, Move::Down), Some(3));
        assert_eq!(target(&stops, Move::Up), None);
        assert_eq!(target(&stops, Move::Left), Some(0));
    }

    #[test]
    fn nothing_focused_starts_at_the_end_the_key_points_from() {
        let all = stops(&card(), None);
        assert_eq!(target(&all, Move::Next), Some(0));
        assert_eq!(target(&all, Move::Down), Some(0));
        assert_eq!(target(&all, Move::Previous), Some(6));
        assert_eq!(target(&all, Move::Up), Some(6));
        assert_eq!(target(&[], Move::Next), None);
    }

    #[test]
    fn tab_walks_tree_order_and_wraps() {
        assert_eq!(target(&stops(&card(), Some(2)), Move::Next), Some(3));
        assert_eq!(target(&stops(&card(), Some(6)), Move::Next), Some(0));
        assert_eq!(target(&stops(&card(), Some(0)), Move::Previous), Some(6));
        assert_eq!(target(&stops(&card(), Some(4)), Move::First), Some(0));
        assert_eq!(target(&stops(&card(), Some(4)), Move::Last), Some(6));
    }

    #[test]
    fn down_and_up_move_between_lines_not_into_a_row() {
        // From a whole row, down is the next whole row, not its own chips.
        assert_eq!(target(&stops(&card(), Some(1)), Move::Down), Some(2));
        assert_eq!(target(&stops(&card(), Some(2)), Move::Down), Some(5));
        assert_eq!(target(&stops(&card(), Some(5)), Move::Up), Some(2));
        // From a chip, the line below's control nearest under it.
        assert_eq!(target(&stops(&card(), Some(4)), Move::Down), Some(5));
        assert_eq!(target(&stops(&card(), Some(5)), Move::Down), Some(6));
        // The header action sits above the first row.
        assert_eq!(target(&stops(&card(), Some(1)), Move::Up), Some(0));
        // No wrapping at the ends: that is what Tab is for.
        assert_eq!(target(&stops(&card(), Some(0)), Move::Up), None);
        assert_eq!(target(&stops(&card(), Some(6)), Move::Down), None);
    }

    #[test]
    fn left_and_right_stay_on_the_line() {
        assert_eq!(target(&stops(&card(), Some(2)), Move::Right), Some(3));
        assert_eq!(target(&stops(&card(), Some(3)), Move::Right), Some(4));
        assert_eq!(target(&stops(&card(), Some(4)), Move::Left), Some(3));
        // From the first chip, back out to the row around it.
        assert_eq!(target(&stops(&card(), Some(3)), Move::Left), Some(2));
        assert_eq!(target(&stops(&card(), Some(4)), Move::Right), None);
        assert_eq!(target(&stops(&card(), Some(1)), Move::Right), None);
    }

    #[test]
    fn the_calendar_grid_moves_by_day_and_by_week() {
        // Three weeks of seven 30px days.
        let days: Vec<Rectangle> = (0..21)
            .map(|day| rect((day % 7) as f32 * 32.0, (day / 7) as f32 * 32.0, 30.0, 30.0))
            .collect();
        let at = |day| stops(&days, Some(day));
        assert_eq!(target(&at(9), Move::Down), Some(16));
        assert_eq!(target(&at(9), Move::Up), Some(2));
        assert_eq!(target(&at(9), Move::Left), Some(8));
        assert_eq!(target(&at(9), Move::Right), Some(10));
        // The end of a week does not wrap onto the next line.
        assert_eq!(target(&at(13), Move::Right), None);
    }

    #[test]
    fn a_control_beside_a_tall_one_is_not_below_it() {
        // A tall control on the left, two short ones stacked on its right.
        let bounds = [
            rect(0.0, 0.0, 100.0, 100.0),
            rect(110.0, 0.0, 50.0, 40.0),
            rect(110.0, 50.0, 50.0, 40.0),
            rect(0.0, 110.0, 160.0, 30.0),
        ];
        assert_eq!(target(&stops(&bounds, Some(1)), Move::Down), Some(2));
        assert_eq!(target(&stops(&bounds, Some(0)), Move::Down), Some(3));
        assert_eq!(target(&stops(&bounds, Some(2)), Move::Left), Some(0));
    }

    #[test]
    fn reveal_scrolls_just_enough() {
        let viewport = rect(0.0, 100.0, 300.0, 200.0);
        assert_eq!(reveal(rect(0.0, 150.0, 300.0, 40.0), viewport), 0.0);
        assert_eq!(reveal(rect(0.0, 280.0, 300.0, 40.0), viewport), 20.0);
        assert_eq!(reveal(rect(0.0, 60.0, 300.0, 40.0), viewport), -40.0);
        // Taller than the view: its top.
        assert_eq!(reveal(rect(0.0, 120.0, 300.0, 400.0), viewport), 20.0);
    }

    #[test]
    fn keys_go_to_the_popup_only_while_one_is_open_and_unclaimed() {
        let key = |named| Key::Named(named);
        let space = Key::Character(" ".into());
        let none = Modifiers::empty();
        assert!(!wanted_with(0, &key(Named::Escape), none));
        assert!(wanted_with(OPEN, &key(Named::Escape), none));
        assert!(wanted_with(OPEN, &key(Named::Tab), Modifiers::SHIFT));
        assert!(wanted_with(OPEN, &space, none));
        assert!(!wanted_with(OPEN, &Key::Character("a".into()), none));
        // Somebody's shortcut.
        assert!(!wanted_with(OPEN, &key(Named::ArrowDown), Modifiers::CTRL));
        assert!(!wanted_with(OPEN, &key(Named::Tab), Modifiers::ALT));
        // An armed confirmation has Esc; an editor has Enter and Space too.
        assert!(!wanted_with(OPEN | ESCAPE, &key(Named::Escape), none));
        assert!(wanted_with(OPEN | ESCAPE, &key(Named::Enter), none));
        assert!(!wanted_with(
            OPEN | ESCAPE | TYPING,
            &key(Named::Enter),
            none
        ));
        assert!(!wanted_with(OPEN | ESCAPE | TYPING, &space, none));
        assert!(wanted_with(OPEN | ESCAPE | TYPING, &key(Named::Tab), none));
        // A module reading text gets characters and Backspace, Ctrl+Backspace
        // included, and decides Esc, Enter and Space itself.
        let a = Key::Character("a".into());
        assert!(wanted_with(OPEN | TEXT, &a, Modifiers::SHIFT));
        assert!(!wanted_with(OPEN | TEXT, &a, Modifiers::CTRL));
        assert!(wanted_with(
            OPEN | TEXT,
            &key(Named::Backspace),
            Modifiers::CTRL
        ));
        assert!(!wanted_with(
            OPEN | TEXT,
            &key(Named::Backspace),
            Modifiers::ALT
        ));
        assert!(!wanted_with(OPEN, &key(Named::Backspace), none));
        assert!(wanted_with(OPEN | TEXT, &key(Named::Escape), none));
        assert!(wanted_with(OPEN | TEXT, &space, none));
        assert!(!wanted_with(OPEN | TEXT, &key(Named::F1), none));
    }

    /// A popup built of real widgets, driven the way the bar drives it.
    mod live {
        use super::*;
        use cosmic::iced::advanced::widget::operation;
        use cosmic::iced::{Font, Pixels};
        use cosmic::widget;

        use crate::theme::Palette;

        /// The claims are one process-wide snapshot, as in the bar, so tests
        /// that publish them take turns.
        fn open() -> std::sync::MutexGuard<'static, ()> {
            static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let turn = TURN
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            publish(true, Claims::default());
            turn
        }

        fn surface() -> cosmic::iced::window::Id {
            static SURFACE: std::sync::LazyLock<cosmic::iced::window::Id> =
                std::sync::LazyLock::new(cosmic::iced::window::Id::unique);
            *SURFACE
        }

        /// `Message::Sized(_, n)` stands in for "button n was pressed" and
        /// `Message::Scaled` for a slider value: any variants that carry a
        /// number do.
        fn pressed(n: u8) -> Message {
            Message::Sized(surface(), f32::from(n))
        }

        fn chip(n: u8, enabled: bool) -> Element<'static, Message> {
            let button = widget::button::custom(widget::text(format!("chip {n}")))
                .width(Length::Fixed(60.0))
                .on_press_maybe(enabled.then(|| pressed(n)));
            match enabled {
                true => button.into(),
                false => inert(button),
            }
        }

        /// ```text
        /// [chip 1]                     header
        /// [chip 2] [====slider====]    a control line
        /// [chip 3, disabled] [chip 4]  footer
        /// ```
        fn popup(tabbed: bool) -> Element<'static, Message> {
            let slider = crate::slider::Slider::new(0..=100, 40, Palette::MOCHA)
                .on_change(|value| Message::Scaled(surface(), value as f32))
                .width(Length::Fixed(120.0));
            let footer = widget::row::with_children(vec![chip(3, false), chip(4, true)]).spacing(8);
            let middle = widget::row::with_children(vec![chip(2, true), slider.into()]).spacing(8);
            let middle: Element<'static, Message> = match tabbed {
                true => {
                    tabs(widget::row::with_children(vec![chip(2, true), chip(5, true)]).spacing(8))
                }
                false => middle.into(),
            };
            widget::column::with_children(vec![chip(1, true), middle, footer.into()])
                .spacing(8)
                .into()
        }

        /// A popup the way the bar runs one: rebuilt with the pending key
        /// after every message, then handed the redraw that rebuild causes.
        struct Harness {
            content: Box<dyn Fn() -> Element<'static, Message>>,
            popup: Element<'static, Message>,
            tree: Tree,
            node: layout::Node,
            renderer: Renderer,
        }

        impl Harness {
            fn new(tabbed: bool) -> Self {
                Self::with(move || popup(tabbed))
            }

            fn with(content: impl Fn() -> Element<'static, Message> + 'static) -> Self {
                let renderer = Renderer::new(Font::DEFAULT, Pixels(14.0));
                let mut popup = scope(content(), ModuleId::Volume);
                let mut tree = Tree::new(&popup);
                let node = popup
                    .as_widget_mut()
                    .layout(&mut tree, &renderer, &Self::limits());
                Self {
                    content: Box::new(content),
                    popup,
                    tree,
                    node,
                    renderer,
                }
            }

            fn limits() -> layout::Limits {
                layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0))
            }

            /// What `key` carried from the bar does to `module`'s popup: the
            /// popup is rebuilt by the update that carried it, then the runtime
            /// runs [`deliver`]'s operation over it.
            fn deliver(
                &mut self,
                module: ModuleId,
                key: Key,
                modifiers: Modifiers,
            ) -> Vec<Message> {
                self.deliver_or(module, key, modifiers, None)
            }

            fn deliver_or(
                &mut self,
                module: ModuleId,
                key: Key,
                modifiers: Modifiers,
                otherwise: Option<Message>,
            ) -> Vec<Message> {
                self.popup = scope((self.content)(), ModuleId::Volume);
                self.tree.diff(&mut self.popup);
                self.node = self.popup.as_widget_mut().layout(
                    &mut self.tree,
                    &self.renderer,
                    &Self::limits(),
                );
                let (sender, receiver) = std::sync::mpsc::channel();
                let mut operation = operation::map(
                    Deliver {
                        module,
                        key: Some((key, modifiers)),
                        otherwise,
                        messages: Cell::new(Vec::new()),
                    },
                    move |messages| {
                        let _ = sender.send(messages);
                    },
                );
                self.popup.as_widget_mut().operate(
                    &mut self.tree,
                    Layout::new(&self.node),
                    &self.renderer,
                    &mut operation,
                );
                assert!(matches!(
                    operation.finish(),
                    Outcome::None | Outcome::Some(())
                ));
                receiver.try_iter().flatten().collect()
            }

            fn key(&mut self, key: Key, modifiers: Modifiers) -> Vec<Message> {
                self.deliver(ModuleId::Volume, key, modifiers)
            }

            fn named(&mut self, named: Named) -> Vec<Message> {
                self.key(Key::Named(named), Modifiers::empty())
            }

            /// Which stop has focus, by tree order.
            fn focused(&mut self) -> Option<usize> {
                let mut collect = Collect::default();
                self.popup.as_widget_mut().operate(
                    &mut self.tree,
                    Layout::new(&self.node),
                    &self.renderer,
                    &mut collect,
                );
                collect.stops.iter().position(|stop| stop.focused)
            }
        }

        /// Focus moving publishes nothing: the operation moved it before the
        /// frame that shows it.
        fn moved(messages: &[Message]) -> bool {
            messages.is_empty()
        }

        #[test]
        fn down_walks_a_menu_of_rows() {
            let _turn = open();
            let mut popup = Harness::with(|| {
                let rows = (0..6u8).map(|n| {
                    crate::popup::row(
                        widget::text(format!("row {n}")),
                        Palette::MOCHA,
                        (n != 3).then(|| pressed(n)),
                    )
                });
                crate::popup::Card::new()
                    .block(crate::popup::column().extend(rows))
                    .build()
            });
            popup.named(Named::Tab);
            popup.named(Named::Tab);
            assert_eq!(popup.focused(), Some(1));
            popup.named(Named::ArrowDown);
            assert_eq!(popup.focused(), Some(2));
            popup.named(Named::ArrowDown);
            assert_eq!(popup.focused(), Some(3), "row 4: row 3 is not a stop");
        }

        #[test]
        fn a_key_for_another_popup_is_left_alone() {
            let _turn = open();
            let mut popup = Harness::new(false);
            let escape = Key::Named(Named::Escape);
            assert!(
                popup
                    .deliver(ModuleId::Power, escape.clone(), Modifiers::empty())
                    .is_empty()
            );
            let down = Key::Named(Named::ArrowDown);
            assert!(
                popup
                    .deliver(ModuleId::Power, down, Modifiers::empty())
                    .is_empty()
            );
            assert_eq!(popup.focused(), None);
            assert!(matches!(
                popup
                    .deliver(ModuleId::Volume, escape, Modifiers::empty())
                    .as_slice(),
                [Message::ClosePopup]
            ));
        }

        #[test]
        fn tab_skips_disabled_controls() {
            let _turn = open();
            let mut popup = Harness::new(false);
            // Stops: chip 1, chip 2, slider, chip 4. Chip 3 is inert.
            assert_eq!(popup.focused(), None);
            assert!(moved(&popup.named(Named::Tab)));
            assert_eq!(popup.focused(), Some(0));
            for expected in [1, 2, 3, 0] {
                popup.named(Named::Tab);
                assert_eq!(popup.focused(), Some(expected));
            }
            popup.key(Key::Named(Named::Tab), Modifiers::SHIFT);
            assert_eq!(popup.focused(), Some(3));
        }

        #[test]
        fn arrows_move_and_a_focused_slider_keeps_left_and_right() {
            let _turn = open();
            let mut popup = Harness::new(false);
            popup.named(Named::ArrowDown);
            popup.named(Named::ArrowDown);
            assert_eq!(popup.focused(), Some(1), "chip 2");
            assert!(moved(&popup.named(Named::ArrowRight)));
            assert_eq!(popup.focused(), Some(2), "the slider");
            let stepped = popup.named(Named::ArrowRight);
            assert!(
                matches!(stepped.as_slice(), [Message::Scaled(_, value)] if *value == 41.0),
                "{stepped:?}"
            );
            assert_eq!(popup.focused(), Some(2), "a step does not move focus");
            // Up and Down are never the slider's.
            popup.named(Named::ArrowDown);
            assert_eq!(popup.focused(), Some(3), "chip 4");
        }

        #[test]
        fn enter_and_space_press_the_focused_control() {
            let _turn = open();
            let mut popup = Harness::new(false);
            assert!(popup.named(Named::Enter).is_empty(), "nothing focused");
            popup.named(Named::Tab);
            popup.named(Named::Tab);
            let enter = popup.named(Named::Enter);
            assert!(
                matches!(enter.as_slice(), [Message::Sized(_, n)] if *n == 2.0),
                "{enter:?}"
            );
            let space = popup.key(Key::Character(" ".into()), Modifiers::empty());
            assert!(
                matches!(space.as_slice(), [Message::Sized(_, n)] if *n == 2.0),
                "{space:?}"
            );
        }

        #[test]
        fn a_key_no_control_takes_falls_back_to_the_module() {
            let _turn = open();
            let mut popup = Harness::new(false);
            let enter = || Key::Named(Named::Enter);
            let none = Modifiers::empty();
            let fallback = || Some(Message::CursorLeft);
            let sent = popup.deliver_or(ModuleId::Volume, enter(), none, fallback());
            assert!(matches!(sent.as_slice(), [Message::CursorLeft]), "{sent:?}");
            // A focused control takes it, and the fallback never fires.
            popup.named(Named::Tab);
            popup.named(Named::Tab);
            let sent = popup.deliver_or(ModuleId::Volume, enter(), none, fallback());
            assert!(
                matches!(sent.as_slice(), [Message::Sized(_, n)] if *n == 2.0),
                "{sent:?}"
            );
            // Nor for another module's popup.
            let sent = popup.deliver_or(ModuleId::Power, enter(), none, fallback());
            assert!(sent.is_empty(), "{sent:?}");
        }

        #[test]
        fn escape_closes_unless_the_module_has_it() {
            let _turn = open();
            let mut popup = Harness::new(false);
            assert!(matches!(
                popup.named(Named::Escape).as_slice(),
                [Message::ClosePopup]
            ));
            publish(
                true,
                Claims {
                    escape: true,
                    ..Claims::default()
                },
            );
            assert!(popup.named(Named::Escape).is_empty());
        }

        #[test]
        fn arrows_along_tabs_select_as_they_go() {
            let _turn = open();
            let mut popup = Harness::new(true);
            popup.named(Named::Tab);
            popup.named(Named::Tab);
            assert_eq!(popup.focused(), Some(1), "tab 2");
            let right = popup.named(Named::ArrowRight);
            assert!(
                matches!(right.as_slice(), [Message::Sized(_, n)] if *n == 5.0),
                "{right:?}"
            );
            // Tab only moves, even out of the strip.
            assert!(moved(&popup.named(Named::Tab)));
        }
    }
}
