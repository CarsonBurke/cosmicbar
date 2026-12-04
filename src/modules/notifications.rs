//! Notifications: an inbox the bar keeps, fed by mako over D-Bus.
//!
//! mako publishes `fr.emersion.Mako` on the `org.freedesktop.Notifications`
//! bus name (path `/fr/emersion/Mako`, confirmed by introspection on this
//! machine, mako 1.11). Its `Notifications` and `Modes` properties are
//! declared `emits-invalidation`, so every arrival, expiry, dismissal and mode
//! change lands as a `PropertiesChanged` with the name invalidated; the module
//! re-reads the lists on that signal and never polls.
//!
//! mako shows a notification for a few seconds and then files it in a history
//! five deep, where nothing can act on it through mako any more. So what mako
//! lists is the feed's input, not the feed: the bar keeps each notification it
//! sees until the user deals with it - opens it, dismisses it, or clears the
//! lot - whether mako still has it or not.
//!
//! - One list, newest first, with a row per thread: a sender's notifications
//!   under one summary (an agent session, a chat, "Screenshot captured") stack
//!   under the newest, so four "Needs your input" from one session are one row.
//! - Every row opens what it is about, long after mako has let go of it; see
//!   [`plan`] for how. Opening a row, like dismissing it, takes it off the list.
//! - The bell counts what arrived since the popup was last open, not what mako
//!   happens to have on screen this second.
//! - Clearing the list can be undone for as long as the popup stays open.
//!
//! mako keeps no timestamps, so the bar stamps each notification the first
//! time it sees it. One that was already there when the bar started has no
//! known arrival and shows none, rather than a time the bar made up. mako's
//! ids mean something only to the mako process that issued them, so what the
//! user dealt with is remembered per process (its unique bus name) and saved:
//! restarting the bar does not bring back what mako still keeps in its history.
//!
//! mako has no timed modes, so a timed do-not-disturb is the bar's: it owns the
//! deadline, writes it to its state file (see [`crate::persist`]) so a restart
//! keeps it, and lifts the mode when the deadline passes, at startup included.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, LazyLock, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime};

use cosmic::app::Task;
use cosmic::iced::futures::{SinkExt, Stream, StreamExt};
use cosmic::iced::{Alignment, ContentFit, Length, Padding, Subscription};
use cosmic::widget;
use cosmic::{Apply, Element};
use zbus::zvariant::Value;

use crate::bar::Message;
use crate::modules::niri::{self, AppIcon};
use crate::modules::{Ctx, ModuleEvent};
use crate::popup::{self, Card, Chip};
use crate::theme::Island;

/// waybar painted `#custom-mako` `@tray`, which is `@mantle`.
pub const ISLAND: Island = Island::Join;

/// nf-md-bell_badge: something new.
const BELL_WAITING: &str = "\u{f116b}";
/// nf-md-bell_outline: nothing new.
const BELL_IDLE: &str = "\u{f009c}";
/// nf-md-bell_off: do-not-disturb, with notifications piling up behind it.
const BELL_DND_WAITING: &str = "\u{f009b}";
/// nf-md-bell_off_outline: do-not-disturb and nothing new.
const BELL_DND_IDLE: &str = "\u{f0a91}";
/// nf-md-close: dismiss one thread.
const DISMISS: &str = "\u{f0156}";
/// Marks a thread with something the popup has not shown yet.
const UNSEEN: &str = "\u{25cf}";

/// mako's mode for "hold everything back", the one `makoctl mode -t
/// do-not-disturb` toggled.
const DND: &str = "do-not-disturb";
/// mako's always-present base mode; dropping it would break its config match.
const DEFAULT_MODE: &str = "default";
/// The action a click on the notification itself invokes, per the spec.
const DEFAULT_ACTION: &str = "default";

const SERVICE: &str = "org.freedesktop.Notifications";
const MAKO_PATH: &str = "/fr/emersion/Mako";

/// Longest summary and body rendered in the popup before elision.
const SUMMARY_LIMIT: usize = 64;
const BODY_LIMIT: usize = 160;
/// Notifications the bar keeps. Past this, the oldest go: a list this long
/// is not being read, and each entry holds its text.
const FEED_LIMIT: usize = 100;
/// Preview texture bounds. Full-resolution screenshots are decoded and
/// downsampled off the UI thread before a widget ever sees them.
const IMAGE_WIDTH: u32 = 384;
const IMAGE_HEIGHT: u32 = 180;
/// An unfolded older notification's preview: enough to tell captures apart.
const EARLIER_IMAGE_HEIGHT: f32 = 96.0;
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

/// Who sent a notification, as the popup names it and reopens it. Resolved
/// once per sender, off the UI thread, and shared by everything it sends.
#[derive(Debug)]
pub struct Source {
    /// The desktop entry the sender named, else its app name: what tells one
    /// sender's threads from another's.
    key: String,
    /// The entry's `Name=`, else the app name, else the entry id.
    name: String,
    icon: AppIcon,
    /// The desktop entry id when it can be a D-Bus name: an app that serves
    /// `org.freedesktop.Application` owns that name.
    bus: Option<String>,
    /// The installed desktop entry, to start the app from.
    entry: Option<PathBuf>,
    /// What its windows' app_ids may be: the entry id, the entry's
    /// `StartupWMClass`, the app name.
    app_ids: Vec<String>,
}

impl Source {
    fn resolve(desktop_entry: &str, app_name: &str) -> Arc<Self> {
        /// Keyed by (desktop entry, app name), as mako gives them.
        type Resolved = Mutex<HashMap<(String, String), Arc<Source>>>;
        static RESOLVED: LazyLock<Resolved> = LazyLock::new(Default::default);
        let cache = || RESOLVED.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (desktop_entry.to_owned(), app_name.to_owned());
        if let Some(source) = cache().get(&key) {
            return source.clone();
        }
        let source = Arc::new(Self::look_up(desktop_entry, app_name));
        cache().entry(key).or_insert(source).clone()
    }

    /// Blocking: reads desktop entries and icon themes.
    fn look_up(desktop_entry: &str, app_name: &str) -> Self {
        let desktop_entry = desktop_entry
            .strip_suffix(".desktop")
            .unwrap_or(desktop_entry);
        let entry = crate::desktop::find(desktop_entry);
        let read = |key| {
            entry
                .as_deref()
                .and_then(|entry| crate::desktop::value(entry, key))
        };
        let mut app_ids: Vec<String> = [Some(desktop_entry.to_owned()), read("StartupWMClass")]
            .into_iter()
            .flatten()
            .chain([app_name.to_owned()])
            .filter(|id| !id.is_empty())
            .collect();
        app_ids.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        let name = read("Name")
            .or_else(|| (!app_name.is_empty()).then(|| app_name.to_owned()))
            .unwrap_or_else(|| desktop_entry.to_owned());
        let icon = app_ids
            .iter()
            .map(|id| niri::resolve(id))
            .find(|icon| matches!(icon, AppIcon::File(_)))
            .unwrap_or_else(|| niri::resolve(&name));
        Self {
            key: match desktop_entry.is_empty() {
                true => app_name.to_owned(),
                false => desktop_entry.to_owned(),
            },
            name,
            icon,
            bus: zbus::names::WellKnownName::try_from(desktop_entry)
                .is_ok()
                .then(|| desktop_entry.to_owned()),
            entry,
            app_ids,
        }
    }
}

/// One notification, flattened out of mako's `a{sv}` into what the bar draws.
#[derive(Debug, Clone)]
pub struct Notification {
    id: u32,
    source: Arc<Source>,
    summary: String,
    /// Markup taken out: mako renders it, the popup does not.
    body: String,
    /// Local raster image supplied through mako's `app-icon` field. The path is
    /// cheap notification metadata; its thumbnail is loaded only for the popup.
    image_path: Option<PathBuf>,
    /// 0 low, 1 normal, 2 critical, per the freedesktop spec.
    urgency: u8,
    /// Action key to label, in the order mako returned them.
    actions: Vec<(String, String)>,
}

/// What mako lists, parsed off the UI thread.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// On screen now.
    waiting: Vec<Notification>,
    /// Gone from the screen, newest first, as deep as mako's `max-history`.
    history: Vec<Notification>,
    modes: Vec<String>,
    /// mako's unique bus name: whose ids these are.
    owner: String,
}

/// A notification the bar is keeping.
#[derive(Debug, Clone)]
struct Entry {
    /// The bar's own number for it, in the order it arrived. Unlike mako's
    /// id, it outlives mako.
    seq: u64,
    /// mako's id while the mako that issued it is the one running.
    mako: Option<u32>,
    /// Which thread it stacks in; see [`thread_of`].
    thread: u64,
    note: Notification,
    /// When the bar first saw it, in wall-clock milliseconds; `None` for one
    /// that was already there when the bar started.
    arrived: Option<i64>,
}

/// What `clear` took off the list, kept until the popup closes for `undo`.
#[derive(Debug)]
struct Cleared {
    entries: Vec<Entry>,
    /// Threads, as the header counts them.
    threads: usize,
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

/// The newest state-file entry asked for, by generation, and the generation
/// last written; see `State::save`.
static LATEST: Mutex<(u64, Option<Persisted>)> = Mutex::new((0, None));
static WRITTEN: Mutex<u64> = Mutex::new(0);

/// The state file's entry for this module. Every field is optional, so an
/// entry written by an older bar (a deadline alone) still reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Persisted {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dnd_until_ms: Option<i64>,
    /// The mako process `handled` belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mako: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    handled: Vec<u32>,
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
    /// A row, by the entry it was drawn from: take the user to what it is
    /// about.
    Open(u64),
    /// One of a notification's own action chips.
    Act {
        seq: u64,
        action: String,
    },
    /// Opening finished. `seqs` is the thread as it was when opened, so a
    /// notification that joined it meanwhile stays.
    Opened {
        seqs: Vec<u64>,
        result: Result<(), String>,
    },
    /// A row's dismiss chip: its whole thread goes.
    Dismiss(u64),
    /// mako's id for a notification dealt with outside the popup: clicked or
    /// dismissed on mako's own bubble, or withdrawn by its sender. One that
    /// merely expired is not this.
    Handled(u32),
    /// The bar cell's right-click, which has no popup to show anything in:
    /// what mako has on screen goes, and the list counts as read.
    DismissAll,
    /// The header's `clear`: everything off the list.
    Clear,
    /// Put back what `clear` took.
    Undo,
    /// The popup closed.
    Closed,
    /// A do-not-disturb chip.
    Silence(Silence),
    /// The state file's entry, read once at startup.
    Restored(Option<Persisted>),
    /// The timed do-not-disturb's deadline came.
    Expired,
    /// Show or fold the older notifications of a thread.
    Expand(u64),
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
    /// Newest first.
    feed: Vec<Entry>,
    /// The feed as threads: indices into it, newest thread first and newest
    /// first within each. Worked out per change, not per frame.
    threads: Vec<Vec<usize>>,
    /// The last [`Entry::seq`] handed out.
    next_seq: u64,
    /// Entries up to this seq have been on screen in the popup.
    seen: u64,
    /// mako's unique bus name: whose ids [`Entry::mako`] and `handled` are.
    owner: Option<String>,
    /// This mako's ids the user has dealt with and mako still lists, so the
    /// next snapshot does not bring them back.
    handled: Vec<u32>,
    /// What the state file held at startup, until the first snapshot says
    /// whether its mako is still the one running.
    restored: Option<Persisted>,
    /// What the state file holds now, so only a change is written.
    saved: Option<Persisted>,
    /// The bar has read mako before. Whatever the first read finds came at a
    /// time nobody recorded, and has been seen wherever it was shown.
    looked: bool,
    /// The ids mako has on screen, the only ones it can still invoke.
    live: Vec<u32>,
    cleared: Option<Cleared>,
    /// What the bell's right-click took off the screen: mako reports those
    /// as dismissed, but the user asked for the screen cleared, not the list.
    spared: Vec<u32>,
    /// Threads whose older notifications are unfolded in the popup.
    expanded: Vec<u64>,
    /// The deadline of a timed do-not-disturb.
    timed: Option<Timed>,
}

impl State {
    /// Text and counts stay on the always-live mako signal stream. A second
    /// subscription exists only while the popup is open: it loads bounded
    /// thumbnails and is dropped - canceling queued work - on close.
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
        // The deadline only needs watching while mako is actually holding
        // notifications back; a deadline already past fires at once, which is
        // how one that ran out while the bar was not running gets lifted.
        let deadline = match self.timed {
            Some(timed) if self.snapshot.as_deref().is_some_and(Snapshot::dnd) => {
                Subscription::run_with(timed.until_ms, |until| deadline(*until)).map(event_message)
            }
            _ => Subscription::none(),
        };
        Subscription::batch([live, images, deadline])
    }

    /// The previews the popup draws: each thread's newest, and every one of
    /// an unfolded thread.
    fn image_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self
            .threads
            .iter()
            .flat_map(|members| {
                let shown = match self.is_expanded(members) {
                    true => members.len(),
                    false => 1,
                };
                &members[..shown]
            })
            .filter_map(|index| self.feed[*index].note.image_path.clone())
            .collect();
        paths.sort_unstable();
        paths.dedup();
        paths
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
                self.ingest(&snapshot, now_ms());
                let paths = self.image_paths();
                self.images.entries.retain(|path, _| paths.contains(path));
                let dnd = snapshot.dnd();
                self.snapshot = Some(snapshot);
                // `handled` loses what mako no longer lists, and a stale list
                // left on disk would hide a later mako's reuse of those ids.
                let save = self.save();
                self.reconcile(dnd).chain(save)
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
            Event::Absent | Event::Disconnected => {
                if matches!(event, Event::Disconnected) {
                    self.connection = None;
                }
                // The list is the bar's and stays. What mako had on screen
                // went with it, and a mako that comes back under a new name
                // is told apart in `ingest`.
                self.snapshot = None;
                self.live.clear();
                self.images.entries.clear();
                Task::none()
            }
            Event::Open(seq) => self.open(seq, None),
            Event::Act { seq, action } => self.open(seq, Some(action)),
            Event::Opened { seqs, result } => match result {
                Ok(()) => self.remove(&seqs),
                Err(error) => {
                    log::warn!("could not open a notification: {error}");
                    self.error = Some(error);
                    Task::none()
                }
            },
            Event::Dismiss(seq) => {
                let seqs = self.thread_seqs(seq);
                self.remove(&seqs)
            }
            Event::DismissAll => {
                self.seen = self.next_seq;
                self.spared = self.live.clone();
                self.dismiss_live()
                    // Nothing is left to act on, so the list should not stay up.
                    .chain(Task::done(cosmic::Action::App(Message::ClosePopup)))
            }
            Event::Handled(id) => {
                if let Some(index) = self.spared.iter().position(|spared| *spared == id) {
                    self.spared.swap_remove(index);
                    return Task::none();
                }
                // Off mako's screen already: nothing for `remove` to dismiss.
                self.live.retain(|live| *live != id);
                match self.feed.iter().find(|entry| entry.mako == Some(id)) {
                    Some(entry) => {
                        let seq = entry.seq;
                        self.remove(&[seq])
                    }
                    // Gone before a snapshot listed it, or already off the
                    // list: either way the next snapshot must not add it.
                    None if !self.handled.contains(&id) => {
                        self.handled.push(id);
                        Task::none()
                    }
                    None => Task::none(),
                }
            }
            Event::Clear => {
                let entries = std::mem::take(&mut self.feed);
                if entries.is_empty() {
                    return Task::none();
                }
                self.handled
                    .extend(entries.iter().filter_map(|entry| entry.mako));
                let threads = std::mem::take(&mut self.threads).len();
                let cleared = self.cleared.get_or_insert(Cleared {
                    entries: Vec::new(),
                    threads: 0,
                });
                cleared.entries.extend(entries);
                cleared.threads += threads;
                self.expanded.clear();
                let dismiss = self.dismiss_live();
                dismiss.chain(self.save())
            }
            Event::Undo => {
                let Some(cleared) = self.cleared.take() else {
                    return Task::none();
                };
                self.handled
                    .retain(|id| !cleared.entries.iter().any(|entry| entry.mako == Some(*id)));
                self.feed.extend(cleared.entries);
                self.settle();
                self.save()
            }
            Event::Closed => {
                self.seen = self.next_seq;
                self.cleared = None;
                self.expanded.clear();
                Task::none()
            }
            Event::Expand(thread) => {
                match self.expanded.iter().position(|open| *open == thread) {
                    Some(index) => {
                        self.expanded.remove(index);
                    }
                    None => self.expanded.push(thread),
                }
                Task::none()
            }
            Event::Silence(silence) => {
                let until = silence.until(&jiff::Zoned::now());
                let timed = until.map(|until_ms| Timed {
                    until_ms,
                    confirmed: false,
                });
                let save = self.set_timed(timed);
                self.set_dnd(silence != Silence::Off).chain(save)
            }
            Event::Restored(saved) => {
                let saved = saved.unwrap_or_default();
                self.saved = Some(saved.clone());
                // `ingest` matches the saved ids against the mako it finds.
                if !self.looked {
                    self.restored = Some(saved.clone());
                }
                // Anything set in this run already is newer than the file.
                if self.timed.is_some() {
                    return Task::none();
                }
                self.timed = saved.dnd_until_ms.map(|until_ms| Timed {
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
        let unseen = self.unseen();
        let dnd = snapshot.dnd();

        let (glyph, color) = match (dnd, unseen) {
            // waybar's `.dnd-notification` and `.dnd-none` were both @overlay0.
            (true, 0) => (BELL_DND_IDLE, palette.overlay0),
            (true, _) => (BELL_DND_WAITING, palette.overlay0),
            (false, 0) => (BELL_IDLE, palette.muted()),
            // waybar's `.notification` was @accent; a critical notification
            // earns the critical colour instead.
            (false, _) => (
                BELL_WAITING,
                match self.unseen_critical() {
                    true => palette.red,
                    false => palette.accent(),
                },
            ),
        };

        let rest = match unseen {
            0 => String::new(),
            unseen => unseen.to_string(),
        };
        Some(crate::theme::label(
            glyph,
            rest,
            ctx.font_size,
            cosmic::theme::Text::Color(color),
        ))
    }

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

    /// Mirrors `popup`'s own test, so the bar can ask which cells are
    /// clickable without building any popup's contents.
    pub fn has_popup(&self) -> bool {
        self.snapshot.is_some()
    }

    /// Nothing in the popup takes Esc for itself: an undo waits on a chip.
    pub fn claims(&self) -> crate::focus::Claims {
        crate::focus::Claims::default()
    }

    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let snapshot = self.snapshot.as_ref()?;
        let palette = ctx.palette;
        let unseen = self.unseen();
        let dnd = snapshot.dnd();

        // The popup hangs under the bell glyph, so the header owes what the
        // bell was counting and whether mako is holding things back, with the
        // glyph the bar cell has for the same state.
        let (glyph, tint) = match (dnd, unseen) {
            (true, 0) => (BELL_DND_IDLE, palette.muted()),
            (true, _) => (BELL_DND_WAITING, palette.muted()),
            (false, 0) => (BELL_IDLE, palette.muted()),
            (false, _) if self.unseen_critical() => (BELL_WAITING, palette.red),
            (false, _) => (BELL_WAITING, palette.accent()),
        };
        let count: Cow<'_, str> = match (&self.cleared, unseen) {
            (Some(cleared), _) if self.feed.is_empty() => match cleared.threads {
                1 => "cleared 1".into(),
                threads => format!("cleared {threads}").into(),
            },
            (_, 0) => "nothing new".into(),
            (_, unseen) => format!("{unseen} new").into(),
        };
        let state = match (dnd, self.timed) {
            (true, Some(timed)) => format!("{count} · silenced until {}", clock(timed.until_ms)),
            (true, None) => format!("{count} · silenced"),
            (false, _) => count.into_owned(),
        };
        // `undo` stands where `clear` stood, so the press that cleared the
        // list can take it back without the pointer moving.
        let action = match (&self.cleared, self.feed.is_empty()) {
            (Some(_), _) => Some(("undo", Event::Undo)),
            (None, false) => Some(("clear", Event::Clear)),
            (None, true) => None,
        }
        .map(|(label, event)| popup::chip(label, Chip::Plain, ctx, Some(event_message(event))));
        let mut card = Card::new().block(popup::header(
            glyph,
            Some(tint),
            "Notifications",
            state,
            action,
            ctx,
        ));

        if !self.threads.is_empty() {
            card = card.list(crate::keyed::spaced(
                popup::ROW_GAP,
                self.threads
                    .iter()
                    .map(|members| (self.feed[members[0]].thread, self.thread(members, ctx))),
            ));
        }

        // Do not disturb is a setting, so it is drawn as one, under the list
        // it governs: its name and state on the left, a switch on the right,
        // and while it is off the two ways to turn it on for a while beside
        // the switch. The chips come and go as a group in a row of their own,
        // so the switch keeps its place in the row's children - and with it
        // the keyboard focus that just pressed it.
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

        // mako's own modes other than the two this popup manages are rare
        // enough to need saying when one is on.
        let modes = snapshot
            .modes
            .iter()
            .filter(|mode| *mode != DEFAULT_MODE && *mode != DND)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        card =
            card.maybe((!modes.is_empty()).then(|| popup::detail(format!("mode: {modes}"), ctx)));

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

    /// One thread: who sent it and when, the newest notification in full -
    /// the click target that opens it - its actions, and the older ones folded
    /// behind one line. A thread holding a critical notification sits on the
    /// same red tint an armed confirmation does.
    fn thread<'a>(&'a self, members: &[usize], ctx: &Ctx) -> Element<'a, Message> {
        let palette = ctx.palette;
        let head = &self.feed[members[0]];
        let note = &head.note;
        let critical = members
            .iter()
            .any(|index| self.feed[*index].note.urgency >= 2);
        let unseen = members
            .iter()
            .any(|index| self.feed[*index].seq > self.seen);
        let live = self.live_id(head);
        let icon_side = list_icon(ctx);
        let indent = f32::from(icon_side) + popup::ROW_GAP;

        // Sender, then the time: the line a glance starts from.
        let mut sender = widget::Row::new()
            .spacing(popup::GAP)
            .align_y(Alignment::Center);
        if unseen {
            sender = sender.push(
                widget::text(UNSEEN)
                    .size(ctx.small() * 0.75)
                    .class(cosmic::theme::Text::Color(palette.accent())),
            );
        }
        sender = sender.push(popup::one_line(popup::detail(
            note.source.name.as_str(),
            ctx,
        )));
        let when = head
            .arrived
            .map(|at| popup::detail(ago(ctx.now_ms, at), ctx).into());
        let mut text = popup::lines().push(popup::split(sender, when)).push(
            popup::item(popup::elide(&note.summary, SUMMARY_LIMIT), ctx).class(
                cosmic::theme::Text::Color(match note.urgency {
                    2 => palette.red,
                    _ => palette.fg(),
                }),
            ),
        );
        if !note.body.is_empty() {
            text = text.push(popup::detail(popup::elide(&note.body, BODY_LIMIT), ctx));
        }
        let open = openable(note, live).then(|| event_message(Event::Open(head.seq)));
        let identity = widget::Row::new()
            .push(source_icon(&note.source, icon_side))
            .push(text)
            .spacing(popup::ROW_GAP)
            .align_y(Alignment::Start);

        let mut lines = popup::lines().push(popup::split(
            popup::row(identity, palette, open.clone()),
            [popup::icon_chip(
                DISMISS,
                Chip::Remove,
                ctx,
                Some(event_message(Event::Dismiss(head.seq))),
            )],
        ));
        if let Some(image) = self.preview(note, IMAGE_HEIGHT as f32, open, palette) {
            lines = lines.push(image);
        }

        // The notification's own buttons, past the one a click on the row
        // already is. mako can invoke any of them while it has the
        // notification; after that only the app-scoped ones still reach the
        // app.
        let clicked = clicked_action(note, live);
        let chips: Vec<Element<'a, Message>> = note
            .actions
            .iter()
            .filter(|(key, _)| key != DEFAULT_ACTION && Some(key.as_str()) != clicked)
            .filter(|(key, _)| live.is_some() || app_action(&note.source, key).is_some())
            .map(|(key, label)| {
                popup::chip(
                    match label.is_empty() {
                        true => key.as_str(),
                        false => label.as_str(),
                    },
                    Chip::Plain,
                    ctx,
                    Some(event_message(Event::Act {
                        seq: head.seq,
                        action: key.clone(),
                    })),
                )
            })
            .collect();
        if !chips.is_empty() {
            lines = lines.push(under(popup::actions(chips), indent));
        }

        if members.len() > 1 {
            let expanded = self.is_expanded(members);
            if expanded {
                for index in &members[1..] {
                    lines = lines.push(under(self.earlier(&self.feed[*index], ctx), indent));
                }
            }
            let fold = match expanded {
                true => Cow::Borrowed("show fewer"),
                false => {
                    let mut text = format!("+{} earlier", members.len() - 1);
                    if let Some(at) = self.feed[members[1]].arrived {
                        text.push_str(" · ");
                        text.push_str(&ago(ctx.now_ms, at));
                    }
                    Cow::Owned(text)
                }
            };
            lines = lines.push(under(
                popup::row(
                    popup::detail(fold, ctx),
                    palette,
                    Some(event_message(Event::Expand(head.thread))),
                ),
                indent,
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

    /// An older notification of an unfolded thread: what it said and when,
    /// and its preview. The summary is the thread's, so it is not repeated.
    fn earlier<'a>(&'a self, entry: &'a Entry, ctx: &Ctx) -> Element<'a, Message> {
        let note = &entry.note;
        let text = match note.body.is_empty() {
            true => popup::elide(&note.summary, SUMMARY_LIMIT),
            false => popup::elide(&note.body, BODY_LIMIT),
        };
        let open =
            openable(note, self.live_id(entry)).then(|| event_message(Event::Open(entry.seq)));
        let line = popup::row(
            popup::split(
                popup::detail(text, ctx),
                entry
                    .arrived
                    .map(|at| popup::detail(ago(ctx.now_ms, at), ctx).into()),
            ),
            ctx.palette,
            open.clone(),
        );
        match self.preview(note, EARLIER_IMAGE_HEIGHT, open, ctx.palette) {
            Some(image) => popup::lines().push(line).push(image).into(),
            None => line,
        }
    }

    /// A notification's image, once its thumbnail is loaded: the same click
    /// target as its text.
    fn preview<'a>(
        &'a self,
        note: &Notification,
        height: f32,
        open: Option<Message>,
        palette: crate::theme::Palette,
    ) -> Option<Element<'a, Message>> {
        let handle = self.images.handle(note.image_path.as_deref()?)?;
        let image = widget::image(handle)
            .width(Length::Fill)
            .height(Length::Fixed(height))
            .content_fit(ContentFit::Contain)
            .border_radius(crate::theme::ROW_CORNERS);
        Some(popup::row(image, palette, open))
    }

    /// Arrivals since the popup was last open.
    fn unseen(&self) -> usize {
        self.feed
            .iter()
            .filter(|entry| entry.seq > self.seen)
            .count()
    }

    fn unseen_critical(&self) -> bool {
        self.feed
            .iter()
            .any(|entry| entry.seq > self.seen && entry.note.urgency >= 2)
    }

    fn is_expanded(&self, members: &[usize]) -> bool {
        members.len() > 1 && self.expanded.contains(&self.feed[members[0]].thread)
    }

    /// mako's id for `entry` while mako still has it on screen, which is the
    /// only time mako can invoke its actions.
    fn live_id(&self, entry: &Entry) -> Option<u32> {
        entry.mako.filter(|id| self.live.contains(id))
    }

    /// The seqs of the thread `seq` is in.
    fn thread_seqs(&self, seq: u64) -> Vec<u64> {
        let Some(thread) = self
            .feed
            .iter()
            .find(|entry| entry.seq == seq)
            .map(|entry| entry.thread)
        else {
            return Vec::new();
        };
        self.feed
            .iter()
            .filter(|entry| entry.thread == thread)
            .map(|entry| entry.seq)
            .collect()
    }

    /// Fold a snapshot of mako into the feed: what is new joins it, what mako
    /// rewrote in place (a notification replacing its own id) is updated, and
    /// what the user already dealt with stays out.
    fn ingest(&mut self, snapshot: &Snapshot, now: i64) {
        if self.owner.as_deref() != Some(snapshot.owner.as_str()) {
            // A mako the bar has not read before: its ids start over, so the
            // ones the feed holds now name nothing in it.
            let cleared = self
                .cleared
                .iter_mut()
                .flat_map(|cleared| &mut cleared.entries);
            for entry in self.feed.iter_mut().chain(cleared) {
                entry.mako = None;
            }
            self.handled = match self.restored.take() {
                Some(saved) if saved.mako.as_deref() == Some(snapshot.owner.as_str()) => {
                    saved.handled
                }
                _ => Vec::new(),
            };
            self.owner = Some(snapshot.owner.clone());
            self.spared.clear();
        }
        self.restored = None;
        let first_look = !std::mem::replace(&mut self.looked, true);
        self.live = snapshot.waiting.iter().map(|note| note.id).collect();
        // A close report that never came is not coming for one mako dropped.
        let listed_now = |id: &u32| {
            snapshot
                .waiting
                .iter()
                .chain(&snapshot.history)
                .any(|note| note.id == *id)
        };
        self.spared.retain(listed_now);

        // Oldest first, so the bar's numbering follows mako's.
        let mut listed: Vec<&Notification> =
            snapshot.waiting.iter().chain(&snapshot.history).collect();
        listed.sort_unstable_by_key(|note| note.id);
        listed.dedup_by_key(|note| note.id);
        self.handled
            .retain(|id| listed.binary_search_by_key(id, |note| note.id).is_ok());
        for note in listed {
            if self.handled.contains(&note.id) {
                continue;
            }
            match self
                .feed
                .iter_mut()
                .find(|entry| entry.mako == Some(note.id))
            {
                Some(entry) => {
                    entry.thread = thread_of(note);
                    entry.note = note.clone();
                }
                None => {
                    self.next_seq += 1;
                    self.feed.push(Entry {
                        seq: self.next_seq,
                        mako: Some(note.id),
                        thread: thread_of(note),
                        note: note.clone(),
                        arrived: (!first_look).then_some(now),
                    });
                }
            }
        }
        if first_look {
            self.seen = self.next_seq;
        }
        self.settle();
    }

    /// Restore the feed's order and bound, and work out its threads again.
    fn settle(&mut self) {
        self.feed
            .sort_unstable_by_key(|entry| std::cmp::Reverse(entry.seq));
        // What falls off the end is dealt with as far as the list goes; mako
        // still listing it must not bring it back at the top.
        if self.feed.len() > FEED_LIMIT {
            let dropped = self.feed.split_off(FEED_LIMIT);
            self.handled
                .extend(dropped.into_iter().filter_map(|entry| entry.mako));
        }
        self.threads = threads(&self.feed);
        let feed = &self.feed;
        self.expanded
            .retain(|thread| feed.iter().any(|entry| entry.thread == *thread));
    }

    /// Take entries off the list as dealt with: out of the feed, off the
    /// screen if mako still shows them, and kept out of the next snapshot.
    fn remove(&mut self, seqs: &[u64]) -> Task<Message> {
        let mut shown = Vec::new();
        let (live, handled) = (&self.live, &mut self.handled);
        self.feed.retain(|entry| {
            if !seqs.contains(&entry.seq) {
                return true;
            }
            if let Some(id) = entry.mako {
                handled.push(id);
                if live.contains(&id) {
                    shown.push(id);
                }
            }
            false
        });
        self.settle();
        let dismiss = shown.into_iter().map(|id| {
            self.call(move |mako| async move {
                mako.dismiss_notifications(HashMap::from([("id", Value::U32(id))]))
                    .await
            })
        });
        Task::batch(dismiss.collect::<Vec<_>>()).chain(self.save())
    }

    /// Take everything mako has on screen off it. mako files them in its
    /// history, where the feed still has them.
    fn dismiss_live(&self) -> Task<Message> {
        if self.live.is_empty() {
            return Task::none();
        }
        self.call(|mako| async move {
            mako.dismiss_notifications(HashMap::from([("all", Value::Bool(true))]))
                .await
        })
    }

    /// Run a notification's [`plan`] off the UI thread, and close the popup:
    /// whatever opens would be behind it.
    fn open(&mut self, seq: u64, action: Option<String>) -> Task<Message> {
        let Some(entry) = self.feed.iter().find(|entry| entry.seq == seq) else {
            return Task::none();
        };
        let plan = plan(&entry.note, self.live_id(entry), action.as_deref());
        // A button drawn while mako had the notification, pressed after it
        // let go: the action went with it, and the list keeps the thread.
        if action.is_some() && plan.is_empty() {
            self.error = Some("that button went when the notification expired".to_owned());
            return Task::none();
        }
        let raise = entry.note.source.app_ids.clone();
        let seqs = self.thread_seqs(seq);
        let connection = self.connection.clone();
        let run = Task::future(async move {
            let result = run(connection.as_ref(), plan, raise).await;
            cosmic::Action::App(event_message(Event::Opened { seqs, result }))
        });
        Task::batch([run, Task::done(cosmic::Action::App(Message::ClosePopup))])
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
        self.timed = timed;
        self.save()
    }

    /// Write the state file's entry when it changed.
    fn save(&mut self) -> Task<Message> {
        let persisted = Persisted {
            dnd_until_ms: self.timed.map(|timed| timed.until_ms),
            mako: match self.handled.is_empty() {
                true => None,
                false => self.owner.clone(),
            },
            handled: self.handled.clone(),
        };
        if self.saved.as_ref() == Some(&persisted) {
            return Task::none();
        }
        self.saved = Some(persisted.clone());
        let value = (persisted != Persisted::default()).then_some(persisted);
        // Writes run on the blocking pool and can finish in any order, so
        // each one writes whatever is newest when its turn comes rather than
        // the value it was spawned with: the last to finish is the latest.
        {
            let mut latest = LATEST.lock().unwrap_or_else(PoisonError::into_inner);
            latest.0 += 1;
            latest.1 = value;
        }
        cosmic::iced::Task::future(async move {
            let saved = tokio::task::spawn_blocking(move || {
                let mut written = WRITTEN.lock().unwrap_or_else(PoisonError::into_inner);
                let (newest, value) = LATEST
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                if newest <= *written {
                    return Ok(());
                }
                crate::persist::store(PERSIST_KEY, value.as_ref())?;
                *written = newest;
                Ok(())
            })
            .await;
            if let Err(error) = saved.map_err(anyhow::Error::from).and_then(|saved| saved) {
                log::warn!("could not save the notification state: {error:#}");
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
}

/// Side of a sender's icon: the height of the sender line over the summary.
fn list_icon(ctx: &Ctx) -> u16 {
    (ctx.font_size * 2.0).round() as u16
}

/// A sender's icon, or its letter tile when it has none.
fn source_icon(source: &Source, side: u16) -> Element<'_, Message> {
    match &source.icon {
        AppIcon::File(handle) => widget::icon::icon(handle.clone()).size(side).into(),
        AppIcon::Letter(letter) => niri::letter_tile(letter, side),
    }
}

/// Lines under a row's text, lined up with it rather than with the icon.
fn under<'a>(content: impl Into<Element<'a, Message>>, indent: f32) -> Element<'a, Message> {
    content
        .into()
        .apply(widget::container)
        .padding(Padding {
            left: indent,
            ..Padding::ZERO
        })
        .width(Length::Fill)
        .into()
}

/// One way of taking the user to what a notification is about.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// mako still has it on screen: ask mako to invoke the action, as a click
    /// on the notification would.
    Invoke { id: u32, action: String },
    /// An action named `app.<name>`, which the app serves itself over
    /// `org.freedesktop.Application` (the desktop-entry spec's convention, and
    /// what GNotification and the notification portal send). The app answers
    /// it whether or not mako still knows the notification.
    AppAction {
        bus: String,
        action: String,
        target: Option<String>,
    },
    /// The app's most recently used window.
    Focus(Vec<String>),
    /// The image a screenshot notification carries.
    OpenFile(PathBuf),
    /// Start the app from its desktop entry.
    Launch(PathBuf),
}

/// How to open a notification, best first; [`run`] stops at the first that
/// works. With an `action`, that action and nothing else. Without one, the
/// default action while mako can still invoke it, the app's own action after
/// that, then the app itself: its window or a fresh start, or for a sender
/// with no app, the image it sent.
fn plan(note: &Notification, live: Option<u32>, action: Option<&str>) -> Vec<Step> {
    let mut steps = Vec::new();
    let Some(action) = action else {
        if let Some(id) = live
            && note.actions.iter().any(|(key, _)| key == DEFAULT_ACTION)
        {
            steps.push(Step::Invoke {
                id,
                action: DEFAULT_ACTION.to_owned(),
            });
        }
        steps.extend(
            note.actions
                .iter()
                .find_map(|(key, _)| app_action(&note.source, key)),
        );
        if !note.source.app_ids.is_empty() {
            steps.push(Step::Focus(note.source.app_ids.clone()));
        }
        // An app's own entry before its image: chat apps put a cached avatar
        // where a screenshot tool puts its capture.
        steps.extend(note.source.entry.clone().map(Step::Launch));
        steps.extend(note.image_path.clone().map(Step::OpenFile));
        return steps;
    };
    if let Some(id) = live {
        steps.push(Step::Invoke {
            id,
            action: action.to_owned(),
        });
    }
    steps.extend(app_action(&note.source, action));
    steps
}

/// The action a click on the row runs, so its chip is not drawn twice.
fn clicked_action(note: &Notification, live: Option<u32>) -> Option<&str> {
    match plan(note, live, None).into_iter().next()? {
        Step::AppAction { .. } => note
            .actions
            .iter()
            .map(|(key, _)| key.as_str())
            .find(|key| app_action(&note.source, key).is_some()),
        _ => None,
    }
}

/// Whether a click on the row has anything to do.
fn openable(note: &Notification, live: Option<u32>) -> bool {
    (live.is_some() && note.actions.iter().any(|(key, _)| key == DEFAULT_ACTION))
        || note
            .actions
            .iter()
            .any(|(key, _)| app_action(&note.source, key).is_some())
        || !note.source.app_ids.is_empty()
        || note.image_path.is_some()
        || note.source.entry.is_some()
}

/// `app.open-notification::<id>` as the app's action and its string target.
/// A target in GVariant text form (`app.name(42)`) would need a GVariant
/// parser and is left to mako while it can still invoke it.
fn app_action(source: &Source, key: &str) -> Option<Step> {
    let bus = source.bus.clone()?;
    let rest = key.strip_prefix("app.")?;
    let (action, target) = match rest.split_once("::") {
        Some((action, target)) => (action, Some(target.to_owned())),
        None => (rest, None),
    };
    let valid = !action.is_empty()
        && action
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'));
    valid.then(|| Step::AppAction {
        bus,
        action: action.to_owned(),
        target,
    })
}

/// The object path an app serves `org.freedesktop.Application` on: its id
/// with dots as slashes and dashes as underscores.
fn object_path(bus: &str) -> String {
    format!("/{}", bus.replace('.', "/").replace('-', "_"))
}

/// Take the first step that works. An action that reached the app is
/// followed by raising the app's window: niri does not let a window take
/// focus without an activation token, which neither mako nor the bar hands
/// over, so the app alone could only mark itself urgent.
async fn run(
    connection: Option<&zbus::Connection>,
    plan: Vec<Step>,
    raise: Vec<String>,
) -> Result<(), String> {
    let mut failures = Vec::new();
    for step in plan {
        let acted = matches!(step, Step::Invoke { .. } | Step::AppAction { .. });
        match take(connection, step).await {
            Ok(true) => {
                if acted && !raise.is_empty() {
                    let _ = niri::focus_app(raise).await;
                }
                return Ok(());
            }
            Ok(false) => {}
            Err(error) => failures.push(error),
        }
    }
    // Nothing applied - the app has no window and nothing else to open - is
    // a click on a notification with nowhere to go, which reads it, as
    // clicking one does in any notification center. Only a real failure keeps
    // it on the list.
    match failures.is_empty() {
        true => Ok(()),
        false => Err(failures.join("; ")),
    }
}

/// One step: `Ok(false)` when it did not apply (no window to focus, the image
/// is gone), `Err` when it failed.
async fn take(connection: Option<&zbus::Connection>, step: Step) -> Result<bool, String> {
    let bus = || connection.ok_or_else(|| "not connected to the session bus".to_owned());
    match step {
        Step::Invoke { id, action } => {
            let mako = MakoProxy::new(bus()?)
                .await
                .map_err(|error| error.to_string())?;
            mako.invoke_action(id, &action)
                .await
                .map_err(|error| format!("mako: {error}"))?;
            Ok(true)
        }
        Step::AppAction {
            bus: name,
            action,
            target,
        } => {
            let parameter: Vec<Value<'_>> = target
                .iter()
                .map(|target| Value::from(target.as_str()))
                .collect();
            let platform: HashMap<&str, Value<'_>> = HashMap::new();
            bus()?
                .call_method(
                    Some(name.as_str()),
                    object_path(&name).as_str(),
                    Some("org.freedesktop.Application"),
                    "ActivateAction",
                    &(action.as_str(), parameter, platform),
                )
                .await
                .map_err(|error| format!("{name}: {error}"))?;
            Ok(true)
        }
        Step::Focus(app_ids) => niri::focus_app(app_ids).await,
        Step::OpenFile(path) => {
            if !path.is_file() {
                return Ok(false);
            }
            let opener = match crate::programs::installed("gio") {
                true => vec!["gio".into(), "open".into(), path.into_os_string()],
                false => vec!["xdg-open".into(), path.into_os_string()],
            };
            crate::programs::spawn_detached(&opener)
                .map(|()| true)
                .map_err(|error| format!("{error:#}"))
        }
        Step::Launch(entry) => match crate::programs::launch_entry(&entry) {
            Some(argv) => crate::programs::spawn_detached(&argv)
                .map(|()| true)
                .map_err(|error| format!("{error:#}")),
            None => Ok(false),
        },
    }
}

/// The thread a notification stacks in: its sender and summary.
fn thread_of(note: &Notification) -> u64 {
    // Fixed seeds: a thread keeps its id from one snapshot to the next.
    std::hash::BuildHasherDefault::<std::hash::DefaultHasher>::default()
        .hash_one((note.source.key.as_str(), note.summary.as_str()))
}

/// The feed as threads: indices into it, newest thread first and newest first
/// within each, for a feed that is itself newest first.
fn threads(feed: &[Entry]) -> Vec<Vec<usize>> {
    let mut threads: Vec<Vec<usize>> = Vec::new();
    for (index, entry) in feed.iter().enumerate() {
        match threads
            .iter_mut()
            .find(|members| feed[members[0]].thread == entry.thread)
        {
            Some(members) => members.push(index),
            None => threads.push(vec![index]),
        }
    }
    threads
}

/// A body as text: mako renders the spec's markup subset (`<b>`, `<i>`,
/// `<a href>`), and the popup would otherwise show the tags.
fn plain(body: &str) -> String {
    if !body.contains(['<', '&']) {
        return body.to_owned();
    }
    let mut text = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(start) = rest.find('<') {
        text.push_str(&rest[..start]);
        match rest[start..].find('>') {
            Some(end) => rest = &rest[start + end + 1..],
            None => {
                text.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    text.push_str(rest);
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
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
    fn list_notifications(&self) -> zbus::Result<Vec<HashMap<String, zbus::zvariant::OwnedValue>>>;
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
        // What an earlier run saved: a timed do-not-disturb, and what the
        // user dealt with. Read before mako's first snapshot is, so one that
        // ran out meanwhile is lifted as soon as the bar sees the mode, and
        // nothing already dealt with is shown again.
        let restored =
            tokio::task::spawn_blocking(|| crate::persist::load::<Persisted>(PERSIST_KEY))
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
    // The spec's own signals say why a notification left the screen, which
    // the lists cannot: expired, or dealt with on mako's bubble.
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(SERVICE)?
        .interface("org.freedesktop.Notifications")?
        .path("/org/freedesktop/Notifications")?
        .build();
    let mut closed = zbus::MessageStream::for_match_rule(rule, &connection, None).await?;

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
            message = closed.next() => {
                let Some(message) = message else {
                    return Ok(());
                };
                let Ok(message) = message else {
                    continue;
                };
                if let Some(id) = dealt_with(&message)
                    && sender.send(Event::Handled(id)).await.is_err()
                {
                    return Ok(());
                }
                // The lists change too, and say so themselves.
                continue;
            }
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

/// The notification a `NotificationClosed` or `ActionInvoked` says the user
/// or its sender dealt with. Reason 1 is expiry, which leaves it on the list.
fn dealt_with(message: &zbus::Message) -> Option<u32> {
    let header = message.header();
    match header.member()?.as_str() {
        "NotificationClosed" => {
            let (id, reason): (u32, u32) = message.body().deserialize().ok()?;
            (reason != 1).then_some(id)
        }
        "ActionInvoked" => message
            .body()
            .deserialize::<(u32, String)>()
            .ok()
            .map(|(id, _)| id),
        _ => None,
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
    // The owner first, and the lists from that owner alone: a mako that
    // restarts midway fails this read rather than lending the old one's ids
    // to the new one's name.
    let dbus = zbus::fdo::DBusProxy::new(connection).await?;
    let unique = dbus
        .get_name_owner(zbus::names::BusName::try_from(SERVICE)?)
        .await?;
    let mako = MakoProxy::builder(connection)
        .destination(unique.clone())?
        .build()
        .await?;
    let waiting = mako.list_notifications().await?;
    let history = mako.list_history().await?;
    let modes = mako.list_modes().await?;
    // A unique name is unique to one bus, and a new login's bus hands the
    // same ones out again; the bus's own id tells the two apart.
    let owner = format!("{}/{unique}", dbus.get_id().await?);
    // Senders are looked up in desktop entries and icon themes on disk.
    let (waiting, history) = tokio::task::spawn_blocking(move || {
        (
            waiting.iter().map(parse).collect(),
            history.iter().map(parse).collect(),
        )
    })
    .await?;
    Ok(Snapshot {
        waiting,
        history,
        modes,
        owner,
    })
}

type Props = HashMap<String, zbus::zvariant::OwnedValue>;

/// Turn one `a{sv}` entry into a notification. Every field is optional as far
/// as this code is concerned: a missing or oddly typed key costs its own value
/// and nothing else. Blocking, for the sender's lookup.
fn parse(props: &Props) -> Notification {
    Notification {
        id: props
            .get("id")
            .and_then(|value| value.downcast_ref::<u32>().ok())
            .unwrap_or_default(),
        source: Source::resolve(&string(props, "desktop-entry"), &string(props, "app-name")),
        summary: string(props, "summary"),
        body: plain(&string(props, "body")),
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
        AppIcon, Event, HOUR_MS, IMAGE_HEIGHT, IMAGE_WIDTH, ImageCache, Notification, Persisted,
        Silence, Snapshot, Source, State, Step, Timed, ago, app_action, load_images,
        local_image_path, modes_with_dnd, object_path, plain, plan,
    };

    use cosmic::widget;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, atomic::AtomicBool};

    const MAKO: &str = "bus/:1.7";

    fn source(key: &str) -> Arc<Source> {
        Arc::new(Source {
            key: key.into(),
            name: key.into(),
            icon: AppIcon::Letter("?".into()),
            bus: None,
            entry: None,
            app_ids: Vec::new(),
        })
    }

    fn note(id: u32, app: &str, summary: &str) -> Notification {
        Notification {
            id,
            source: source(app),
            summary: summary.into(),
            body: String::new(),
            image_path: None,
            urgency: 1,
            actions: Vec::new(),
        }
    }

    fn mako(waiting: Vec<Notification>, history: Vec<Notification>) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            waiting,
            history,
            modes: vec!["default".into()],
            owner: MAKO.into(),
        })
    }

    fn snapshot(waiting: Vec<Notification>, dnd: bool) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            modes: match dnd {
                true => vec!["default".into(), "do-not-disturb".into()],
                false => vec!["default".into()],
            },
            ..(*mako(waiting, Vec::new())).clone()
        })
    }

    /// The feed as (mako id, summary) per thread, newest first.
    fn listed(state: &State) -> Vec<Vec<u32>> {
        state
            .threads
            .iter()
            .map(|members| {
                members
                    .iter()
                    .map(|index| state.feed[*index].note.id)
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_sender_and_summary_stack_into_one_thread_newest_first() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(mako(Vec::new(), Vec::new())));
        let _ = state.update(Event::Snapshot(mako(
            vec![note(5, "cagents", "Antigravity · redact")],
            vec![
                note(4, "niri", "Screenshot captured"),
                note(3, "cagents", "Antigravity · redact"),
                note(2, "cagents", "Claude Code · redact"),
                note(1, "cagents", "Antigravity · redact"),
            ],
        )));
        assert_eq!(listed(&state), [vec![5, 3, 1], vec![4], vec![2]]);
        assert_eq!(state.unseen(), 5);
    }

    #[test]
    fn what_was_there_first_is_unstamped_and_seen_and_later_arrivals_are_not() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(mako(Vec::new(), vec![note(1, "a", "x")])));
        assert_eq!(state.feed[0].arrived, None, "no made-up time");
        assert_eq!(state.unseen(), 0);

        let _ = state.update(Event::Snapshot(mako(
            vec![note(2, "a", "y")],
            vec![note(1, "a", "x")],
        )));
        assert!(state.feed[0].arrived.is_some());
        assert_eq!(state.unseen(), 1);
        let stamped = state.feed[0].arrived;

        // Expired into history: still the same entry, stamp and all.
        let _ = state.update(Event::Snapshot(mako(
            Vec::new(),
            vec![note(2, "a", "y"), note(1, "a", "x")],
        )));
        assert_eq!(state.feed.len(), 2);
        assert_eq!(state.feed[0].arrived, stamped);
        assert!(state.live.is_empty());

        let _ = state.update(Event::Closed);
        assert_eq!(state.unseen(), 0);
    }

    #[test]
    fn the_feed_keeps_what_mako_forgot_and_follows_a_rewrite() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(mako(Vec::new(), Vec::new())));
        let _ = state.update(Event::Snapshot(mako(vec![note(1, "a", "x")], Vec::new())));
        // Pushed out of mako's history by newer ones.
        let _ = state.update(Event::Snapshot(mako(Vec::new(), vec![note(2, "b", "y")])));
        assert_eq!(listed(&state), [vec![2], vec![1]]);
        // A notification replacing itself keeps its id and its place.
        let mut rewritten = note(2, "b", "y");
        rewritten.body = "progress 80%".into();
        let _ = state.update(Event::Snapshot(mako(vec![rewritten], Vec::new())));
        assert_eq!(state.feed.len(), 2);
        assert_eq!(state.feed[0].note.body, "progress 80%");
    }

    #[test]
    fn dismissing_takes_the_whole_thread_and_keeps_it_out() {
        let mut state = State::default();
        let history = vec![note(3, "a", "x"), note(2, "b", "y"), note(1, "a", "x")];
        let _ = state.update(Event::Snapshot(mako(Vec::new(), history.clone())));
        let seq = state.feed[0].seq;
        let _ = state.update(Event::Dismiss(seq));
        assert_eq!(listed(&state), [vec![2]]);
        assert_eq!(state.handled, [3, 1]);

        // mako still lists them; the feed does not take them back.
        let _ = state.update(Event::Snapshot(mako(Vec::new(), history)));
        assert_eq!(listed(&state), [vec![2]]);
        // Once mako lets go of them, there is nothing left to keep out.
        let _ = state.update(Event::Snapshot(mako(Vec::new(), vec![note(2, "b", "y")])));
        assert!(state.handled.is_empty());
    }

    #[test]
    fn clearing_can_be_undone_until_the_popup_closes() {
        let mut state = State::default();
        let history = vec![note(2, "b", "y"), note(1, "a", "x")];
        let _ = state.update(Event::Snapshot(mako(Vec::new(), history.clone())));
        let _ = state.update(Event::Clear);
        assert!(state.feed.is_empty());
        assert_eq!(
            state.cleared.as_ref().map(|cleared| cleared.threads),
            Some(2)
        );
        let _ = state.update(Event::Snapshot(mako(Vec::new(), history.clone())));
        assert!(state.feed.is_empty(), "cleared stays cleared");

        let _ = state.update(Event::Undo);
        assert_eq!(listed(&state), [vec![2], vec![1]]);
        assert!(state.handled.is_empty());
        let _ = state.update(Event::Snapshot(mako(Vec::new(), history)));
        assert_eq!(state.feed.len(), 2, "undone entries are not duplicated");

        let _ = state.update(Event::Clear);
        let _ = state.update(Event::Closed);
        let _ = state.update(Event::Undo);
        assert!(state.feed.is_empty());
    }

    #[test]
    fn a_new_mako_starts_its_ids_over_without_losing_the_feed() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(mako(
            Vec::new(),
            vec![note(1, "a", "x"), note(2, "b", "y")],
        )));
        let seq = state.feed[0].seq;
        let _ = state.update(Event::Dismiss(seq));
        assert_eq!(state.handled, [2]);

        let _ = state.update(Event::Absent);
        assert!(state.view_hidden());
        let restarted = Arc::new(Snapshot {
            owner: "bus/:1.99".into(),
            ..(*mako(vec![note(2, "c", "z")], Vec::new())).clone()
        });
        let _ = state.update(Event::Snapshot(restarted));
        // The new mako's 2 is not the old one's dismissed 2.
        assert!(state.handled.is_empty());
        assert_eq!(listed(&state), [vec![2], vec![1]]);
        assert_eq!(
            state.feed[1].mako, None,
            "the old mako's id names nothing now"
        );
    }

    #[test]
    fn what_was_dealt_with_stays_dealt_with_across_a_bar_restart() {
        let saved = Persisted {
            dnd_until_ms: None,
            mako: Some(MAKO.into()),
            handled: vec![1],
        };
        let history = vec![note(2, "b", "y"), note(1, "a", "x")];

        let mut state = State::default();
        let _ = state.update(Event::Restored(Some(saved.clone())));
        let _ = state.update(Event::Snapshot(mako(Vec::new(), history.clone())));
        assert_eq!(listed(&state), [vec![2]]);

        // A different mako: the saved ids were someone else's.
        let mut state = State::default();
        let _ = state.update(Event::Restored(Some(Persisted {
            mako: Some("bus/:1.2".into()),
            ..saved
        })));
        let _ = state.update(Event::Snapshot(mako(Vec::new(), history)));
        assert_eq!(listed(&state), [vec![2], vec![1]]);
    }

    #[test]
    fn what_mako_reports_dealt_with_leaves_the_list_but_the_bells_right_click_does_not() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(mako(Vec::new(), Vec::new())));
        let _ = state.update(Event::Snapshot(mako(
            vec![note(2, "a", "x"), note(1, "b", "y")],
            Vec::new(),
        )));
        // Clicked on mako's own bubble.
        let _ = state.update(Event::Handled(2));
        assert_eq!(listed(&state), [vec![1]]);
        // Withdrawn before any snapshot listed it.
        let _ = state.update(Event::Handled(3));
        let _ = state.update(Event::Snapshot(mako(
            vec![note(3, "c", "z")],
            vec![note(1, "b", "y")],
        )));
        assert_eq!(listed(&state), [vec![1]]);

        // The bell's right-click clears the screen, and mako calls that a
        // dismissal; the list keeps it, read.
        let _ = state.update(Event::Snapshot(mako(
            vec![note(4, "d", "w")],
            vec![note(1, "b", "y")],
        )));
        let _ = state.update(Event::DismissAll);
        let _ = state.update(Event::Handled(4));
        assert_eq!(listed(&state), [vec![4], vec![1]]);
        assert_eq!(state.unseen(), 0);
    }

    #[test]
    fn what_falls_off_the_end_stays_off() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(mako(Vec::new(), Vec::new())));
        let many: Vec<Notification> = (1..=super::FEED_LIMIT as u32 + 3)
            .map(|id| note(id, "a", &id.to_string()))
            .collect();
        let _ = state.update(Event::Snapshot(mako(many.clone(), Vec::new())));
        assert_eq!(state.feed.len(), super::FEED_LIMIT);
        let mut dropped = state.handled.clone();
        dropped.sort_unstable();
        assert_eq!(dropped, [1, 2, 3]);
        let newest = state.feed[0].seq;
        let _ = state.update(Event::Snapshot(mako(many, Vec::new())));
        assert_eq!(state.feed[0].seq, newest, "nothing came back at the top");
    }

    #[test]
    fn a_button_pressed_after_its_notification_expired_says_so() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(mako(Vec::new(), vec![note(1, "a", "x")])));
        let seq = state.feed[0].seq;
        let _ = state.update(Event::Act {
            seq,
            action: "reply".into(),
        });
        assert!(state.error.is_some());
        assert_eq!(state.feed.len(), 1);
    }

    #[test]
    fn undo_across_a_mako_restart_does_not_lend_old_ids_to_new_notifications() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(mako(Vec::new(), vec![note(1, "a", "x")])));
        let _ = state.update(Event::Clear);
        let restarted = Arc::new(Snapshot {
            owner: "bus/:1.99".into(),
            ..(*mako(vec![note(1, "b", "new")], Vec::new())).clone()
        });
        let _ = state.update(Event::Snapshot(restarted.clone()));
        let _ = state.update(Event::Undo);
        let _ = state.update(Event::Snapshot(restarted));
        assert_eq!(state.feed.len(), 2);
        assert!(
            state
                .feed
                .iter()
                .any(|entry| entry.note.summary == "x" && entry.mako.is_none())
        );
    }

    #[test]
    fn an_older_state_file_still_reads() {
        let old: Persisted = toml::from_str("dnd_until_ms = 5").unwrap();
        assert_eq!(old.dnd_until_ms, Some(5));
        assert!(old.handled.is_empty());
    }

    fn cagents(actions: &[(&str, &str)]) -> Notification {
        Notification {
            source: Arc::new(Source {
                bus: Some("dev.cagents.Cagents".into()),
                entry: Some("/apps/dev.cagents.Cagents.desktop".into()),
                app_ids: vec!["dev.cagents.Cagents".into()],
                ..Arc::try_unwrap(source("dev.cagents.Cagents")).unwrap()
            }),
            actions: actions
                .iter()
                .map(|(key, label)| ((*key).into(), (*label).into()))
                .collect(),
            ..note(7, "", "Claude Code · redact")
        }
    }

    #[test]
    fn opening_prefers_mako_then_the_app_then_its_window() {
        let shot = note;
        let open = ("app.open-notification::0a05", "Open conversation");
        let note = cagents(&[open, ("default", "")]);
        let app = Step::AppAction {
            bus: "dev.cagents.Cagents".into(),
            action: "open-notification".into(),
            target: Some("0a05".into()),
        };
        let focus = Step::Focus(vec!["dev.cagents.Cagents".into()]);
        let launch = Step::Launch("/apps/dev.cagents.Cagents.desktop".into());
        assert_eq!(
            plan(&note, Some(7), None),
            [
                Step::Invoke {
                    id: 7,
                    action: "default".into()
                },
                app.clone(),
                focus.clone(),
                launch.clone()
            ]
        );
        // Gone from mako's screen: the app still answers its own action.
        assert_eq!(plan(&note, None, None), [app.clone(), focus, launch]);
        // A chip runs its own action and nothing else.
        assert_eq!(plan(&note, None, Some(open.0)), [app]);
        assert!(plan(&note, None, Some("reply")).is_empty());
        // A screenshot with no app behind it opens the capture.
        let capture = Notification {
            image_path: Some("/tmp/shot.png".into()),
            ..shot(1, "niri", "Screenshot captured")
        };
        assert_eq!(
            plan(&capture, None, None),
            [Step::OpenFile("/tmp/shot.png".into())]
        );
    }

    #[test]
    fn app_actions_are_parsed_the_portal_way() {
        let note = cagents(&[]);
        assert_eq!(
            app_action(&note.source, "app.quit"),
            Some(Step::AppAction {
                bus: "dev.cagents.Cagents".into(),
                action: "quit".into(),
                target: None,
            })
        );
        assert_eq!(app_action(&note.source, "default"), None);
        assert_eq!(
            app_action(&note.source, "app.count(42)"),
            None,
            "GVariant text"
        );
        assert_eq!(app_action(&source("x"), "app.quit"), None, "no bus name");
        assert_eq!(
            object_path("org.gnome.Nautilus-Dev"),
            "/org/gnome/Nautilus_Dev"
        );
    }

    #[test]
    fn markup_is_taken_out_of_bodies() {
        assert_eq!(plain("plain & simple"), "plain & simple");
        assert_eq!(
            plain("<b>Build</b> failed in <a href=\"x\">ci</a> &amp; &lt;3"),
            "Build failed in ci & <3"
        );
        assert_eq!(plain("a < b"), "a < b");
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
        assert_eq!(
            modes_with_dnd(&modes, true),
            ["default", "work", "do-not-disturb"]
        );
        let on = modes_with_dnd(&modes, true);
        assert_eq!(modes_with_dnd(&on, false), ["default", "work"]);
        assert_eq!(modes_with_dnd(&[], false), ["default"]);
    }

    #[test]
    fn a_timed_silence_survives_a_stale_read_but_not_a_lift_elsewhere() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), false)));
        let _ = state.update(Event::Silence(Silence::Hour));
        assert!(matches!(
            state.timed,
            Some(Timed {
                confirmed: false,
                ..
            })
        ));
        // A read from before mako took the mode.
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), false)));
        assert!(state.timed.is_some());
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), true)));
        assert!(matches!(
            state.timed,
            Some(Timed {
                confirmed: true,
                ..
            })
        ));
        // `makoctl mode -r do-not-disturb`, or mako restarting.
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), false)));
        assert!(state.timed.is_none());
    }

    fn deadline(until: i64) -> Option<Persisted> {
        Some(Persisted {
            dnd_until_ms: Some(until),
            ..Default::default()
        })
    }

    #[test]
    fn a_saved_deadline_is_restored_and_checked_against_mako() {
        let mut state = State::default();
        let _ = state.update(Event::Restored(deadline(i64::MAX)));
        assert!(state.timed.is_some());
        // mako came up without the mode: the deadline has nothing to end.
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), false)));
        assert!(state.timed.is_none());

        let mut state = State::default();
        let _ = state.update(Event::Restored(deadline(i64::MAX)));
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
        let _ = state.update(Event::Restored(deadline(0)));
        let _ = state.update(Event::Snapshot(snapshot(Vec::new(), true)));
        let _ = state.update(Event::Expired);
        assert!(state.timed.is_none());
    }

    #[test]
    fn folding_follows_the_thread_and_resets_on_close() {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(snapshot(
            vec![note(1, "a", "x"), note(2, "a", "x")],
            false,
        )));
        let thread = state.feed[0].thread;
        let _ = state.update(Event::Expand(thread));
        assert_eq!(state.expanded, [thread]);
        let _ = state.update(Event::Expand(thread));
        assert!(state.expanded.is_empty());
        let _ = state.update(Event::Expand(thread));
        let _ = state.update(Event::Closed);
        assert!(state.expanded.is_empty());
    }

    impl State {
        fn view_hidden(&self) -> bool {
            !self.has_popup()
        }
    }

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
            .refresh(vec![image.clone()], Arc::new(AtomicBool::new(false)))
            .await;

        let handle = cache.entries.get(&image).unwrap().handle.clone().unwrap();
        let widget::image::Handle::Rgba { width, height, .. } = &handle else {
            panic!("thumbnail was not decoded to RGBA");
        };
        assert!(*width <= IMAGE_WIDTH);
        assert!(*height <= IMAGE_HEIGHT);

        cache
            .refresh(vec![image.clone()], Arc::new(AtomicBool::new(false)))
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
