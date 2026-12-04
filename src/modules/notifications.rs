//! Notifications: mako, driven by its own D-Bus interface.
//!
//! mako publishes `fr.emersion.Mako` on the `org.freedesktop.Notifications`
//! bus name (path `/fr/emersion/Mako`, confirmed by introspection on this
//! machine, mako 1.11). Its `Notifications` and `Modes` properties are
//! declared `emits-invalidation`, so every arrival, expiry, dismissal and mode
//! change lands as a `PropertiesChanged` with the name invalidated; the module
//! re-reads the lists on that signal and never polls. waybar ran `makoctl
//! list` on a five-second interval and counted lines with grep.
//!
//! The waybar module could only count, toggle do-not-disturb and dismiss
//! everything. Here the popup is the notification list itself, grouped by app
//! with the newest first: per-entry dismiss, per-entry default action, restore
//! from history, and do-not-disturb for a while or until morning.
//!
//! mako keeps no timestamps, so the bar stamps each notification the first
//! time it sees it. One that was already waiting when the bar started has no
//! known arrival and shows none, rather than a time the bar made up. And mako
//! has no timed modes, so a timed do-not-disturb is the bar's: it owns the
//! deadline, writes it to its state file (see [`crate::persist`]) so a restart
//! keeps it, and lifts the mode when the deadline passes, at startup included.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime};

use cosmic::app::Task;
use cosmic::iced::futures::{SinkExt, Stream, StreamExt};
use cosmic::iced::{ContentFit, Length, Subscription};
use cosmic::{Apply, Element};
use cosmic::widget;
use zbus::zvariant::Value;

use crate::bar::Message;
use crate::confirm::{self, Confirm, Press, Token};
use crate::modules::{Ctx, ModuleEvent};
use crate::popup::{self, Card, Chip};
use crate::theme::Island;

/// waybar painted `#custom-mako` `@tray`, which is `@mantle`.
pub const ISLAND: Island = Island::Join;

/// nf-md-bell_badge: something is waiting.
const BELL_WAITING: &str = "\u{f116b}";
/// nf-md-bell_outline: nothing waiting.
const BELL_IDLE: &str = "\u{f009c}";
/// nf-md-bell_off: do-not-disturb, with notifications piling up behind it.
const BELL_DND_WAITING: &str = "\u{f009b}";
/// nf-md-bell_off_outline: do-not-disturb and nothing waiting.
const BELL_DND_IDLE: &str = "\u{f0a91}";
/// nf-md-close: dismiss one entry.
const DISMISS: &str = "\u{f0156}";

/// mako's mode for "hold everything back", the one `makoctl mode -t
/// do-not-disturb` toggled.
const DND: &str = "do-not-disturb";
/// mako's always-present base mode; dropping it would break its config match.
const DEFAULT_MODE: &str = "default";

const SERVICE: &str = "org.freedesktop.Notifications";
const MAKO_PATH: &str = "/fr/emersion/Mako";

/// Longest summary and body rendered in the popup before elision.
const SUMMARY_LIMIT: usize = 64;
const BODY_LIMIT: usize = 160;
/// History entries shown; mako's own `max-history` is usually 5.
const HISTORY_LIMIT: usize = 5;
/// Preview texture bounds. Full-resolution screenshots are decoded and
/// downsampled off the UI thread before a widget ever sees them.
const IMAGE_WIDTH: u32 = 384;
const IMAGE_HEIGHT: u32 = 180;
const MAX_IMAGE_DIMENSION: u32 = 16_384;
const MAX_IMAGE_ALLOC: u64 = 192 * 1024 * 1024;

/// A timed do-not-disturb that runs to the morning ends at this hour.
const MORNING_HOUR: i8 = 8;
/// The short one.
const HOUR_MS: i64 = 60 * 60 * 1000;
/// Owner key in the bar's state file.
const PERSIST_KEY: &str = "notifications";

/// Reconnect ladder for a session bus that is down or restarting.
const RECONNECT_BACKOFF_SECS: [u64; 5] = [1, 2, 5, 10, 30];
/// A session that lasted this long was healthy: the next failure starts the
/// ladder over instead of inheriting an old outage's delay.
const STABLE_SESSION: Duration = Duration::from_secs(60);

/// One notification, flattened out of mako's `a{sv}` into what the bar draws.
#[derive(Debug, Clone)]
pub struct Notification {
    id: u32,
    app_name: String,
    summary: String,
    body: String,
    /// Local raster image supplied through mako's `app-icon` field. The path is
    /// cheap notification metadata; its thumbnail is loaded only for the popup.
    image_path: Option<PathBuf>,
    /// 0 low, 1 normal, 2 critical, per the freedesktop spec.
    urgency: u8,
    /// Action key to label, in the order mako returned them.
    actions: Vec<(String, String)>,
}

/// Everything the module knows, parsed off the UI thread.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    waiting: Vec<Notification>,
    history: Vec<Notification>,
    modes: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ImageCache {
    entries: HashMap<PathBuf, CachedImage>,
}

#[derive(Debug, Clone)]
struct CachedImage {
    fingerprint: Fingerprint,
    /// `None` remembers a failed decode until the file changes.
    handle: Option<widget::image::Handle>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    len: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone)]
struct ImageRequest {
    revision: u64,
    paths: Vec<PathBuf>,
    cached: ImageCache,
}

// The cached handles are input data, not subscription identity. A result must
// not restart its own request; a new mako snapshot must invalidate old work
// even when an application overwrites the same path.
impl PartialEq for ImageRequest {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision && self.paths == other.paths
    }
}

impl Eq for ImageRequest {}

impl Hash for ImageRequest {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.revision.hash(state);
        self.paths.hash(state);
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// The session bus, with a terse `Debug`: the bar logs every message it
/// handles, and a `zbus::Connection` prints its entire match-rule table.
#[derive(Clone)]
pub struct Bus(zbus::Connection);

impl std::fmt::Debug for Bus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Bus")
    }
}

/// What the popup's do-not-disturb chips ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Silence {
    /// Let notifications through again.
    Off,
    /// Until it is turned off.
    On,
    /// For [`HOUR_MS`].
    Hour,
    /// Until the next [`MORNING_HOUR`] o'clock.
    Morning,
}

/// A do-not-disturb the bar will lift on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Timed {
    until_ms: i64,
    /// mako has been seen in do-not-disturb since this was set. Until then, a
    /// snapshot without the mode is one read before the mode was set, not the
    /// user turning it off somewhere else.
    confirmed: bool,
}

/// The state file's entry for this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Persisted {
    dnd_until_ms: i64,
}

#[derive(Debug, Clone)]
pub enum Event {
    /// mako answered. Carries the bus so `update` can call it back.
    Connected(Bus),
    Snapshot(Arc<Snapshot>),
    ImagesLoaded {
        revision: u64,
        paths: Arc<[PathBuf]>,
        images: ImageCache,
    },
    ImagesCleared,
    /// The service is not on the bus: the module hides.
    Absent,
    Disconnected,
    Dismiss(u32),
    /// Dismiss everything at once: the bar cell's right-click, which has no
    /// surface to ask on (mako keeps every dismissed notification in its
    /// history, and `restore` brings them back one by one).
    DismissAll,
    /// The popup's `dismiss all` chip, or the confirm chip once that armed:
    /// the popup asks first, inline, before clearing the list it is showing.
    ClearAll,
    /// The confirmation's cancel chip, or Esc.
    CancelClear,
    ClearExpired(Token),
    /// The popup closed.
    Closed,
    Invoke { id: u32, action: String },
    Restore,
    /// A do-not-disturb chip.
    Silence(Silence),
    /// The state file's deadline, read once at startup: `None` when there was
    /// none.
    Restored(Option<i64>),
    /// The timed do-not-disturb's deadline came.
    Expired,
    /// Show or fold the older notifications of the app with this name.
    Expand(String),
    /// Result of a mutation, so a failure is visible instead of silent.
    Mutated(Result<(), String>),
}

#[derive(Debug, Default)]
pub struct State {
    connection: Option<zbus::Connection>,
    snapshot: Option<Arc<Snapshot>>,
    revision: u64,
    images: ImageCache,
    error: Option<String>,
    /// Armed by the popup's `dismiss all`.
    clear: Confirm<()>,
    /// The waiting list as groups of indices into it, one per app, newest
    /// group first and newest first within each. Worked out once per
    /// snapshot, not once per frame.
    groups: Vec<Vec<usize>>,
    /// When the bar first saw each notification, waiting or in history, in
    /// wall-clock milliseconds. `None` until the first snapshot; inside, `None`
    /// for one that was already there when the bar started.
    arrivals: Option<HashMap<u32, Option<i64>>>,
    /// Apps whose older notifications are unfolded in the popup.
    expanded: Vec<String>,
    /// The deadline of a timed do-not-disturb.
    timed: Option<Timed>,
}

impl State {
    /// Text and counts stay on the always-live mako signal stream. A second
    /// subscription exists only while the popup is open: it loads bounded
    /// thumbnails and is dropped — canceling queued work — on close.
    pub fn subscription(&self, open: bool) -> Subscription<Message> {
        let live = Subscription::run(stream).map(event_message);
        let images = if open {
            Subscription::run_with(
                ImageRequest {
                    revision: self.revision,
                    paths: self.image_paths(),
                    cached: self.images.clone(),
                },
                image_stream,
            )
            .map(event_message)
        } else {
            Subscription::run(clear_images).map(event_message)
        };
        let escape = self.clear.escape(|| event_message(Event::CancelClear));
        // The deadline only needs watching while mako is actually holding
        // notifications back; a deadline already past fires at once, which is
        // how one that ran out while the bar was not running gets lifted.
        let deadline = match self.timed {
            Some(timed) if self.snapshot.as_deref().is_some_and(Snapshot::dnd) => {
                Subscription::run_with(timed.until_ms, |until| deadline(*until)).map(event_message)
            }
            _ => Subscription::none(),
        };
        Subscription::batch([live, images, escape, deadline])
    }

    fn image_paths(&self) -> Vec<PathBuf> {
        self.snapshot
            .as_deref()
            .map(image_paths)
            .unwrap_or_default()
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Connected(Bus(connection)) => {
                self.connection = Some(connection);
                self.error = None;
                Task::none()
            }
            Event::Snapshot(snapshot) => {
                self.revision = self.revision.wrapping_add(1);
                let paths = image_paths(&snapshot);
                self.images.entries.retain(|path, _| paths.contains(path));
                // Emptied some other way (a dismiss from mako's own keybind):
                // an arming over nothing must not outlive the list, or the
                // next notification to arrive would be one press from going.
                if snapshot.waiting.is_empty() {
                    self.clear.cancel();
                }
                self.stamp(&snapshot, now_ms());
                self.groups = groups(&snapshot.waiting);
                self.expanded
                    .retain(|app| snapshot.waiting.iter().any(|entry| &entry.app_name == app));
                let dnd = snapshot.dnd();
                self.snapshot = Some(snapshot);
                self.reconcile(dnd)
            }
            Event::ImagesLoaded {
                revision,
                paths,
                images,
            } => {
                if revision == self.revision && self.image_paths().as_slice() == paths.as_ref() {
                    self.images = images;
                }
                Task::none()
            }
            Event::ImagesCleared => {
                self.images.entries.clear();
                Task::none()
            }
            Event::Absent => {
                self.forget();
                Task::none()
            }
            Event::Disconnected => {
                self.connection = None;
                self.forget();
                Task::none()
            }
            Event::Dismiss(id) => self.call(move |mako| async move {
                mako.dismiss_notifications(HashMap::from([("id", Value::U32(id))]))
                    .await
            }),
            Event::DismissAll => self
                .call(|mako| async move {
                    mako.dismiss_notifications(HashMap::from([("all", Value::Bool(true))]))
                        .await
                })
                // Nothing is left to act on, so the list should not stay up.
                .chain(Task::done(cosmic::Action::App(Message::ClosePopup))),
            Event::ClearAll => match self.clear.press(()) {
                Press::Armed(token) => {
                    confirm::expiry(token, |token| event_message(Event::ClearExpired(token)))
                }
                Press::Settling => Task::none(),
                Press::Confirmed => self.update(Event::DismissAll),
            },
            Event::CancelClear => {
                self.clear.cancel();
                Task::none()
            }
            Event::Closed => {
                self.clear.cancel();
                self.expanded.clear();
                Task::none()
            }
            Event::Expand(app) => {
                match self.expanded.iter().position(|open| *open == app) {
                    Some(index) => {
                        self.expanded.remove(index);
                    }
                    None => self.expanded.push(app),
                }
                Task::none()
            }
            Event::ClearExpired(token) => {
                self.clear.expire(token);
                Task::none()
            }
            Event::Invoke { id, action } => self
                .call(move |mako| async move { mako.invoke_action(id, &action).await })
                // The action usually raises a window; the popup would be in
                // front of whatever the user just asked for.
                .chain(Task::done(cosmic::Action::App(Message::ClosePopup))),
            Event::Restore => self.call(|mako| async move { mako.restore_notification().await }),
            Event::Silence(silence) => {
                let until = silence.until(&jiff::Zoned::now());
                let timed = until.map(|until_ms| Timed {
                    until_ms,
                    confirmed: false,
                });
                let save = self.set_timed(timed);
                self.set_dnd(silence != Silence::Off).chain(save)
            }
            Event::Restored(until) => {
                // Anything set in this run already is newer than the file.
                if self.timed.is_some() {
                    return Task::none();
                }
                self.timed = until.map(|until_ms| Timed {
                    until_ms,
                    // Written once mako had the mode, and the first snapshot
                    // is the truth about whether it still does.
                    confirmed: true,
                });
                match self.snapshot.as_deref().map(Snapshot::dnd) {
                    Some(dnd) => self.reconcile(dnd),
                    None => Task::none(),
                }
            }
            Event::Expired => {
                // A deadline moved by a newer choice is not this one.
                if self.timed.is_none_or(|timed| timed.until_ms > now_ms()) {
                    return Task::none();
                }
                let save = self.set_timed(None);
                self.set_dnd(false).chain(save)
            }
            Event::Mutated(result) => {
                self.error = result.err();
                Task::none()
            }
        }
    }

    /// `None` hides the module: with no notification service there is nothing
    /// to count and nothing the popup could do.
    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let snapshot = self.snapshot.as_ref()?;
        let palette = ctx.palette;
        let count = snapshot.waiting.len();
        let dnd = snapshot.dnd();

        let (glyph, color) = match (dnd, count) {
            // waybar's `.dnd-notification` and `.dnd-none` were both @overlay0.
            (true, 0) => (BELL_DND_IDLE, palette.overlay0),
            (true, _) => (BELL_DND_WAITING, palette.overlay0),
            (false, 0) => (BELL_IDLE, palette.muted()),
            // waybar's `.notification` was @accent; a critical notification
            // earns the critical colour instead.
            (false, _) => (
                BELL_WAITING,
                if snapshot.critical() {
                    palette.red
                } else {
                    palette.accent()
                },
            ),
        };

        let rest = if count > 0 {
            count.to_string()
        } else {
            String::new()
        };
        Some(crate::theme::label(
            glyph,
            rest,
            ctx.font_size,
            cosmic::theme::Text::Color(color),
        ))
    }

    /// Mirrors `popup`'s own test, so the bar can ask which cells are
    /// clickable without building any popup's contents.
    /// The quick-settings tile: do not disturb, and when it lifts.
    pub fn tile(&self) -> Option<crate::modules::group::Tile<'_>> {
        let dnd = self.snapshot.as_ref()?.dnd();
        Some(crate::modules::group::Tile {
            glyph: if dnd { BELL_DND_IDLE } else { BELL_IDLE },
            name: "Do not disturb",
            detail: match (dnd, self.timed) {
                (false, _) => "off".into(),
                (true, Some(timed)) => format!(
                    "until {}",
                    crate::bar::local(timed.until_ms).strftime("%H:%M")
                )
                .into(),
                (true, None) => "on".into(),
            },
            on: dnd,
            toggle: Some(event_message(Event::Silence(match dnd {
                true => Silence::Off,
                false => Silence::On,
            }))),
        })
    }

    pub fn has_popup(&self) -> bool {
        self.snapshot.is_some()
    }

    /// An armed dismiss-all cancels on Esc (see `escape` in `subscription`),
    /// so Esc does not also close the popup.
    pub fn claims(&self) -> crate::focus::Claims {
        crate::focus::Claims {
            escape: self.clear.armed().is_some(),
            ..Default::default()
        }
    }

    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let snapshot = self.snapshot.as_ref()?;
        let palette = ctx.palette;
        let waiting = snapshot.waiting.len();
        let dnd = snapshot.dnd();

        // The popup hangs under the bell glyph, so the header owes the count it
        // is listing and whether mako is holding them back, with the glyph
        // the bar cell has for the same state: lit while something waits,
        // muted while nothing does or mako is holding it back.
        let (glyph, tint) = match (dnd, waiting) {
            (true, 0) => (BELL_DND_IDLE, palette.muted()),
            (true, _) => (BELL_DND_WAITING, palette.muted()),
            (false, 0) => (BELL_IDLE, palette.muted()),
            (false, _) if snapshot.critical() => (BELL_WAITING, palette.red),
            (false, _) => (BELL_WAITING, palette.accent()),
        };
        let count = match waiting {
            0 => Cow::Borrowed("nothing waiting"),
            1 => Cow::Borrowed("1 waiting"),
            waiting => Cow::Owned(format!("{waiting} waiting")),
        };
        let state = match (dnd, self.timed) {
            (true, Some(timed)) => format!("{count} · silenced until {}", clock(timed.until_ms)),
            (true, None) => format!("{count} · silenced"),
            (false, _) => count.into_owned(),
        };
        let mut card =
            Card::new().block(popup::header(glyph, Some(tint), "Notifications", state, [], ctx));

        // Do not disturb is a setting, so it is drawn as one: its name and
        // state on the left, a switch on the right, and while it is off the
        // two ways to turn it on for a while beside the switch.
        // The chips come and go as a group in a row of their own, so the
        // switch keeps its place in the header's children - and with it the
        // keyboard focus that just pressed it.
        let lasting = popup::actions(match dnd {
            true => Vec::new(),
            false => [(Silence::Hour, "1 h"), (Silence::Morning, MORNING_LABEL)]
                .into_iter()
                .map(|(silence, label)| {
                    popup::chip(
                        label,
                        Chip::Plain,
                        ctx,
                        Some(event_message(Event::Silence(silence))),
                    )
                })
                .collect(),
        });
        let switch = crate::toggle::toggle(
            dnd,
            Some(event_message(Event::Silence(match dnd {
                true => Silence::Off,
                false => Silence::On,
            }))),
            palette,
        );
        let dnd_state = match (dnd, self.timed) {
            (true, Some(timed)) => Cow::Owned(format!("until {}", clock(timed.until_ms))),
            (true, None) => Cow::Borrowed("until turned off"),
            (false, _) => Cow::Borrowed("off"),
        };
        card = card.block(popup::split(
            popup::lines()
                .push(popup::item("Do not disturb", ctx))
                .push(popup::detail(dnd_state, ctx)),
            [lasting.into(), switch.into()],
        ));

        let history: Vec<&Notification> = snapshot.history.iter().take(HISTORY_LIMIT).collect();
        if waiting > 0 || !history.is_empty() {
            let mut list = popup::column();
            for group in &self.groups {
                list = list.push(self.group(&snapshot.waiting, group, ctx));
            }
            if !history.is_empty() {
                list = list.push(popup::split(
                    popup::section("dismissed", ctx),
                    // mako restores the most recent dismissal and nothing
                    // else, so the chip says which one it will bring back.
                    [popup::chip(
                        "restore latest",
                        Chip::Plain,
                        ctx,
                        Some(event_message(Event::Restore)),
                    )],
                ));
                // A dismissed notification has no actions left to offer, so
                // its line is just enough to recognise what was restored.
                for notification in &history {
                    list = list.push(popup::split(
                        popup::one_line(popup::detail(notification.recap(), ctx)),
                        self.ago(notification.id, ctx).map(|ago| {
                            popup::detail(ago, ctx)
                                .class(cosmic::theme::Text::Color(palette.faint()))
                                .into()
                        }),
                    ));
                }
            }
            card = card.list(list);
        }

        let modes = snapshot
            .modes
            .iter()
            .filter(|mode| *mode != DEFAULT_MODE && *mode != DND)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        // Armed, the footer is the confirmation: it replaces the chip that
        // armed it, in place. With nothing waiting there is nothing to
        // dismiss, and a mode other than the default is the only thing left
        // worth a line, so the footer is only there when it has one of the two.
        let mode = (!modes.is_empty()).then(|| popup::detail(format!("mode: {modes}"), ctx));
        let footer: Option<Element<'_, Message>> = if self.clear.is_armed(&()) && waiting > 0 {
            Some(
                popup::confirm(
                    match waiting {
                        1 => "Dismiss 1 notification?".to_owned(),
                        waiting => format!("Dismiss {waiting} notifications?"),
                    },
                    "dismiss all",
                    event_message(Event::ClearAll),
                    event_message(Event::CancelClear),
                )
                .detail("mako keeps them in its history; restore brings back the latest.")
                .view(ctx),
            )
        } else if waiting > 0 || mode.is_some() {
            Some(
                popup::split(
                    mode.map_or_else(|| widget::Space::new().into(), Element::from),
                    (waiting > 0).then(|| {
                        popup::chip(
                            "dismiss all",
                            Chip::Danger,
                            ctx,
                            Some(event_message(Event::ClearAll)),
                        )
                    }),
                )
                .into(),
            )
        } else {
            None
        };
        card = card.maybe(footer);

        Some(
            card.maybe(self.error.as_ref().map(|error| {
                popup::detail(error.as_str(), ctx).class(cosmic::theme::Text::Color(palette.red))
            }))
            .build(),
        )
    }

    /// Nothing here changes per second. The relative arrival times change by
    /// the minute, which is the bar's own slow clock.
    pub fn fast_tick(&self, _open: bool) -> bool {
        false
    }

    /// When the bar first saw `id`, said relative to this frame: `4m`.
    fn ago(&self, id: u32, ctx: &Ctx) -> Option<String> {
        let at = self.arrivals.as_ref()?.get(&id).copied().flatten()?;
        Some(ago(ctx.now_ms, at))
    }

    /// One app's notifications: a line naming the app, how many it has
    /// waiting and when the newest came, then the newest in full. The older
    /// ones fold behind one line that unfolds them. A group holding a critical
    /// notification sits on the same red tint an armed confirmation does.
    fn group<'a>(
        &'a self,
        waiting: &'a [Notification],
        group: &[usize],
        ctx: &Ctx,
    ) -> Element<'a, Message> {
        let palette = ctx.palette;
        let Some(newest) = group.first().map(|index| &waiting[*index]) else {
            return popup::lines().into();
        };
        let app = newest.app_name.as_str();
        let critical = group.iter().any(|index| waiting[*index].urgency >= 2);
        let low = group.iter().all(|index| waiting[*index].urgency == 0);
        let mut name = String::from(match app.is_empty() {
            true => "unknown app",
            false => app,
        });
        if group.len() > 1 {
            name.push_str(&format!(" · {}", group.len()));
        }
        if critical {
            name.push_str(" · critical");
        }
        let heading = popup::detail(name, ctx).class(cosmic::theme::Text::Color(match () {
            _ if critical => palette.red,
            _ if low => palette.overlay0,
            _ => palette.muted(),
        }));
        let mut lines = popup::lines().push(popup::split(
            heading,
            self.ago(newest.id, ctx)
                .map(|ago| popup::detail(ago, ctx).into()),
        ));

        let expanded = self.expanded.iter().any(|open| open == app);
        let shown = if expanded { group.len() } else { 1 };
        for (position, index) in group.iter().take(shown).enumerate() {
            let notification = &waiting[*index];
            // The group's line already dates the newest; an unfolded older one
            // says its own time.
            let when = (position > 0)
                .then(|| self.ago(notification.id, ctx))
                .flatten();
            lines = lines.push(self.entry(notification, when, ctx));
        }
        if group.len() > 1 {
            let fold = match expanded {
                true => Cow::Borrowed("show fewer"),
                false => {
                    let next = &waiting[group[1]];
                    let mut text = format!("+{} earlier", group.len() - 1);
                    if let Some(ago) = self.ago(next.id, ctx) {
                        text.push_str(" · ");
                        text.push_str(&ago);
                    }
                    Cow::Owned(text)
                }
            };
            lines = lines.push(popup::row(
                popup::detail(fold, ctx),
                palette,
                Some(event_message(Event::Expand(app.to_owned()))),
            ));
        }
        match critical {
            true => lines
                .apply(widget::container)
                .padding([popup::GAP, popup::ROW_GAP])
                .width(Length::Fill)
                .class(crate::theme::confirm(palette))
                .into(),
            false => lines.into(),
        }
    }

    /// One notification: clicking its text or image invokes the default
    /// action, the glyph chip dismisses it, and any further actions get a chip
    /// of their own. `when` heads it for an older one shown unfolded.
    fn entry<'a>(
        &'a self,
        notification: &'a Notification,
        when: Option<String>,
        ctx: &Ctx,
    ) -> Element<'a, Message> {
        let palette = ctx.palette;
        let mut lines = popup::lines();
        if let Some(when) = when {
            lines = lines.push(popup::detail(when, ctx));
        }
        lines = lines.push(
            popup::item(popup::elide(&notification.summary, SUMMARY_LIMIT), ctx).class(
                cosmic::theme::Text::Color(match notification.urgency {
                    2 => palette.red,
                    _ => palette.fg(),
                }),
            ),
        );
        if !notification.body.is_empty() {
            lines = lines.push(popup::detail(popup::elide(&notification.body, BODY_LIMIT), ctx));
        }

        let default_action = notification
            .actions
            .iter()
            .find(|(key, _)| key == "default")
            .map(|(key, _)| key);
        let invoke_default = || {
            default_action.map(|action| {
                event_message(Event::Invoke {
                    id: notification.id,
                    action: action.clone(),
                })
            })
        };
        // Only a notification that has somewhere to go is a click target; one
        // without a default action is text that happens to have chips beside
        // it, and lighting it up would promise an action it cannot perform.
        let content: Element<'a, Message> = match invoke_default() {
            Some(message) => popup::row(lines, palette, Some(message)),
            None => lines.into(),
        };

        let mut actions: Vec<Element<'a, Message>> = notification
            .actions
            .iter()
            .filter(|(key, _)| key != "default")
            .map(|(key, label)| {
                popup::chip(
                    label.as_str(),
                    Chip::Plain,
                    ctx,
                    Some(event_message(Event::Invoke {
                        id: notification.id,
                        action: key.clone(),
                    })),
                )
            })
            .collect();
        actions.push(popup::icon_chip(
            DISMISS,
            Chip::Remove,
            ctx,
            Some(event_message(Event::Dismiss(notification.id))),
        ));

        let mut entry = popup::lines().push(popup::split(content, actions));
        if let Some(handle) = notification
            .image_path
            .as_deref()
            .and_then(|path| self.images.handle(path))
        {
            let image = widget::image(handle)
                .width(Length::Fill)
                .height(Length::Fixed(IMAGE_HEIGHT as f32))
                .content_fit(ContentFit::Contain)
                .border_radius(crate::theme::ROW_CORNERS);
            entry = entry.push(match invoke_default() {
                Some(message) => popup::row(image, palette, Some(message)),
                None => image.into(),
            });
        }
        entry.into()
    }

    /// Stamp the notifications this snapshot brings that the bar has not seen
    /// before, and forget the ones it no longer lists.
    fn stamp(&mut self, snapshot: &Snapshot, now: i64) {
        let ids = snapshot
            .waiting
            .iter()
            .chain(&snapshot.history)
            .map(|notification| notification.id);
        self.arrivals = Some(match &self.arrivals {
            // The first look: whatever is there already came at a time
            // nobody recorded.
            None => ids.map(|id| (id, None)).collect(),
            Some(known) => ids
                .map(|id| (id, known.get(&id).copied().unwrap_or(Some(now))))
                .collect(),
        });
    }

    /// mako went away: whatever it listed is gone with it, and its ids will
    /// start over.
    fn forget(&mut self) {
        self.snapshot = None;
        self.clear.cancel();
        self.images.entries.clear();
        self.groups.clear();
        self.arrivals = None;
        self.expanded.clear();
    }

    /// Hold the timed do-not-disturb to what mako says: seen in the mode, the
    /// deadline is confirmed; seen out of it after that, someone lifted it
    /// another way (`makoctl`, a mako restart), and the deadline goes too.
    fn reconcile(&mut self, dnd: bool) -> Task<Message> {
        match self.timed {
            Some(timed) if dnd => {
                self.timed = Some(Timed {
                    confirmed: true,
                    ..timed
                });
                Task::none()
            }
            Some(timed) if timed.confirmed => self.set_timed(None),
            _ => Task::none(),
        }
    }

    /// Replace the deadline, and write it to the state file when it moved.
    fn set_timed(&mut self, timed: Option<Timed>) -> Task<Message> {
        let before = self.timed.map(|timed| timed.until_ms);
        self.timed = timed;
        let after = timed.map(|timed| timed.until_ms);
        if before == after {
            return Task::none();
        }
        cosmic::iced::Task::future(async move {
            let saved = tokio::task::spawn_blocking(move || {
                crate::persist::store(
                    PERSIST_KEY,
                    after
                        .map(|dnd_until_ms| Persisted { dnd_until_ms })
                        .as_ref(),
                )
            })
            .await;
            if let Err(error) = saved.map_err(anyhow::Error::from).and_then(|saved| saved) {
                log::warn!("could not save the do-not-disturb deadline: {error:#}");
            }
        })
        .discard()
    }

    /// Put mako in or out of do-not-disturb, keeping every other mode.
    fn set_dnd(&self, on: bool) -> Task<Message> {
        let current = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.modes.as_slice())
            .unwrap_or_default();
        let modes = modes_with_dnd(current, on);
        self.call(move |mako| async move {
            let modes: Vec<&str> = modes.iter().map(String::as_str).collect();
            mako.set_modes(&modes).await
        })
    }

    /// Run one mako method on the session bus. mako answers every mutation
    /// with a `PropertiesChanged`, so the refreshed list arrives through the
    /// subscription instead of being fetched here.
    fn call<F, Fut>(&self, request: F) -> Task<Message>
    where
        F: FnOnce(MakoProxy<'static>) -> Fut + Send + 'static,
        Fut: Future<Output = zbus::Result<()>> + Send,
    {
        let Some(connection) = self.connection.clone() else {
            return Task::none();
        };
        Task::future(async move {
            let result = async {
                let mako = MakoProxy::new(&connection).await?;
                request(mako).await
            }
            .await;
            cosmic::Action::App(event_message(Event::Mutated(
                result.map_err(|error| error.to_string()),
            )))
        })
    }
}

impl Snapshot {
    fn dnd(&self) -> bool {
        self.modes.iter().any(|mode| mode == DND)
    }

    fn critical(&self) -> bool {
        self.waiting.iter().any(|entry| entry.urgency >= 2)
    }
}

/// mako's private interface. Only the methods are declared: the two properties
/// carry the same data as `ListNotifications`/`ListModes`, and asking for them
/// as methods keeps zbus's property cache out of the picture.
#[zbus::proxy(
    interface = "fr.emersion.Mako",
    default_service = "org.freedesktop.Notifications",
    default_path = "/fr/emersion/Mako"
)]
trait Mako {
    /// Keys mako understands: `id` (u32), `all` (bool), `group` (bool),
    /// `history` (bool, default true).
    fn dismiss_notifications(&self, options: HashMap<&str, Value<'_>>) -> zbus::Result<()>;
    fn invoke_action(&self, id: u32, action: &str) -> zbus::Result<()>;
    fn list_notifications(
        &self,
    ) -> zbus::Result<Vec<HashMap<String, zbus::zvariant::OwnedValue>>>;
    fn list_history(&self) -> zbus::Result<Vec<HashMap<String, zbus::zvariant::OwnedValue>>>;
    fn list_modes(&self) -> zbus::Result<Vec<String>>;
    fn restore_notification(&self) -> zbus::Result<()>;
    fn set_modes(&self, modes: &[&str]) -> zbus::Result<()>;
}

/// Wrap a module event for the bar's message type.
fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Notifications(event))
}

/// The chip for [`Silence::Morning`], kept in step with [`MORNING_HOUR`].
const MORNING_LABEL: &str = "until 8:00";

impl Silence {
    /// The deadline this choice sets, in wall-clock milliseconds: `None` for
    /// one with no end, or for turning it off.
    fn until(self, now: &jiff::Zoned) -> Option<i64> {
        let now_ms = now.timestamp().as_millisecond();
        match self {
            Self::Off | Self::On => None,
            Self::Hour => Some(now_ms + HOUR_MS),
            // The next morning: today's, when it is still ahead.
            Self::Morning => {
                let today = now.date().at(MORNING_HOUR, 0, 0, 0);
                let mut at = today.to_zoned(now.time_zone().clone()).ok()?;
                if at.timestamp() <= now.timestamp() {
                    at = today
                        .date()
                        .tomorrow()
                        .ok()?
                        .at(MORNING_HOUR, 0, 0, 0)
                        .to_zoned(now.time_zone().clone())
                        .ok()?;
                }
                Some(at.timestamp().as_millisecond())
            }
        }
    }
}

/// mako's mode list with do-not-disturb added or taken out, every other mode
/// kept. The base mode stays when nothing else is left: mako's config matches
/// on it.
fn modes_with_dnd(current: &[String], on: bool) -> Vec<String> {
    let mut modes: Vec<String> = current
        .iter()
        .filter(|mode| *mode != DND)
        .cloned()
        .collect();
    if modes.is_empty() {
        modes.push(DEFAULT_MODE.to_owned());
    }
    if on {
        modes.push(DND.to_owned());
    }
    modes
}

/// The waiting list grouped by app: indices into `waiting`, newest first in
/// each group, and the group with the newest notification first. mako numbers
/// notifications in the order they arrive, so the id is the arrival order even
/// for the ones the bar has no time for.
fn groups(waiting: &[Notification]) -> Vec<Vec<usize>> {
    let mut order: Vec<usize> = (0..waiting.len()).collect();
    order.sort_unstable_by_key(|index| std::cmp::Reverse(waiting[*index].id));
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for index in order {
        let app = &waiting[index].app_name;
        match groups
            .iter_mut()
            .find(|group| &waiting[group[0]].app_name == app)
        {
            Some(group) => group.push(index),
            None => groups.push(vec![index]),
        }
    }
    groups
}

impl Notification {
    /// One line to recognise a dismissed notification by: its app and summary,
    /// or the body when it has neither. A part the sender left empty is
    /// dropped with its separator rather than leaving a ` · ` hanging off the
    /// line - an app that sets only a desktop entry has no app name at all.
    fn recap(&self) -> String {
        let summary = popup::elide(&self.summary, SUMMARY_LIMIT);
        let line = [self.app_name.as_str(), &summary]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        match line.is_empty() {
            true => popup::elide(&self.body, SUMMARY_LIMIT).into_owned(),
            false => line,
        }
    }
}

/// How long ago, as briefly as a glance needs: `now`, `4m`, `2h`, `3d`.
fn ago(now_ms: i64, at_ms: i64) -> String {
    let minutes = (now_ms - at_ms).max(0) / 60_000;
    match minutes {
        0 => "now".to_owned(),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h", minutes / 60),
        _ => format!("{}d", minutes / 1440),
    }
}

/// `18:00`: a deadline is never more than a day out.
fn clock(at_ms: i64) -> String {
    jiff::Timestamp::from_millisecond(at_ms)
        .map(|at| {
            at.to_zoned(jiff::tz::TimeZone::system())
                .strftime("%H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

/// Fires [`Event::Expired`] once the wall clock reaches `until_ms`.
///
/// It sleeps to the deadline or to the next whole minute, whichever is
/// sooner, and looks at the wall clock again each time. Tokio's sleep runs on
/// the monotonic clock, which stops while the machine is suspended: one long
/// sleep would lift a one-hour do-not-disturb an hour after the machine woke
/// up instead of at the hour. The minute boundary is when the bar's own clock
/// wakes anyway, so the checks ride that wakeup instead of adding one.
fn deadline(until_ms: i64) -> impl Stream<Item = Event> {
    cosmic::iced::stream::channel(1, async move |mut sender| {
        loop {
            let now = now_ms();
            if now >= until_ms {
                let _ = sender.send(Event::Expired).await;
                // Done: the subscription goes when the deadline does.
                return std::future::pending().await;
            }
            let to_minute = 60_000 - now.rem_euclid(60_000);
            let wait = (until_ms - now).min(to_minute).max(1);
            tokio::time::sleep(Duration::from_millis(wait as u64)).await;
        }
    })
}

fn clear_images() -> impl Stream<Item = Event> {
    cosmic::iced::futures::stream::once(async { Event::ImagesCleared })
}

fn image_stream(request: &ImageRequest) -> impl Stream<Item = Event> + use<> {
    let revision = request.revision;
    let mut images = request.cached.clone();
    let paths = request.paths.clone();
    cosmic::iced::stream::channel(1, async move |mut sender| {
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel_on_drop = CancelOnDrop(cancelled.clone());
        images.refresh(paths.clone(), cancelled.clone()).await;
        if !cancelled.load(Ordering::Acquire) {
            let _ = sender
                .send(Event::ImagesLoaded {
                    revision,
                    paths: paths.into(),
                    images,
                })
                .await;
        }
    })
}

fn stream() -> impl Stream<Item = Event> {
    cosmic::iced::stream::channel(8, async move |mut sender| {
        // A timed do-not-disturb set by an earlier run. Read before mako's
        // first snapshot is, so one that ran out meanwhile is lifted as soon as
        // the bar sees the mode.
        let restored = tokio::task::spawn_blocking(|| {
            crate::persist::load::<Persisted>(PERSIST_KEY).map(|saved| saved.dnd_until_ms)
        })
        .await
        .unwrap_or_default();
        if sender.send(Event::Restored(restored)).await.is_err() {
            return;
        }
        let mut attempt = 0usize;
        loop {
            let started = Instant::now();
            if let Err(error) = session(&mut sender).await {
                log::debug!("mako subscription ended: {error:#}");
            }
            let _ = sender.send(Event::Disconnected).await;
            if started.elapsed() >= STABLE_SESSION {
                attempt = 0;
            }
            let delay = RECONNECT_BACKOFF_SECS[attempt.min(RECONNECT_BACKOFF_SECS.len() - 1)];
            attempt = attempt.saturating_add(1);
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    })
}

/// One session bus connection's worth of updates. Returns only when the bus
/// itself goes away; mako coming and going is handled in place, so restarting
/// the daemon does not cost a reconnect ladder.
async fn session(
    sender: &mut cosmic::iced::futures::channel::mpsc::Sender<Event>,
) -> anyhow::Result<()> {
    let connection = zbus::Connection::session().await?;
    let dbus = zbus::fdo::DBusProxy::new(&connection).await?;
    // Only this one name: mako restarting, or not running yet.
    let mut owner_changed = dbus
        .receive_name_owner_changed_with_args(&[(0, SERVICE)])
        .await?;
    // `Notifications` and `Modes` are emits-invalidation, so the signal says
    // "re-read" rather than carrying the new value.
    let properties = zbus::fdo::PropertiesProxy::builder(&connection)
        .destination(SERVICE)?
        .path(MAKO_PATH)?
        .build()
        .await?;
    let mut changed = properties.receive_properties_changed().await?;

    if sender
        .send(Event::Connected(Bus(connection.clone())))
        .await
        .is_err()
    {
        return Ok(());
    }
    if publish(&connection, sender).await.is_err() {
        return Ok(());
    }

    loop {
        let refresh = tokio::select! {
            signal = changed.next() => signal.is_some(),
            // Any owner change for the name means mako appeared, vanished or
            // restarted; one refresh answers all three.
            signal = owner_changed.next() => signal.is_some(),
        };
        if !refresh {
            // Both signal streams ended: the connection is finished.
            return Ok(());
        }
        if publish(&connection, sender).await.is_err() {
            return Ok(());
        }
    }
}

/// Read mako's lists and push them. A failure here means the service is not on
/// the bus, which is a hidden module rather than an error.
async fn publish(
    connection: &zbus::Connection,
    sender: &mut cosmic::iced::futures::channel::mpsc::Sender<Event>,
) -> Result<(), ()> {
    let event = match snapshot(connection).await {
        Ok(snapshot) => Event::Snapshot(Arc::new(snapshot)),
        Err(error) => {
            log::debug!("mako unavailable: {error:#}");
            Event::Absent
        }
    };
    sender.send(event).await.map_err(|_| ())
}

async fn snapshot(connection: &zbus::Connection) -> anyhow::Result<Snapshot> {
    let mako = MakoProxy::new(connection).await?;
    let waiting = mako.list_notifications().await?;
    let history = mako.list_history().await?;
    Ok(Snapshot {
        waiting: waiting.iter().map(parse).collect(),
        history: history.iter().map(parse).collect(),
        modes: mako.list_modes().await?,
    })
}

fn image_paths(snapshot: &Snapshot) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = snapshot
        .waiting
        .iter()
        .filter_map(|notification| notification.image_path.clone())
        .collect();
    paths.sort_unstable();
    paths.dedup();
    paths
}

type Props = HashMap<String, zbus::zvariant::OwnedValue>;

/// Turn one `a{sv}` entry into a notification. Every field is optional as far
/// as this code is concerned: a missing or oddly typed key costs its own value
/// and nothing else.
fn parse(props: &Props) -> Notification {
    Notification {
        id: props
            .get("id")
            .and_then(|value| value.downcast_ref::<u32>().ok())
            .unwrap_or_default(),
        app_name: string(props, "app-name"),
        summary: string(props, "summary"),
        body: string(props, "body"),
        image_path: local_image_path(&string(props, "app-icon")),
        urgency: props
            .get("urgency")
            .and_then(|value| value.downcast_ref::<u8>().ok())
            .unwrap_or(1),
        actions: props.get("actions").map(actions).unwrap_or_default(),
    }
}

fn string(props: &Props, key: &str) -> String {
    props
        .get(key)
        .and_then(|value| value.downcast_ref::<&str>().ok())
        .unwrap_or_default()
        .to_owned()
}

impl ImageCache {
    /// Keep only requested images. Cache hits reuse the thumbnail handle;
    /// misses decode together on Tokio's blocking pool.
    async fn refresh(&mut self, paths: Vec<PathBuf>, cancelled: Arc<AtomicBool>) {
        let previous = std::mem::take(&mut self.entries);
        match tokio::task::spawn_blocking(move || load_images(paths, previous, &cancelled)).await {
            Ok(entries) => self.entries = entries,
            Err(error) => log::debug!("notification image worker failed: {error}"),
        }
    }

    fn handle(&self, path: &Path) -> Option<widget::image::Handle> {
        self.entries.get(path)?.handle.clone()
    }
}

fn load_images(
    paths: Vec<PathBuf>,
    mut previous: HashMap<PathBuf, CachedImage>,
    cancelled: &AtomicBool,
) -> HashMap<PathBuf, CachedImage> {
    let mut current = HashMap::with_capacity(paths.len());
    for path in paths {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        if current.contains_key(&path) {
            continue;
        }
        let Some(fingerprint) = fingerprint(&path) else {
            continue;
        };
        if let Some(cached) = previous.remove(&path)
            && cached.fingerprint == fingerprint
        {
            current.insert(path, cached);
            continue;
        }
        let handle = decode_thumbnail(&path);
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        current.insert(
            path,
            CachedImage {
                fingerprint,
                handle,
            },
        );
    }
    current
}

fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let metadata = path.metadata().ok()?;
    metadata.is_file().then(|| Fingerprint {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

fn decode_thumbnail(path: &Path) -> Option<widget::image::Handle> {
    let mut reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC);
    reader.limits(limits);

    let pixels = reader
        .decode()
        .inspect_err(|error| {
            log::debug!(
                "notification image {} could not be decoded: {error}",
                path.display()
            );
        })
        .ok()?
        .thumbnail(IMAGE_WIDTH, IMAGE_HEIGHT)
        .to_rgba8();
    let (width, height) = pixels.dimensions();
    Some(widget::image::Handle::from_rgba(
        width,
        height,
        pixels.into_raw(),
    ))
}

/// Mako exposes the original `app_icon` argument but not notification hints.
/// Screenshot tools, including niri's, put their capture here as a local path
/// or `file:` URI. Theme names remain ordinary app icons and are deliberately
/// not expanded into a large preview.
fn local_image_path(value: &str) -> Option<PathBuf> {
    let value = value.trim();
    let path = Path::new(value);
    if path.is_absolute() {
        return Some(path.to_owned());
    }
    let url = url::Url::parse(value).ok()?;
    (url.scheme() == "file")
        .then(|| url.to_file_path().ok())
        .flatten()
}

/// `a{ss}` of action key to label.
fn actions(value: &zbus::zvariant::OwnedValue) -> Vec<(String, String)> {
    let Value::Dict(dict) = &**value else {
        return Vec::new();
    };
    dict.iter()
        .filter_map(|(key, label)| {
            Some((
                key.downcast_ref::<&str>().ok()?.to_owned(),
                label.downcast_ref::<&str>().ok()?.to_owned(),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        Event, HOUR_MS, IMAGE_HEIGHT, IMAGE_WIDTH, ImageCache, Notification, Silence, Snapshot,
        State, Timed, ago, groups, load_images, local_image_path, modes_with_dnd,
    };

    fn note(id: u32, app: &str, urgency: u8) -> Notification {
        Notification {
            id,
            app_name: app.into(),
            summary: format!("#{id}"),
            body: String::new(),
            image_path: None,
            urgency,
            actions: Vec::new(),
        }
    }

    fn snapshot(waiting: Vec<Notification>, dnd: bool) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            waiting,
            history: Vec::new(),
            modes: match dnd {
                true => vec!["default".into(), "do-not-disturb".into()],
                false => vec!["default".into()],
            },
        })
    }

    #[test]
    fn recap_joins_only_the_parts_that_are_there() {
        let recap = |app: &str, summary: &str, body: &str| {
            Notification {
                app_name: app.into(),
                summary: summary.into(),
                body: body.into(),
                ..note(1, "", 1)
            }
            .recap()
        };
        assert_eq!(recap("niri", "Screenshot captured", ""), "niri · Screenshot captured");
        assert_eq!(recap("", "Claude Code · done", "x"), "Claude Code · done");
        assert_eq!(recap("mlq", "", "x"), "mlq");
        assert_eq!(recap("", "", "only a body"), "only a body");
        assert_eq!(recap("", "", ""), "");
    }

    #[test]
    fn groups_are_by_app_newest_first_inside_and_out() {
        let waiting = vec![
            note(3, "discord", 1),
            note(7, "mlq", 1),
            note(5, "discord", 1),
            note(1, "mlq", 2),
        ];
        let ids: Vec<Vec<u32>> = groups(&waiting)
            .iter()
            .map(|group| group.iter().map(|index| waiting[*index].id).collect())
            .collect();
        assert_eq!(ids, [vec![7, 1], vec![5, 3]]);
        assert!(groups(&[]).is_empty());
    }

    #[test]
    fn arrival_is_stamped_on_first_sight_and_unknown_for_what_was_there() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(snapshot(vec![note(1, "a", 1)], false)));
        let arrivals = state.arrivals.as_ref().unwrap();
        assert_eq!(arrivals.get(&1), Some(&None), "no made-up time");

        let _ = state.update(Event::Snapshot(snapshot(
            vec![note(1, "a", 1), note(2, "a", 1)],
            false,
        )));
        let arrivals = state.arrivals.as_ref().unwrap();
        assert_eq!(arrivals.get(&1), Some(&None));
        assert!(matches!(arrivals.get(&2), Some(Some(_))));
        let stamped = arrivals[&2];

        // A later snapshot keeps the first stamp and forgets what is gone.
        let _ = state.update(Event::Snapshot(snapshot(vec![note(2, "a", 1)], false)));
        let arrivals = state.arrivals.as_ref().unwrap();
        assert_eq!(arrivals.get(&2), Some(&stamped));
        assert!(!arrivals.contains_key(&1));

        // mako restarting starts the numbering, and the stamps, over.
        let _ = state.update(Event::Absent);
        assert!(state.arrivals.is_none());
    }

    #[test]
    fn relative_times_are_short() {
        assert_eq!(ago(59_000, 0), "now");
        assert_eq!(ago(4 * 60_000, 0), "4m");
        assert_eq!(ago(2 * 3_600_000 + 5, 0), "2h");
        assert_eq!(ago(3 * 86_400_000, 0), "3d");
        assert_eq!(ago(0, 10_000), "now", "a clock step back is not negative");
    }

    #[test]
    fn morning_is_the_next_eight_oclock() {
        let zone = jiff::tz::TimeZone::UTC;
        let at = |hour: i8, minute: i8| {
            jiff::civil::date(2026, 11, 30)
                .at(hour, minute, 0, 0)
                .to_zoned(zone.clone())
                .unwrap()
        };
        let ms = |zoned: jiff::Zoned| zoned.timestamp().as_millisecond();
        // After eight: tomorrow's.
        assert_eq!(
            Silence::Morning.until(&at(22, 15)),
            Some(ms(at(8, 0)) + 86_400_000)
        );
        // Before eight: this morning's.
        assert_eq!(Silence::Morning.until(&at(2, 0)), Some(ms(at(8, 0))));
        assert_eq!(Silence::Hour.until(&at(9, 0)), Some(ms(at(9, 0)) + HOUR_MS));
        assert_eq!(Silence::On.until(&at(9, 0)), None);
    }

    #[test]
    fn do_not_disturb_keeps_every_other_mode() {
        let modes = vec!["default".to_owned(), "work".to_owned()];
        assert_eq!(modes_with_dnd(&modes, true), ["default", "work", "do-not-disturb"]);
        let on = modes_with_dnd(&modes, true);
        assert_eq!(modes_with_dnd(&on, false), ["default", "work"]);
        assert_eq!(modes_with_dnd(&[], false), ["default"]);
    }

    #[test]
    fn a_timed_silence_survives_a_stale_read_but_not_a_lift_elsewhere() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), false)));
        let _ = state.update(Event::Silence(Silence::Hour));
        assert!(matches!(state.timed, Some(Timed { confirmed: false, .. })));
        // A read from before mako took the mode.
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), false)));
        assert!(state.timed.is_some());
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), true)));
        assert!(matches!(state.timed, Some(Timed { confirmed: true, .. })));
        // `makoctl mode -r do-not-disturb`, or mako restarting.
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), false)));
        assert!(state.timed.is_none());
    }

    #[test]
    fn a_saved_deadline_is_restored_and_checked_against_mako() {
        let mut state = State::default();
        let _ = state.update(Event::Restored(Some(i64::MAX)));
        assert!(state.timed.is_some());
        // mako came up without the mode: the deadline has nothing to end.
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), false)));
        assert!(state.timed.is_none());

        let mut state = State::default();
        let _ = state.update(Event::Restored(Some(i64::MAX)));
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), true)));
        assert!(state.timed.is_some());
        // A deadline still ahead does not expire.
        let _ = state.update(Event::Expired);
        assert!(state.timed.is_some());
        // Choosing "on" makes it open-ended.
        let _ = state.update(Event::Silence(Silence::On));
        assert!(state.timed.is_none());
    }

    #[test]
    fn a_passed_deadline_lifts_the_mode() {
        let mut state = State::default();
        let _ = state.update(Event::Restored(Some(0)));
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), true)));
        let _ = state.update(Event::Expired);
        assert!(state.timed.is_none());
    }

    #[test]
    fn folding_follows_the_app_and_resets_on_close() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(snapshot(
            vec![note(1, "a", 1), note(2, "a", 1)],
            false,
        )));
        let _ = state.update(Event::Expand("a".into()));
        assert_eq!(state.expanded, ["a"]);
        let _ = state.update(Event::Expand("a".into()));
        assert!(state.expanded.is_empty());
        let _ = state.update(Event::Expand("a".into()));
        let _ = state.update(Event::Closed);
        assert!(state.expanded.is_empty());
    }

    #[test]
    fn dismiss_all_in_the_popup_arms_first_and_closing_disarms() {
        let mut state = State::default();
        let _ = state.update(Event::ClearAll);
        assert!(state.clear.is_armed(&()));
        // A double click lands inside the settle window and clears nothing.
        let _ = state.update(Event::ClearAll);
        assert!(state.clear.is_armed(&()));
        let _ = state.update(Event::Closed);
        assert!(!state.clear.is_armed(&()));
        let _ = state.update(Event::ClearAll);
        let _ = state.update(Event::CancelClear);
        assert!(!state.clear.is_armed(&()));
        // The list emptying under it disarms too.
        let _ = state.update(Event::ClearAll);
        let _ = state.update(Event::Snapshot(Default::default()));
        assert!(!state.clear.is_armed(&()));
    }
    use cosmic::widget;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, atomic::AtomicBool};

    #[test]
    fn local_image_path_accepts_paths_and_file_uris_only() {
        assert_eq!(
            local_image_path("/tmp/capture.png"),
            Some(PathBuf::from("/tmp/capture.png"))
        );
        assert_eq!(
            local_image_path("file:///tmp/a%20capture.png"),
            Some(PathBuf::from("/tmp/a capture.png"))
        );
        assert_eq!(local_image_path("camera-photo"), None);
        assert_eq!(local_image_path("https://example.com/capture.png"), None);
    }

    #[test]
    fn cancelled_loader_skips_queued_images() {
        let image = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cover.png");
        let cancelled = AtomicBool::new(true);
        assert!(load_images(vec![image], HashMap::new(), &cancelled).is_empty());
    }

    #[tokio::test]
    async fn image_cache_decodes_a_bounded_thumbnail() {
        let image = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cover.png");
        let mut cache = ImageCache::default();
        cache
            .refresh(
                vec![image.clone()],
                Arc::new(AtomicBool::new(false)),
            )
            .await;

        let handle = cache
            .entries
            .get(&image)
            .unwrap()
            .handle
            .clone()
            .unwrap();
        let widget::image::Handle::Rgba { width, height, .. } = &handle else {
            panic!("thumbnail was not decoded to RGBA");
        };
        assert!(*width <= IMAGE_WIDTH);
        assert!(*height <= IMAGE_HEIGHT);

        cache
            .refresh(
                vec![image.clone()],
                Arc::new(AtomicBool::new(false)),
            )
            .await;
        assert_eq!(
            cache.entries.get(&image).unwrap().handle.as_ref(),
            Some(&handle)
        );
    }

    #[tokio::test]
    async fn image_cache_remembers_decode_failures() {
        let text = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let mut cache = ImageCache::default();
        cache
            .refresh(vec![text.clone()], Arc::new(AtomicBool::new(false)))
            .await;
        assert!(cache.entries.get(&text).unwrap().handle.is_none());

        cache
            .refresh(vec![text.clone()], Arc::new(AtomicBool::new(false)))
            .await;
        assert!(cache.entries.get(&text).unwrap().handle.is_none());
    }

    #[tokio::test]
    async fn closing_popup_releases_thumbnail_handles() {
        let image = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cover.png");
        let mut state = State::default();
        state
            .images
            .refresh(vec![image], Arc::new(AtomicBool::new(false)))
            .await;
        assert!(!state.images.entries.is_empty());

        let _task = state.update(Event::ImagesCleared);
        assert!(state.images.entries.is_empty());
    }
}
