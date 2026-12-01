//! Taskbar: this output's windows, from niri's event stream.
//!
//! waybar's `wlr/taskbar` could activate a window and nothing else, and it only
//! ever knew about the toplevels the foreign-toplevel protocol handed it. niri
//! pushes the whole window table with workspace placement and focus, so the
//! strip lists every window on this output in workspace order — or only the
//! visible workspace's, under `taskbar_scope = "workspace"` — with left click
//! to focus and middle click to close, while the popup always lists *every*
//! window on this output grouped by workspace: a window switcher waybar has no
//! way to draw.

use cosmic::app::Task;
use cosmic::iced::keyboard::{Key, Modifiers};
use cosmic::iced::{Alignment, Color, Subscription};
use cosmic::widget;
use cosmic::{Apply, Element};
use niri_ipc::Action;

use crate::bar::Message;
use crate::config::TaskbarScope;
use crate::focus::Keyed;
use crate::modules::niri::{self, Model, Needs, Verb};
use crate::modules::{Ctx, ModuleEvent};
use crate::theme::{Island, Palette};

/// base, the role the waybar `#taskbar` island borrowed from `@backlight`.
pub const ISLAND: Island = Island::Start;

/// Item corner radius; items sit inside the island so they stay tighter.
const ITEM_RADIUS: f32 = 9.0;
/// Horizontal padding inside one item, and the gap between two.
const ITEM_PAD_X: f32 = 4.0;
const ITEM_SPACING: f32 = 6.0;
/// The largest share of the bar's width the strip may take before the rest of
/// its windows collapse into a `+N`. The workspace strip keeps to it too.
pub const STRIP_SHARE: f32 = 0.3;

#[derive(Debug, Clone)]
pub enum Event {
    /// A window was clicked: focus it (and leave the popup, if we are in one).
    Focus { id: u64, from_popup: bool },
    Close(u64),
    /// A workspace heading in the popup was clicked.
    FocusWorkspace(u64),
    /// How a niri action asked for by `Source` went, so a refusal is visible
    /// instead of silent: this popup is the one place the niri modules can
    /// say anything while the workspaces draw dots, so those report here too.
    Ipc(Source, Result<(), String>),
    /// Enter on a filtered list with no row focused: the first window shown.
    Pick,
    /// The popup closed.
    Dismissed,
}

/// Which module's niri request a failure belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Taskbar,
    Workspaces,
}

impl Source {
    pub fn what(self) -> &'static str {
        match self {
            Self::Taskbar => "window action failed",
            Self::Workspaces => "workspace switch failed",
        }
    }
}

#[derive(Debug, Default)]
pub struct State {
    /// niri's tables, shared in shape with the workspace strip.
    model: Model,
    /// What the placed niri modules need of the shared stream.
    needs: Needs,
    /// The last niri action that failed and whose module asked for it, until
    /// that module's next action works, the stream reconnects or the popup
    /// closes.
    failure: Option<(Source, String)>,
    /// What has been typed into the window list.
    filter: niri::Filter,
}

impl State {
    /// The compositor's event stream already carries every window on every
    /// workspace, which is exactly what the popup lists: there is no extra
    /// source to gate on `open`. Shared with `workspaces`; see [`niri`].
    pub fn subscription(&self, _open: bool) -> Subscription<Message> {
        niri::subscription(self.needs)
    }

    /// The window list reads typing, for its filter.
    pub fn claims(&self) -> crate::focus::Claims {
        self.filter.claims()
    }

    /// A key for the window list's filter; see [`niri::Filter`].
    pub fn key(&mut self, key: &Key, modifiers: Modifiers, text: Option<&str>) -> Keyed {
        self.filter
            .key(key, modifiers, text, event_message(Event::Pick))
    }

    /// The config's say, from `Modules::configure`. Icons are only resolved
    /// while the strip is placed to draw them.
    pub fn configure(&mut self, needs: Needs, placed: bool) {
        self.needs = needs;
        self.model.set_icons(placed);
    }

    /// One event from niri's stream.
    pub fn niri(&mut self, event: &niri::Event) {
        // niri is answering again, so whatever failed while it was not is old
        // news.
        if self.model.update(event) {
            self.failure = None;
        }
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Focus { id, from_popup } => {
                let focus = act(Action::FocusWindow { id });
                // Picking a window out of the list is the end of that
                // interaction; leaving the list open over the window you just
                // raised would be wrong.
                return if from_popup {
                    Task::batch([
                        focus,
                        Task::done(cosmic::Action::App(Message::ClosePopup)),
                    ])
                } else {
                    focus
                };
            }
            // The popup stays open: closing several windows in a row is the
            // point, and the list reflows from the event stream as they go.
            Event::Close(id) => return act(Action::CloseWindow { id: Some(id) }),
            Event::FocusWorkspace(id) => {
                return Task::batch([
                    act(Verb::FocusWorkspace(id).action()),
                    Task::done(cosmic::Action::App(Message::ClosePopup)),
                ]);
            }
            Event::Ipc(source, Err(error)) => {
                log::warn!("niri: {}: {error}", source.what());
                self.failure = Some((source, error));
            }
            Event::Ipc(source, Ok(())) => {
                if self.failure.as_ref().is_some_and(|(failed, _)| *failed == source) {
                    self.failure = None;
                }
            }
            Event::Pick => {
                if let Some(id) = self.filter.picked() {
                    return self.update(Event::Focus {
                        id,
                        from_popup: true,
                    });
                }
            }
            Event::Dismissed => {
                self.failure = None;
                self.filter.clear();
            }
        }
        Task::none()
    }

    /// The strip's windows for this frame's output, in `taskbar_scope`'s
    /// scope. `None` hides the module, so an output with nothing open on it
    /// costs no bar space.
    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let palette = ctx.palette;
        let windows = self.strip(ctx.output.as_deref(), ctx.taskbar_scope);
        let total = windows.clone().count();
        if total == 0 {
            return None;
        }

        let icon_size = icon_size(ctx);
        // The strip is the one module with no upper bound on its content: a
        // display-wide scope on a busy session is dozens of windows. Left to
        // grow it takes the width every other module needs, and iced answers an
        // over-full row by shortening text - so the clock keeps its glyph and
        // loses its digits. A share of the bar, and the rest is a `+N` that
        // opens the window list.
        let per_item = f32::from(icon_size) + 2.0 * ITEM_PAD_X + ITEM_SPACING;
        let shown = match ctx.width {
            Some(width) => ((width * STRIP_SHARE / per_item).floor() as usize).max(1),
            None => total,
        };
        let hidden = total.saturating_sub(shown);

        let mut row = widget::Row::new()
            .spacing(ITEM_SPACING)
            .align_y(Alignment::Center);

        let connected = self.model.connected();
        for window in windows.take(shown).filter_map(|id| self.model.window(id)) {
            // Icons only: a title per window is what made the waybar taskbar
            // eat the whole left third of the bar. The title lives in the
            // popup, where there is room for it.
            let (text_color, background) =
                item_colors(palette, window.focused, window.urgent, connected);
            let item = crate::fill::fill(
                self.model
                    .icon(window, icon_size)
                    .apply(widget::button::custom)
                    .padding([1.0, ITEM_PAD_X])
                    .class(crate::theme::cell(text_color, [ITEM_RADIUS; 4]))
                    .on_press(event_message(Event::Focus {
                        id: window.id,
                        from_popup: false,
                    })),
                item_fill(palette, background),
                [ITEM_RADIUS; 4],
            );
            // No tooltip: an iced overlay cannot paint outside a 40px-tall
            // layer surface, so the title lives in the popup instead.
            // waybar could only bind middle-click to a shell command; here it
            // is a compositor request with the exact window id.
            row = row.push(
                widget::mouse_area(item).on_middle_press(event_message(Event::Close(window.id))),
            );
        }

        if hidden > 0 {
            // Not a button: the strip's own cell opens the window list on a
            // click, and this is a label on that cell saying what is missing.
            row = row.push(
                crate::theme::text(niri::more(hidden))
                    .size(ctx.small())
                    .class(cosmic::theme::Text::Color(palette.muted()))
                    .align_y(Alignment::Center),
            );
        }

        Some(row.into())
    }

    /// Mirrors `popup`'s own test, so the bar can ask which cells are
    /// clickable without building any popup's contents.
    pub fn has_popup(&self) -> bool {
        true
    }

    /// Every window on this output, grouped by workspace. Rows focus, and each
    /// has its own close button.
    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        Some(self.model.window_card(
            ctx,
            |verb| {
                event_message(match verb {
                    Verb::FocusWindow(id) => Event::Focus {
                        id,
                        from_popup: true,
                    },
                    Verb::CloseWindow(id) => Event::Close(id),
                    Verb::FocusWorkspace(id) => Event::FocusWorkspace(id),
                })
            },
            &self.filter,
            self.failure
                .as_ref()
                .map(|(source, error)| (source.what(), error.as_str())),
        ))
    }

    pub fn fast_tick(&self, _open: bool) -> bool {
        false
    }

    /// The windows the strip lists, in the order it lists them: the whole
    /// output workspace by workspace, or only what that output is showing.
    /// An empty workspace contributes nothing, so a gap in the workspace
    /// numbering costs nothing either.
    ///
    /// An iterator rather than a `Vec`, because `view` runs on every message
    /// the bar handles and only ever needs this length and its first few ids.
    fn strip(
        &self,
        output: Option<&str>,
        scope: TaskbarScope,
    ) -> impl Iterator<Item = u64> + Clone {
        // `Workspace` scope is `Output` scope narrowed to one workspace, which
        // keeps both scopes on one iterator type. A narrowed scope with no
        // visible workspace matches nothing, which is the empty strip it is.
        let narrow = matches!(scope, TaskbarScope::Workspace);
        let visible = narrow
            .then(|| self.model.visible(output).map(|space| space.id))
            .flatten();
        self.model
            .spaces(output)
            .iter()
            .filter(move |space| !narrow || Some(space.id) == visible)
            .flat_map(|space| space.windows.iter().copied())
    }
}

/// Icons are the item now, so they are sized from the bar's height rather than
/// its text: they fill it, minus the island's own breathing room.
fn icon_size(ctx: &Ctx) -> u16 {
    ((ctx.height as f32 * 0.75).round() as u16).clamp(12, 28)
}

/// Run one niri action and report the outcome back to this module.
fn act(action: Action) -> Task<Message> {
    niri::act(action, |result| event_message(Event::Ipc(Source::Taskbar, result)))
}

/// A taskbar item. `#taskbar button.active { background: @hover-bg }` from the
/// waybar CSS, plus an accent label: the bar lifts the whole cell while the
/// pointer is over it, so a fill alone would vanish exactly when you are about
/// to click.
fn item_colors(
    palette: Palette,
    focused: bool,
    urgent: bool,
    connected: bool,
) -> (Color, Option<Color>) {
    if !connected {
        (palette.overlay0, None)
    } else if urgent {
        (palette.crust, Some(palette.red))
    } else if focused {
        (palette.accent(), Some(palette.surface1))
    } else {
        (palette.muted(), None)
    }
}

/// A filled item keeps its own colour under the pointer; an unfilled one lights
/// up, which is the affordance the waybar `:hover` rules gave. The lift is
/// measured from the island the strip sits on.
fn item_fill(palette: Palette, background: Option<Color>) -> crate::fill::Fill {
    let island = ISLAND.color(&palette).unwrap_or_else(|| palette.bar_bg());
    crate::fill::Fill {
        base: background,
        over: background.or(Some(palette.hover_over(island))),
        pressed: background.or(Some(palette.press_over(island))),
    }
}

/// Wrap a module event for the bar's message type.
fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Taskbar(event))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn a_failure_stays_until_its_module_succeeds_niri_returns_or_the_popup_closes() {
        let mut state = State::default();
        state.niri(&niri::Event::Workspaces(Arc::new(Vec::new())));
        let _ = state.update(Event::Ipc(Source::Workspaces, Err("refused".into())));
        assert_eq!(
            state.failure,
            Some((Source::Workspaces, "refused".to_owned()))
        );
        // Another module's success says nothing about this failure.
        let _ = state.update(Event::Ipc(Source::Taskbar, Ok(())));
        assert!(state.failure.is_some());
        let _ = state.update(Event::Ipc(Source::Workspaces, Ok(())));
        assert!(state.failure.is_none());

        let _ = state.update(Event::Ipc(Source::Taskbar, Err("refused".into())));
        let _ = state.update(Event::Dismissed);
        assert!(state.failure.is_none());

        let _ = state.update(Event::Ipc(Source::Taskbar, Err("no socket".into())));
        state.niri(&niri::Event::Disconnected("connection reset".into()));
        assert!(!state.model.connected());
        assert_eq!(state.model.lost(), Some("connection reset"));
        state.niri(&niri::Event::Windows(Arc::new(Vec::new())));
        assert!(state.model.connected());
        assert!(state.model.lost().is_none());
        assert!(state.failure.is_none(), "a reconnect makes old failures moot");
    }

    #[test]
    fn the_workspace_scope_lists_only_what_the_output_shows() {
        use niri::tests::{feed, window, workspace};
        use niri_ipc::Event as NiriEvent;

        let mut state = State::default();
        let mut projector = niri::Projector::new(Needs::Detail);
        feed(
            &mut projector,
            &mut state.model,
            vec![
                NiriEvent::WorkspacesChanged {
                    workspaces: vec![workspace(1, 1, "DP-1", false), workspace(2, 2, "DP-1", true)],
                },
                NiriEvent::WindowsChanged {
                    windows: vec![window(10, 1, 1), window(11, 2, 2), window(12, 2, 1)],
                },
            ],
        );
        let output = Some("DP-1");
        assert_eq!(
            state.strip(output, TaskbarScope::Output).collect::<Vec<_>>(),
            [10, 12, 11]
        );
        assert_eq!(
            state.strip(output, TaskbarScope::Workspace).collect::<Vec<_>>(),
            [12, 11]
        );
    }
}
