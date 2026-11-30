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

use std::time::Duration;

use cosmic::Element;
use cosmic::app::Task;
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
    /// Menu order, mirroring the waybar script's list with lock first.
    const MENU: [Self; 6] = [
        Self::Lock,
        Self::LogOut,
        Self::Suspend,
        Self::Hibernate,
        Self::Reboot,
        Self::PowerOff,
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

#[derive(Debug, Clone)]
pub enum Event {
    Capabilities(Capabilities),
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
}

impl State {
    /// Capabilities are only interesting while the menu is visible, so the
    /// query runs exactly then.
    pub fn subscription(&self, open: bool) -> Subscription<Message> {
        if !open {
            return Subscription::none();
        }
        Subscription::batch([
            Subscription::run(capabilities),
            self.confirm.escape(|| event_message(Event::Cancel)),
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
                        confirm::expiry(token, |token| event_message(Event::Expire(token)))
                    }
                    Press::Settling => Task::none(),
                    Press::Confirmed => self.execute(action),
                }
            }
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
                // A call still out keeps its row: its answer lands on the
                // next opening if it is a refusal.
                if !self.pending() {
                    self.outcome = None;
                }
                Task::none()
            }
            Event::Done(_, Ok(())) => {
                self.outcome = None;
                // It happened, and it took the user away from the desktop.
                Task::done(cosmic::Action::App(Message::ClosePopupOf(ModuleId::Power)))
            }
            Event::Done(action, Err(error)) => {
                log::warn!("power: {} failed: {error}", action.label());
                self.outcome = Some((action, Outcome::Failed(error)));
                Task::none()
            }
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

    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let palette = ctx.palette;
        let pending = self.pending();
        let mut menu = popup::column();

        for action in Action::MENU {
            // The armed row is replaced in place, so the confirmation sits
            // exactly where the press that armed it was.
            if self.confirm.is_armed(&action) {
                menu = menu.push(
                    popup::confirm(
                        format!("{}?", action.label()),
                        action.verb(),
                        event_message(Event::Fire(action)),
                        event_message(Event::Cancel),
                    )
                    .glyph(action.glyph())
                    .detail(action.warning())
                    .view(ctx),
                );
                continue;
            }
            let capability = self.capability(action);
            let usable = capability.usable();
            let note: Option<Element<'_, Message>> = capability
                .note()
                .map(|note| popup::detail(note, ctx).into());
            let label = crate::theme::label(
                action.glyph(),
                action.label(),
                ctx.body(),
                // An action the system cannot do reads as dimmed, which the
                // label has to carry itself: the row's own text colour never
                // reaches it.
                cosmic::theme::Text::Color(match usable {
                    true => palette.fg(),
                    false => palette.muted(),
                }),
            );
            let outcome = self
                .outcome
                .as_ref()
                .filter(|(fired, _)| *fired == action)
                .map(|(_, outcome)| outcome.view(ctx));
            let content: Element<'_, Message> = match outcome {
                Some(outcome) => popup::lines().push(label).push(outcome).into(),
                None => label,
            };
            menu = menu.push(popup::row(
                popup::split(content, note),
                palette,
                (usable && !pending).then(|| event_message(Event::Fire(action))),
            ));
        }

        Some(Card::new().block(menu).build())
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
    fn get_session_by_pid(&self, pid: u32) -> zbus::Result<zbus::zvariant::OwnedObjectPath>;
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

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn dismissing_confirmation_returns_to_the_action_menu() {
        let mut modules = crate::modules::Modules::default();
        modules.set_popup(Some(ModuleId::Power));
        let _ = modules.power.update(Event::Fire(Action::PowerOff));
        assert!(modules.power.confirm.is_armed(&Action::PowerOff));
        modules.set_popup(None);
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
