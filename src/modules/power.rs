//! Power menu, replacing `scripts/power-menu.sh` (an fzf list in a spawned
//! kitty) with a popup of real buttons.
//!
//! Everything goes through logind on D-Bus instead of `systemctl`/`loginctl`,
//! and log out goes through niri's IPC. Choosing an available action executes
//! it directly, except session-ending actions, whose row turns into an inline
//! confirmation (see [`crate::confirm`]) that needs a second, deliberate press.
//!
//! The popup stays open while an action is in flight and shows it in the row
//! that started it: "suspending…", then either the popup closes because the
//! action happened, or the row says why it did not. Closing on success is
//! deliberate for every action here - each one takes the user away from the
//! desktop (a lock screen, a suspended or rebooting machine, a session that
//! ended), and a menu left open behind that would greet them on return.
//!
//! logind exposes no signal for `CanPowerOff`/`CanHibernate`, so capabilities
//! are queried while the popup is open (see [`State::subscription`]) and
//! refreshed on a slow timer; a machine that gains or loses swap is rare.
//!
//! A reboot or power-off also ends whatever the ML queue is running, which a
//! generic "save your work" does not cover. While one of those is armed, the
//! confirmation reads mlq's running jobs straight from its daemon (see
//! [`mlq`]) and names them, and offers to wait instead: "when the queue
//! drains" stops mlq's intake so nothing new starts, waits for the running
//! count to reach zero, then does the action. That wait outlives the popup,
//! shows in the cell, and is cancelled from the action's row. Log out only
//! ends the jobs when the user's service manager goes with the session, so it
//! names them only when logind says the user does not linger.
//!
//! Intake stays paused after a drained reboot: mlq keeps the pause across
//! restarts, and lifting it just before the reboot could start a job only for
//! the reboot to kill it. The row says so before it is chosen.

pub(crate) mod mlq;

use std::time::Duration;

use cosmic::app::Task;
use cosmic::{Element, widget};
use cosmic::iced::futures::{SinkExt, Stream};
use cosmic::iced::{Alignment, Subscription};

use crate::bar::Message;
use crate::confirm::{self, Confirm, Press, Token};
use crate::modules::{Ctx, ModuleEvent, ModuleId};
use crate::popup::{self, Card, Outcome};
use crate::theme::Island;

/// A flat system-foreground control, matching the launcher at the other edge.
pub const ISLAND: Island = Island::Flat;

/// nf-md-power. Waybar used nf-md-power-sleep (a crescent moon), which now
/// belongs to the Suspend entry inside the menu; the bar cell gets the actual
/// power symbol, because that is what the menu is.
const ICON: &str = "\u{f0425}";

/// Capability re-query interval while the popup is open.
const CAPABILITY_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Lock,
    LogOut,
    Suspend,
    Hibernate,
    Reboot,
    PowerOff,
}

impl Action {
    /// Menu order, mirroring the waybar script's list with lock first, in
    /// the three groups the card draws as blocks: leaving the session,
    /// putting the machine to sleep, and turning it off. How far an action
    /// reaches is what a menu of six otherwise identical rows hides.
    const MENU: [&[Self]; 3] = [
        &[Self::Lock, Self::LogOut],
        &[Self::Suspend, Self::Hibernate],
        &[Self::Reboot, Self::PowerOff],
    ];

    fn needs_confirmation(self) -> bool {
        matches!(self, Self::LogOut | Self::Reboot | Self::PowerOff)
    }

    fn glyph(self) -> &'static str {
        match self {
            // nf-md-lock, nf-md-logout, nf-md-sleep, nf-md-snowflake,
            // nf-md-restart, nf-md-power
            Self::Lock => "\u{f033e}",
            Self::LogOut => "\u{f0343}",
            Self::Suspend => "\u{f04b2}",
            Self::Hibernate => "\u{f0717}",
            Self::Reboot => "\u{f0709}",
            Self::PowerOff => "\u{f0425}",
        }
    }

    /// The row's line while the call is out.
    fn pending(self) -> &'static str {
        match self {
            Self::Lock => "locking…",
            Self::LogOut => "logging out…",
            Self::Suspend => "suspending…",
            Self::Hibernate => "hibernating…",
            Self::Reboot => "rebooting…",
            Self::PowerOff => "powering off…",
        }
    }

    /// What the confirm chip says: the action itself, so the second press is
    /// made on the words.
    fn verb(self) -> &'static str {
        match self {
            Self::LogOut => "log out",
            Self::Reboot => "reboot now",
            Self::PowerOff => "power off",
            Self::Lock | Self::Suspend | Self::Hibernate => self.label(),
        }
    }

    /// What confirming costs.
    fn warning(self) -> &'static str {
        match self {
            Self::LogOut => "Ends the niri session. Save your work first.",
            Self::Reboot => "Restarts the machine. Save your work first.",
            Self::PowerOff => "Shuts the machine down. Save your work first.",
            Self::Lock | Self::Suspend | Self::Hibernate => "",
        }
    }

    /// Lower case, for the middle of a sentence.
    fn noun(self) -> &'static str {
        match self {
            Self::Lock => "lock",
            Self::LogOut => "log out",
            Self::Suspend => "suspend",
            Self::Hibernate => "hibernate",
            Self::Reboot => "reboot",
            Self::PowerOff => "power off",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Lock => "Lock",
            Self::LogOut => "Log out",
            Self::Suspend => "Suspend",
            Self::Hibernate => "Hibernate",
            Self::Reboot => "Reboot",
            Self::PowerOff => "Power off",
        }
    }
}

/// logind's `Can*` answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Capability {
    /// Not asked yet: assume the action works, the way the old script did.
    #[default]
    Unknown,
    Yes,
    /// Allowed, but polkit will want authentication.
    Challenge,
    /// Refused by policy.
    No,
    /// Not available on this machine at all (no swap, no firmware support).
    NotAvailable,
}

impl Capability {
    fn parse(answer: &str) -> Self {
        match answer {
            "yes" => Self::Yes,
            "challenge" => Self::Challenge,
            "na" => Self::NotAvailable,
            _ => Self::No,
        }
    }

    fn usable(self) -> bool {
        matches!(self, Self::Unknown | Self::Yes | Self::Challenge)
    }

    /// logind refuses a non-interactive call it wants authentication for.
    fn interactive(self) -> bool {
        self == Self::Challenge
    }

    fn note(self) -> Option<&'static str> {
        match self {
            Self::NotAvailable => Some("unavailable"),
            Self::No => Some("not permitted"),
            Self::Challenge => Some("asks for password"),
            Self::Unknown | Self::Yes => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Capabilities {
    suspend: Capability,
    hibernate: Capability,
    reboot: Capability,
    power_off: Capability,
}

/// A session-ending action waiting for the ML queue to empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Drain {
    action: Action,
    /// The bar stopped mlq's intake for this, rather than finding it stopped,
    /// so cancelling should start it again.
    paused_here: bool,
}

#[derive(Debug, Clone)]
pub enum Event {
    Capabilities(Capabilities),
    /// mlq's queue, while something here needs to know; `None` while the
    /// daemon cannot be reached.
    Queue(Option<mlq::Queue>),
    /// Whether the user's service manager outlives the session, for log out.
    Lingering(bool),
    /// The armed confirmation's "when the queue drains".
    Drain(Action),
    /// mlq answered the pause a drain starts with.
    Paused(Result<(), String>),
    /// The waiting row's cancel chip.
    CancelDrain,
    /// A press on an action's row, or on its confirm chip once armed: for a
    /// session-ending action the first one arms and the second one fires.
    Fire(Action),
    /// The cancel chip, or Esc.
    Cancel,
    /// An armed confirmation's window closed.
    Expire(Token),
    /// The popup closed.
    Dismiss,
    Done(Action, Result<(), String>),
}

#[derive(Debug, Default)]
pub struct State {
    capabilities: Capabilities,
    confirm: Confirm<Action>,
    /// The last action fired and how it went, shown in its row.
    outcome: Option<(Action, Outcome)>,
    /// A drain whose action has been fired, so a failure can restart the
    /// intake it stopped.
    drained: Option<Drain>,
    /// mlq's queue as of its last push, while it is being watched.
    queue: Option<mlq::Queue>,
    /// logind's `Linger` for this user, asked when log out is armed.
    lingering: Option<bool>,
    drain: Option<Drain>,
}

impl State {
    /// Capabilities are only interesting while the menu is visible, so the
    /// query runs exactly then. mlq's queue is watched while a confirmation is
    /// armed, for its list, and while a drain waits, open or not.
    pub fn subscription(&self, open: bool) -> Subscription<Message> {
        let queue = match self.drain.is_some() || (open && self.confirm.armed().is_some()) {
            true => Subscription::run(mlq::watch).map(|queue| event_message(Event::Queue(queue))),
            false => Subscription::none(),
        };
        if !open {
            return queue;
        }
        Subscription::batch([
            Subscription::run(capabilities),
            self.confirm.escape(|| event_message(Event::Cancel)),
            queue,
        ])
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Capabilities(capabilities) => {
                self.capabilities = capabilities;
                Task::none()
            }
            // One action at a time: a second one fired over a suspend that
            // is still being decided would race it.
            Event::Fire(_) if self.pending() => Task::none(),
            Event::Fire(action) if action.needs_confirmation() => {
                match self.confirm.press(action) {
                    Press::Armed(token) => {
                        self.outcome = None;
                        let expiry =
                            confirm::expiry(token, |token| event_message(Event::Expire(token)));
                        match action == Action::LogOut && self.lingering.is_none() {
                            true => expiry.chain(Task::future(async {
                                // Unknown reads as "it would": a list that
                                // warns for nothing beats one that misses.
                                let lingering = lingering().await.unwrap_or(false);
                                cosmic::Action::App(event_message(Event::Lingering(lingering)))
                            })),
                            false => expiry,
                        }
                    }
                    Press::Settling => Task::none(),
                    // Doing it now is a newer answer than waiting for it.
                    Press::Confirmed => {
                        self.drain = None;
                        self.execute(action)
                    }
                }
            }
            Event::Drain(action) => match self.confirm.press(action) {
                Press::Armed(token) => {
                    confirm::expiry(token, |token| event_message(Event::Expire(token)))
                }
                Press::Settling => Task::none(),
                Press::Confirmed => self.start_drain(action),
            },
            Event::Queue(queue) => {
                self.queue = queue;
                match (self.drain, &self.queue) {
                    (Some(drain), Some(queue)) if queue.drained() => self.finish_drain(drain),
                    _ => Task::none(),
                }
            }
            Event::Lingering(lingering) => {
                self.lingering = Some(lingering);
                Task::none()
            }
            Event::Paused(Ok(())) => Task::none(),
            Event::Paused(Err(error)) => {
                // Without the pause the queue may never empty: the wait is
                // off, and the row says why.
                if let Some(drain) = self.drain.take() {
                    self.outcome = Some((drain.action, Outcome::Failed(error)));
                }
                Task::none()
            }
            Event::CancelDrain => match self.drain.take() {
                Some(drain) => resume_intake(drain),
                None => Task::none(),
            },
            Event::Fire(action) => {
                self.confirm.cancel();
                self.execute(action)
            }
            Event::Cancel => {
                self.confirm.cancel();
                Task::none()
            }
            Event::Expire(token) => {
                self.confirm.expire(token);
                Task::none()
            }
            Event::Dismiss => {
                self.confirm.cancel();
                // Asked again at the next arming: it is only a hint.
                self.lingering = None;
                if self.drain.is_none() {
                    self.queue = None;
                }
                // A call still out keeps its row: its answer lands on the
                // next opening if it is a refusal.
                if !self.pending() {
                    self.outcome = None;
                }
                Task::none()
            }
            Event::Done(_, Ok(())) => {
                self.outcome = None;
                self.drained = None;
                // It happened, and it took the user away from the desktop.
                Task::done(cosmic::Action::App(Message::ClosePopupOf(ModuleId::Power)))
            }
            Event::Done(action, Err(error)) => {
                log::warn!("power: {} failed: {error}", action.label());
                self.outcome = Some((action, Outcome::Failed(error)));
                // A drained action that then failed leaves the queue as it
                // found it.
                match self.drained.take() {
                    Some(drain) if drain.action == action => resume_intake(drain),
                    _ => Task::none(),
                }
            }
        }
    }

    /// The armed confirmation's "when the queue drains" was pressed.
    fn start_drain(&mut self, action: Action) -> Task<Message> {
        // A second drain over a waiting one (power off instead of reboot)
        // inherits whose pause it is.
        let paused_here = match self.drain {
            Some(waiting) => waiting.paused_here,
            None => !self.queue.as_ref().is_some_and(|queue| queue.paused),
        };
        let drain = Drain {
            action,
            paused_here,
        };
        self.outcome = None;
        // Emptied between the press and now: nothing left to wait for.
        if self.queue.as_ref().is_some_and(mlq::Queue::drained) {
            return self.finish_drain(Drain {
                paused_here: false,
                ..drain
            });
        }
        self.drain = Some(drain);
        if self.queue.as_ref().is_some_and(|queue| queue.paused) {
            return Task::none();
        }
        Task::future(async {
            let paused = mlq::set_paused(true)
                .await
                .map_err(|error| format!("could not pause mlq: {error:#}"));
            cosmic::Action::App(event_message(Event::Paused(paused)))
        })
    }

    /// The queue is empty: do what was waiting for it.
    fn finish_drain(&mut self, drain: Drain) -> Task<Message> {
        self.drain = None;
        let task = self.execute(drain.action);
        match self.outcome {
            // Refused before it was sent: nothing else will report back.
            Some((_, Outcome::Failed(_))) => task.chain(resume_intake(drain)),
            _ => {
                self.drained = Some(drain);
                task
            }
        }
    }

    /// Running jobs `action` would end, if any are known.
    fn victims(&self, action: Action) -> &[mlq::Job] {
        let ends_jobs = match action {
            Action::Reboot | Action::PowerOff => true,
            Action::LogOut => self.lingering == Some(false),
            Action::Lock | Action::Suspend | Action::Hibernate => false,
        };
        match (ends_jobs, &self.queue) {
            (true, Some(queue)) => &queue.running,
            _ => &[],
        }
    }

    fn pending(&self) -> bool {
        self.outcome
            .as_ref()
            .is_some_and(|(_, outcome)| outcome.is_pending())
    }

    fn execute(&mut self, action: Action) -> Task<Message> {
        if !self.capability(action).usable() {
            self.outcome = Some((
                action,
                Outcome::Failed(format!("{} is no longer available", action.label())),
            ));
            return Task::none();
        }
        self.outcome = Some((action, Outcome::Pending(action.pending())));
        let interactive = self.capability(action).interactive();
        Task::future(async move {
            cosmic::Action::App(event_message(Event::Done(
                action,
                fire(action, interactive)
                    .await
                    .map_err(|error| format!("{error:#}")),
            )))
        })
    }

    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        // Waiting on the queue: the cell says what will happen, so a reboot
        // an hour from now is never a surprise.
        if let Some(drain) = self.drain {
            return Some(crate::theme::label(
                ICON,
                waiting(drain.action, self.queue.as_ref()),
                ctx.font_size,
                cosmic::theme::Text::Color(ctx.palette.peach),
            ));
        }
        let failed = matches!(self.outcome, Some((_, Outcome::Failed(_))));
        let color = if failed {
            ctx.palette.red
        } else {
            ctx.palette.fg()
        };
        Some(
            crate::theme::glyph_only(ICON, ctx.font_size)
                .class(cosmic::theme::Text::Color(color))
                .align_y(Alignment::Center)
                .into(),
        )
    }

    /// Mirrors `popup`'s own test, so the bar can ask which cells are
    /// clickable without building any popup's contents.
    pub fn has_popup(&self) -> bool {
        true
    }

    /// An armed confirmation cancels on Esc (see `subscription`), so Esc does
    /// not also close the popup.
    pub fn claims(&self) -> crate::focus::Claims {
        crate::focus::Claims {
            escape: self.confirm.armed().is_some(),
            ..Default::default()
        }
    }

    /// The power menu: who and what it acts on, then the actions in their
    /// three groups, each row its glyph on a badge and its name.
    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let host = &*HOST;
        let mut about = host.name.clone();
        if let Some(up_ms) = up_ms() {
            about.push_str(" · up ");
            about.push_str(&uptime(up_ms));
        }
        let header = popup::status_header(ICON, host.user.as_str(), about, true, [], ctx);
        let card = Action::MENU
            .iter()
            .fold(Card::new().block(header), |card, group| {
                card.block(self.menu_group(group, ctx))
            });
        Some(card.build())
    }

    fn menu_group<'a>(&'a self, group: &[Action], ctx: &Ctx) -> Element<'a, Message> {
        let palette = ctx.palette;
        let pending = self.pending();
        let mut menu = popup::column().spacing(ROW_SPACING);

        for &action in group {
            // The armed row is replaced in place, so the confirmation sits
            // exactly where the press that armed it was.
            if self.confirm.is_armed(&action) {
                let confirmation = popup::confirm(
                    format!("{}?", action.label()),
                    action.verb(),
                    event_message(Event::Fire(action)),
                    event_message(Event::Cancel),
                )
                .glyph(action.glyph());
                let victims = self.victims(action);
                menu = menu.push(
                    match victims.is_empty() {
                        true => confirmation.detail(action.warning()),
                        false => confirmation
                            .body(victim_list(victims, ctx))
                            .alternative(
                                "when the queue drains",
                                event_message(Event::Drain(action)),
                            ),
                    }
                    .view(ctx),
                );
                continue;
            }
            let capability = self.capability(action);
            let usable = capability.usable();
            let note: Option<Element<'_, Message>> = capability
                .note()
                .map(|note| popup::detail(note, ctx).into());
            // An action the system cannot do reads as dimmed, which the
            // label has to carry itself: the row's own text colour never
            // reaches it.
            // Disabled, so the disabled role (`overlay0`) rather than
            // `faint`, which is held to readable contrast and in a light
            // palette is the text colour itself.
            let ink = match usable {
                true => palette.fg(),
                false => palette.overlay0,
            };
            // Powering off is the one row with no way back to the desktop,
            // so it is the one that says so before it is pressed; a row the
            // system cannot do fades badge and all.
            let tint = match (usable, action) {
                (false, _) => Some(palette.overlay0),
                (true, Action::PowerOff) => Some(palette.red),
                (true, _) => None,
            };
            let label: Element<'_, Message> = widget::Row::new()
                .push(popup::badge(action.glyph(), tint, badge_side(ctx), ctx))
                .push(
                    popup::item(action.label(), ctx).class(cosmic::theme::Text::Color(ink)),
                )
                .spacing(popup::ROW_GAP + 2.0)
                .align_y(Alignment::Center)
                .into();
            let outcome = self
                .outcome
                .as_ref()
                .filter(|(fired, _)| *fired == action)
                .map(|(_, outcome)| outcome.view(ctx));
            let draining = self.drain.filter(|drain| drain.action == action);
            let status = outcome.or_else(|| {
                draining.map(|drain| {
                    popup::detail(drain_status(drain, self.queue.as_ref()), ctx)
                        .class(cosmic::theme::Text::Color(palette.peach))
                })
            });
            let content: Element<'_, Message> = match status {
                Some(status) => popup::lines().push(label).push(status).into(),
                None => label,
            };
            // The wait is undone from the row it shows in.
            let side: Vec<Element<'_, Message>> = match draining {
                Some(_) => vec![popup::chip(
                    "cancel",
                    popup::Chip::Plain,
                    ctx,
                    Some(event_message(Event::CancelDrain)),
                )],
                None => note.into_iter().collect(),
            };
            menu = menu.push(popup::row(
                popup::split(content, side),
                palette,
                (usable && !pending).then(|| event_message(Event::Fire(action))),
            ));
        }

        menu.into()
    }

    pub fn fast_tick(&self, _open: bool) -> bool {
        false
    }

    fn capability(&self, action: Action) -> Capability {
        match action {
            Action::Suspend => self.capabilities.suspend,
            Action::Hibernate => self.capabilities.hibernate,
            Action::Reboot => self.capabilities.reboot,
            Action::PowerOff => self.capabilities.power_off,
            // logind has no capability for either, and both always work.
            Action::Lock | Action::LogOut => Capability::Unknown,
        }
    }
}

fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Power(event))
}

/// Jobs shown by name in a confirmation; the rest are counted.
const VICTIMS_SHOWN: usize = 3;

/// The confirmation's account of what the action would end: how many jobs,
/// then each by name with how long it has run, and what waiting costs.
fn victim_list<'a>(victims: &[mlq::Job], ctx: &Ctx) -> Element<'a, Message> {
    let palette = ctx.palette;
    let count = match victims.len() {
        1 => "1 mlq job is running and would be killed".to_owned(),
        count => format!("{count} mlq jobs are running and would be killed"),
    };
    let mut names: Vec<String> = victims
        .iter()
        .take(VICTIMS_SHOWN)
        .map(|job| describe(job, ctx.now_ms))
        .collect();
    if victims.len() > VICTIMS_SHOWN {
        names.push(format!("+{} more", victims.len() - VICTIMS_SHOWN));
    }
    let faint = |text: String| {
        crate::theme::text_as(text, crate::theme::Emphasis::Quiet)
            .size(ctx.small())
            .class(cosmic::theme::Text::Color(palette.faint()))
    };
    popup::lines()
        .push(
            crate::theme::text_as(count, crate::theme::Emphasis::Strong)
                .size(ctx.small())
                .class(cosmic::theme::Text::Color(palette.peach)),
        )
        .push(faint(names.join(" · ")))
        .push(faint(
            "Or wait: mlq starts nothing new, and stays paused afterwards.".to_owned(),
        ))
        .into()
}

/// `train-lm 6m of 1h`: a job and how far into its run it is.
fn describe(job: &mlq::Job, now_ms: i64) -> String {
    let mut text = popup::elide(&job.name, 28).into_owned();
    if let Some(started) = job.started_ms {
        text.push(' ');
        text.push_str(&duration(now_ms - started));
        if let Some(limit) = job.limit_ms {
            text.push_str(" of ");
            text.push_str(&duration(limit));
        }
    }
    text
}

/// Between two rows of one group: their own inset already parts them.
const ROW_SPACING: f32 = 2.0;

/// A menu row's badge: smaller than a header's, about the height of a row.
fn badge_side(ctx: &Ctx) -> f32 {
    (ctx.body() * 2.0).round()
}

/// Who the menu acts for and on: read once, since neither changes while the
/// bar runs.
struct Host {
    user: String,
    name: String,
}

static HOST: std::sync::LazyLock<Host> = std::sync::LazyLock::new(|| {
    let read = |path| std::fs::read_to_string(path).ok();
    Host {
        user: std::env::var("USER")
            .ok()
            .filter(|user| !user.is_empty())
            .unwrap_or_else(|| "session".to_owned()),
        name: read("/proc/sys/kernel/hostname")
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "this machine".to_owned()),
    }
});

/// How long the machine has been up, suspend included: `CLOCK_BOOTTIME`, a
/// vDSO read with no file behind it. Not the wall clock minus `/proc/stat`'s
/// `btime`: the kernel derives `btime` from the wall clock, so a clock step
/// after the bar read it (an NTP correction just after login) would skew the
/// uptime until the bar restarted.
fn up_ms() -> Option<i64> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid, writable timespec for the call's duration.
    let read = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) };
    (read == 0).then(|| now.tv_sec * 1000 + now.tv_nsec / 1_000_000)
}

/// `12 min`, `4 h 12 min`, `3 d 4 h`: two units at most, the larger first.
fn uptime(ms: i64) -> String {
    let minutes = ms.max(0) / 60_000;
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        (0, 0, minutes) => format!("{minutes} min"),
        (0, hours, 0) => format!("{hours} h"),
        (0, hours, minutes) => format!("{hours} h {minutes} min"),
        (days, 0, _) => format!("{days} d"),
        (days, hours, _) => format!("{days} d {hours} h"),
    }
}

/// `45s`, `6m`, `1h`, `2h05m`.
fn duration(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    match (seconds / 3600, seconds / 60 % 60) {
        (0, minutes) => format!("{minutes}m"),
        (hours, 0) => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h{minutes:02}m"),
    }
}

/// The cell while a drain waits: `reboot after 2 jobs`.
fn waiting(action: Action, queue: Option<&mlq::Queue>) -> String {
    match queue.map(|queue| queue.running.len()) {
        Some(0) => format!("{} soon", action.noun()),
        Some(1) => format!("{} after 1 job", action.noun()),
        Some(jobs) => format!("{} after {jobs} jobs", action.noun()),
        None => format!("{} waits for mlq", action.noun()),
    }
}

/// The waiting row's line: what it is waiting for, and that intake is held.
fn drain_status(drain: Drain, queue: Option<&mlq::Queue>) -> String {
    match queue {
        None => "waiting for mlqd to answer".to_owned(),
        Some(queue) => {
            let jobs = match queue.running.len() {
                0 => "the last job to exit".to_owned(),
                1 => "1 mlq job".to_owned(),
                jobs => format!("{jobs} mlq jobs"),
            };
            match (drain.paused_here, queue.paused) {
                (_, true) => format!("waits for {jobs} · intake paused"),
                (true, false) => format!("waits for {jobs} · pausing intake…"),
                (false, false) => format!("waits for {jobs}"),
            }
        }
    }
}

/// Start mlq's intake again if this drain is what stopped it.
fn resume_intake(drain: Drain) -> Task<Message> {
    if !drain.paused_here {
        return Task::none();
    }
    cosmic::iced::Task::future(async {
        if let Err(error) = mlq::set_paused(false).await {
            log::warn!("power: could not unpause mlq: {error:#}");
        }
    })
    .discard()
}

/// logind's `Linger` for this user: whether their service manager, and mlqd
/// with it, keeps running after the session ends.
async fn lingering() -> anyhow::Result<bool> {
    let connection = zbus::Connection::system().await?;
    let manager = Login1ManagerProxy::new(&connection).await?;
    let path = manager.get_user_by_pid(std::process::id()).await?;
    let user = Login1UserProxy::builder(&connection)
        .path(path)?
        .build()
        .await?;
    Ok(user.linger().await?)
}

fn capabilities() -> impl Stream<Item = Message> {
    cosmic::iced::stream::channel(1, async move |mut sender| {
        loop {
            match query_capabilities().await {
                Ok(capabilities) => {
                    if sender
                        .send(event_message(Event::Capabilities(capabilities)))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                // No logind: every entry stays optimistically enabled and a
                // click reports the real error.
                Err(error) => log::debug!("logind capabilities: {error:#}"),
            }
            tokio::time::sleep(CAPABILITY_INTERVAL).await;
        }
    })
}

async fn query_capabilities() -> anyhow::Result<Capabilities> {
    let connection = zbus::Connection::system().await?;
    let manager = Login1ManagerProxy::new(&connection).await?;
    Ok(Capabilities {
        suspend: Capability::parse(&manager.can_suspend().await?),
        hibernate: Capability::parse(&manager.can_hibernate().await?),
        reboot: Capability::parse(&manager.can_reboot().await?),
        power_off: Capability::parse(&manager.can_power_off().await?),
    })
}

async fn fire(action: Action, interactive: bool) -> anyhow::Result<()> {
    match action {
        Action::LogOut => quit_niri().await,
        Action::Lock => lock_session().await,
        Action::Suspend | Action::Hibernate | Action::Reboot | Action::PowerOff => {
            let connection = zbus::Connection::system().await?;
            let manager = Login1ManagerProxy::new(&connection).await?;
            match action {
                Action::Suspend => manager.suspend(interactive).await?,
                Action::Hibernate => manager.hibernate(interactive).await?,
                Action::Reboot => manager.reboot(interactive).await?,
                Action::PowerOff => manager.power_off(interactive).await?,
                Action::Lock | Action::LogOut => unreachable!(),
            }
            Ok(())
        }
    }
}

/// Log out immediately once its menu row is chosen, matching the other power
/// actions.
async fn quit_niri() -> anyhow::Result<()> {
    tokio::task::spawn_blocking(|| -> anyhow::Result<()> {
        let mut socket = niri_ipc::socket::Socket::connect()?;
        let reply = socket.send(niri_ipc::Request::Action(niri_ipc::Action::Quit {
            skip_confirmation: true,
        }))?;
        reply.map_err(|message| anyhow::anyhow!("niri: {message}"))?;
        Ok(())
    })
    .await?
}

/// `Manager.LockSession`, which is what `loginctl lock-session` calls: the
/// session-wide, correct way to lock.
///
/// Nothing on a bare niri session necessarily listens for that signal (a
/// screen locker is usually started from a keybind), so if logind's
/// `LockedHint` has not gone true shortly afterwards, the configured locker is
/// started as a fallback. A session with a real lock handler never reaches it,
/// so the screen is never locked twice.
async fn lock_session() -> anyhow::Result<()> {
    /// Lockers in preference order; the first one installed wins.
    const LOCKERS: [&str; 4] = ["swaylock", "hyprlock", "gtklock", "waylock"];

    let connection = zbus::Connection::system().await?;
    let manager = Login1ManagerProxy::new(&connection).await?;
    let path = manager.get_session_by_pid(std::process::id()).await?;
    let session = Login1SessionProxy::builder(&connection)
        .path(path)?
        .build()
        .await?;
    let id = session.id().await?;
    manager.lock_session(&id).await?;

    tokio::time::sleep(Duration::from_millis(1200)).await;
    if session.locked_hint().await.unwrap_or(false) {
        return Ok(());
    }
    let Some(locker) = LOCKERS.into_iter().find(|locker| which(locker).is_some()) else {
        anyhow::bail!("session locked, but no locker is listening and none is installed");
    };
    log::info!("no lock handler answered LockSession; starting {locker}");
    spawn_detached(locker, &[])
}

/// First match for `binary` in `PATH`, or `None`.
fn which(binary: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|directory| directory.join(binary))
            .find(|candidate| candidate.is_file())
    })
}

/// Start a program in its own process group with no stdio, then reap it in the
/// background so the bar never collects a zombie and never waits on a child.
fn spawn_detached(program: &str, args: &[&str]) -> anyhow::Result<()> {
    let child = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .kill_on_drop(false)
        .spawn()?;
    tokio::spawn(async move {
        let mut child = child;
        let _ = child.wait().await;
    });
    Ok(())
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1",
    gen_blocking = false
)]
trait Login1Manager {
    fn suspend(&self, interactive: bool) -> zbus::Result<()>;
    fn hibernate(&self, interactive: bool) -> zbus::Result<()>;
    fn reboot(&self, interactive: bool) -> zbus::Result<()>;
    fn power_off(&self, interactive: bool) -> zbus::Result<()>;
    fn lock_session(&self, session_id: &str) -> zbus::Result<()>;
    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, pid: u32) -> zbus::Result<zbus::zvariant::OwnedObjectPath>;
    #[zbus(name = "GetUserByPID")]
    fn get_user_by_pid(&self, pid: u32) -> zbus::Result<zbus::zvariant::OwnedObjectPath>;
    fn can_suspend(&self) -> zbus::Result<String>;
    fn can_hibernate(&self) -> zbus::Result<String>;
    fn can_reboot(&self) -> zbus::Result<String>;
    fn can_power_off(&self) -> zbus::Result<String>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1",
    gen_blocking = false
)]
trait Login1Session {
    #[zbus(property)]
    fn id(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn locked_hint(&self) -> zbus::Result<bool>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.User",
    default_service = "org.freedesktop.login1",
    gen_blocking = false
)]
trait Login1User {
    #[zbus(property)]
    fn linger(&self) -> zbus::Result<bool>;
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn dismissing_confirmation_returns_to_the_action_menu() {
        let mut modules = crate::modules::Modules::default();
        let _ = modules.set_popup(Some(ModuleId::Power.into()));
        let _ = modules.power.update(Event::Fire(Action::PowerOff));
        assert!(modules.power.confirm.is_armed(&Action::PowerOff));
        let _ = modules.set_popup(None);
        assert_eq!(modules.power.confirm.armed(), None);
    }

    #[test]
    fn session_ending_actions_require_a_separate_confirmation() {
        for action in [Action::LogOut, Action::Reboot, Action::PowerOff] {
            let mut state = State::default();
            let _ = state.update(Event::Fire(action));
            assert!(state.confirm.is_armed(&action));
            assert!(state.outcome.is_none(), "arming fires nothing");
            // A double click lands inside the settle window: still armed,
            // still nothing fired.
            let _ = state.update(Event::Fire(action));
            assert!(state.confirm.is_armed(&action));
            assert!(state.outcome.is_none());
            let _ = state.update(Event::Cancel);
            assert_eq!(state.confirm.armed(), None);
        }
        assert!(!Action::Lock.needs_confirmation());
        assert!(!Action::Suspend.needs_confirmation());
    }

    #[test]
    fn a_fired_action_is_pending_in_its_row_and_a_failure_stays_there() {
        let mut state = State::default();
        let _ = state.update(Event::Fire(Action::Suspend));
        assert!(matches!(
            state.outcome,
            Some((Action::Suspend, Outcome::Pending(_)))
        ));
        // Nothing else fires over it.
        let _ = state.update(Event::Fire(Action::Hibernate));
        assert!(matches!(state.outcome, Some((Action::Suspend, _))));
        // Closing the popup mid-call keeps it, so a refusal is still shown.
        let _ = state.update(Event::Dismiss);
        assert!(state.pending());
        let _ = state.update(Event::Done(Action::Suspend, Err("denied".into())));
        assert_eq!(
            state.outcome,
            Some((Action::Suspend, Outcome::Failed("denied".into())))
        );
        let _ = state.update(Event::Dismiss);
        assert!(state.outcome.is_none());
    }

    fn running(names: &[&str], paused: bool) -> mlq::Queue {
        mlq::Queue {
            running: names
                .iter()
                .enumerate()
                .map(|(id, name)| mlq::Job {
                    id: id as i64,
                    name: (*name).into(),
                    started_ms: Some(0),
                    limit_ms: None,
                })
                .collect(),
            paused,
            leases: names.len() as u32,
            ended: Vec::new(),
        }
    }

    #[test]
    fn reboot_and_power_off_name_the_jobs_and_log_out_only_without_linger() {
        let mut state = State {
            queue: Some(running(&["train", "eval"], false)),
            ..State::default()
        };
        assert_eq!(state.victims(Action::Reboot).len(), 2);
        assert_eq!(state.victims(Action::PowerOff).len(), 2);
        assert!(state.victims(Action::Suspend).is_empty());
        // Unknown until logind answers, and a lingering user's jobs survive.
        assert!(state.victims(Action::LogOut).is_empty());
        let _ = state.update(Event::Lingering(true));
        assert!(state.victims(Action::LogOut).is_empty());
        let _ = state.update(Event::Lingering(false));
        assert_eq!(state.victims(Action::LogOut).len(), 2);
    }

    #[test]
    fn the_drain_chip_is_a_second_press_and_obeys_the_settle_window() {
        let mut state = State {
            queue: Some(running(&["train"], false)),
            ..State::default()
        };
        let _ = state.update(Event::Fire(Action::Reboot));
        // The same double click that armed it lands on the chip: nothing.
        let _ = state.update(Event::Drain(Action::Reboot));
        assert!(state.drain.is_none());
        assert!(state.confirm.is_armed(&Action::Reboot));
    }

    #[test]
    fn a_drain_waits_for_the_queue_then_fires_once() {
        let mut state = State {
            queue: Some(running(&["train", "eval"], false)),
            ..State::default()
        };
        let _ = state.start_drain(Action::Reboot);
        assert_eq!(
            state.drain,
            Some(Drain {
                action: Action::Reboot,
                paused_here: true
            })
        );
        assert!(state.outcome.is_none(), "nothing fired yet");
        assert_eq!(waiting(Action::Reboot, state.queue.as_ref()), "reboot after 2 jobs");

        // The popup closing does not end the wait or blind it.
        let _ = state.update(Event::Dismiss);
        assert!(state.drain.is_some() && state.queue.is_some());

        let _ = state.update(Event::Queue(Some(running(&["eval"], true))));
        assert!(state.drain.is_some());
        // A daemon that went quiet is not an empty queue.
        let _ = state.update(Event::Queue(None));
        assert!(state.drain.is_some());
        // A finished job still holding its lease is not gone yet either.
        let mut exiting = running(&[], true);
        exiting.leases = 1;
        let _ = state.update(Event::Queue(Some(exiting)));
        assert!(state.drain.is_some());

        let _ = state.update(Event::Queue(Some(running(&[], true))));
        assert!(state.drain.is_none());
        assert!(matches!(
            state.outcome,
            Some((Action::Reboot, Outcome::Pending(_)))
        ));
        assert!(state.drained.is_some());
        // A refusal afterwards hands intake back and clears the record.
        let _ = state.update(Event::Done(Action::Reboot, Err("denied".into())));
        assert!(state.drained.is_none());
    }

    #[test]
    fn a_drain_over_a_paused_queue_leaves_the_pause_to_its_owner() {
        let mut state = State {
            queue: Some(running(&["train"], true)),
            ..State::default()
        };
        let _ = state.start_drain(Action::PowerOff);
        assert_eq!(state.drain.map(|drain| drain.paused_here), Some(false));
        // Switching the waiting action keeps whose pause it is.
        let mut ours = State {
            queue: Some(running(&["train"], false)),
            ..State::default()
        };
        let _ = ours.start_drain(Action::Reboot);
        ours.queue = Some(running(&["train"], true));
        let _ = ours.start_drain(Action::PowerOff);
        assert_eq!(
            ours.drain,
            Some(Drain {
                action: Action::PowerOff,
                paused_here: true
            })
        );
    }

    #[test]
    fn a_failed_pause_or_a_cancel_ends_the_wait() {
        let mut state = State {
            queue: Some(running(&["train"], false)),
            ..State::default()
        };
        let _ = state.start_drain(Action::Reboot);
        let _ = state.update(Event::Paused(Err("mlqd: nope".into())));
        assert!(state.drain.is_none());
        assert!(matches!(
            state.outcome,
            Some((Action::Reboot, Outcome::Failed(_)))
        ));

        let _ = state.start_drain(Action::Reboot);
        let _ = state.update(Event::CancelDrain);
        assert!(state.drain.is_none());
    }

    #[test]
    fn an_empty_queue_at_the_press_does_it_now() {
        let mut state = State {
            queue: Some(running(&[], false)),
            ..State::default()
        };
        let _ = state.start_drain(Action::Reboot);
        assert!(state.drain.is_none());
        assert!(matches!(
            state.outcome,
            Some((Action::Reboot, Outcome::Pending(_)))
        ));
    }

    #[test]
    fn the_menu_offers_every_action_once() {
        let listed: Vec<Action> = Action::MENU.iter().flat_map(|group| group.iter().copied()).collect();
        for action in [
            Action::Lock,
            Action::LogOut,
            Action::Suspend,
            Action::Hibernate,
            Action::Reboot,
            Action::PowerOff,
        ] {
            assert_eq!(listed.iter().filter(|&&listed| listed == action).count(), 1, "{action:?}");
        }
        assert_eq!(listed.len(), 6);
    }

    #[test]
    fn uptime_keeps_the_two_largest_units() {
        let minute = 60_000;
        assert_eq!(uptime(0), "0 min");
        assert_eq!(uptime(12 * minute), "12 min");
        assert_eq!(uptime(60 * minute), "1 h");
        assert_eq!(uptime(252 * minute), "4 h 12 min");
        assert_eq!(uptime(1440 * minute + 59 * minute), "1 d");
        assert_eq!(uptime(3 * 1440 * minute + 4 * 60 * minute + 5 * minute), "3 d 4 h");
        assert_eq!(uptime(-5), "0 min");
    }

    #[test]
    fn uptime_is_read_from_the_boot_clock() {
        let up = up_ms().expect("CLOCK_BOOTTIME is readable");
        assert!(up > 0);
        assert!(up_ms().unwrap() >= up);
    }

    #[test]
    fn durations_read_like_the_mlq_extension() {
        assert_eq!(duration(45_000), "45s");
        assert_eq!(duration(6 * 60_000), "6m");
        assert_eq!(duration(3_600_000), "1h");
        assert_eq!(duration(3_600_000 + 5 * 60_000), "1h05m");
        let job = mlq::Job {
            id: 1,
            name: "dense-axial".into(),
            started_ms: Some(0),
            limit_ms: Some(3_600_000),
        };
        assert_eq!(describe(&job, 6 * 60_000), "dense-axial 6m of 1h");
    }

    #[test]
    fn an_unusable_action_fails_in_its_row_without_a_call() {
        let mut state = State::default();
        state.capabilities.hibernate = Capability::NotAvailable;
        let _ = state.update(Event::Fire(Action::Hibernate));
        assert!(matches!(
            state.outcome,
            Some((Action::Hibernate, Outcome::Failed(_)))
        ));
    }
}
