//! One inline confirmation for every destructive action.
//!
//! A destructive verb (log out, reboot, dismiss every notification) takes two
//! presses of the same thing. The first *arms* it: the row turns into a red
//! confirmation block in place (see [`crate::popup::confirm`]), and nothing
//! happens. The second, on the block's own confirm chip, does it. Esc, the
//! cancel chip, closing the popup, or [`WINDOW`] going by without a second
//! press all disarm it. Nothing here ever fires an action on its own: the only
//! way to get [`Press::Confirmed`] is a press.
//!
//! The state is owned by the module whose action it guards, as a field, so the
//! module decides what an armed key means and when to drop it; this type only
//! keeps the rules the same everywhere:
//!
//! * a press that lands within [`SETTLE`] of the arming one is ignored, so a
//!   double click (or a click that bounces) cannot arm and confirm in one go -
//!   the guarantee #18 asked for, that ending the session is always deliberate;
//! * pressing a different key while one is armed re-arms on the new one,
//!   because what the user is now pointing at is the newer intent;
//! * the expiry is a single timer per arming, carrying a [`Token`], and a stale
//!   token (from an arming that was confirmed, cancelled or replaced) does
//!   nothing. No timer runs while nothing is armed.
//!
//! The key is generic so a module can guard several verbs with one confirm
//! (power's three session-ending actions) and an extension can later guard its
//! own by name, which is the same machine with `K = String`.

use std::time::Duration;

use cosmic::app::Task;
use cosmic::iced::Subscription;
use cosmic::iced::time::Instant;

use crate::bar::Message;

/// How long an armed confirmation waits for its second press. Long enough to
/// read the block and move to its chip, short enough that walking away from an
/// open popup does not leave a reboot one click from happening.
pub const WINDOW: Duration = Duration::from_secs(8);

/// Presses closer than this to the arming one are the same gesture, not a
/// decision. 400ms is above a fast double click's interval and well below the
/// time it takes to read the block and press its confirm chip.
pub const SETTLE: Duration = Duration::from_millis(400);

/// Identifies one arming, so its expiry cannot disarm a later one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token(u64);

#[derive(Debug)]
pub struct Confirm<K> {
    armed: Option<Armed<K>>,
    /// Source of [`Token`]s: bumped on every arming.
    generation: u64,
}

#[derive(Debug)]
struct Armed<K> {
    key: K,
    at: Instant,
    token: Token,
}

impl<K> Default for Confirm<K> {
    fn default() -> Self {
        Self {
            armed: None,
            generation: 0,
        }
    }
}

/// What a press did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    /// Armed (or re-armed on a new key). The caller schedules the expiry:
    /// see [`expiry`].
    Armed(Token),
    /// The second press. The confirmation is spent; do the thing.
    Confirmed,
    /// Too soon after arming to be a second decision; still armed.
    Settling,
}

impl<K: PartialEq> Confirm<K> {
    /// A press on `key`'s action or its confirm chip.
    pub fn press(&mut self, key: K) -> Press {
        self.press_at(key, Instant::now())
    }

    fn press_at(&mut self, key: K, now: Instant) -> Press {
        match &self.armed {
            Some(armed) if armed.key == key => {
                if now.saturating_duration_since(armed.at) < SETTLE {
                    return Press::Settling;
                }
                // A press after the window closed would have been disarmed by
                // the expiry already, unless the timer's message is still in
                // the queue; either way it is not a confirmation.
                if now.saturating_duration_since(armed.at) >= WINDOW {
                    return self.arm(key, now);
                }
                self.armed = None;
                Press::Confirmed
            }
            _ => self.arm(key, now),
        }
    }

    fn arm(&mut self, key: K, now: Instant) -> Press {
        self.generation = self.generation.wrapping_add(1);
        let token = Token(self.generation);
        self.armed = Some(Armed {
            key,
            at: now,
            token,
        });
        Press::Armed(token)
    }

    /// The armed key, for the view to render its row as a confirmation.
    pub fn armed(&self) -> Option<&K> {
        self.armed.as_ref().map(|armed| &armed.key)
    }

    pub fn is_armed(&self, key: &K) -> bool {
        self.armed().is_some_and(|armed| armed == key)
    }
}

impl<K> Confirm<K> {
    /// Esc, the cancel chip, the popup closing: back to nothing armed.
    pub fn cancel(&mut self) {
        self.armed = None;
    }

    /// The expiry timer for `token` went off.
    pub fn expire(&mut self, token: Token) {
        if self
            .armed
            .as_ref()
            .is_some_and(|armed| armed.token == token)
        {
            self.armed = None;
        }
    }

    /// Esc disarms, but only while something is armed: the key listener does
    /// not exist otherwise. Keys reach the bar's layer surface rather than the
    /// popup (see `popup::field`), which is why this listens app-wide.
    ///
    /// `on_escape` must be a plain function, so iced can tell this listener
    /// apart from every other module's without a closure to compare.
    pub fn escape(&self, on_escape: fn() -> Message) -> Subscription<Message> {
        self.escape_for(on_escape, |on_escape| on_escape())
    }

    /// [`Confirm::escape`] for one of several instances: `on_escape(instance)`.
    /// The instance is part of the listener's identity, so two armed
    /// extensions each keep their own.
    pub fn escape_for<T>(&self, instance: T, on_escape: fn(T) -> Message) -> Subscription<Message>
    where
        T: std::hash::Hash + Clone + Send + Sync + 'static,
    {
        if self.armed.is_none() {
            return Subscription::none();
        }
        cosmic::iced::event::listen_with(|event, status, _window| match event {
            cosmic::iced::Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed {
                key: cosmic::iced::keyboard::Key::Named(cosmic::iced::keyboard::key::Named::Escape),
                ..
            }) if status == cosmic::iced::event::Status::Ignored => Some(()),
            _ => None,
        })
        .with((instance, on_escape))
        .map(|((instance, on_escape), ())| on_escape(instance))
    }
}

/// The one-shot timer behind an arming: `message(token)` after [`WINDOW`].
pub fn expiry(token: Token, message: fn(Token) -> Message) -> Task<Message> {
    expiry_with(token, message)
}

/// [`expiry`] for a confirm that is one of several instances, whose message
/// has to carry which one (an extension's name index) along with the token.
pub fn expiry_with(
    token: Token,
    message: impl FnOnce(Token) -> Message + Send + 'static,
) -> Task<Message> {
    Task::future(async move {
        tokio::time::sleep(WINDOW).await;
        cosmic::Action::App(message(token))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    #[test]
    fn the_second_press_confirms_and_spends_the_arming() {
        let start = Instant::now();
        let mut confirm = Confirm::default();
        assert!(matches!(confirm.press_at("reboot", start), Press::Armed(_)));
        assert!(confirm.is_armed(&"reboot"));
        assert_eq!(
            confirm.press_at("reboot", after(start, 1000)),
            Press::Confirmed
        );
        assert_eq!(confirm.armed(), None);
        // Spent: the next press arms again rather than firing.
        assert!(matches!(
            confirm.press_at("reboot", after(start, 1100)),
            Press::Armed(_)
        ));
    }

    #[test]
    fn a_double_click_cannot_arm_and_confirm_at_once() {
        let start = Instant::now();
        let mut confirm = Confirm::default();
        let _ = confirm.press_at("off", start);
        assert_eq!(confirm.press_at("off", after(start, 120)), Press::Settling);
        assert!(confirm.is_armed(&"off"));
        assert_eq!(confirm.press_at("off", after(start, 450)), Press::Confirmed);
    }

    #[test]
    fn another_key_re_arms_instead_of_confirming() {
        let start = Instant::now();
        let mut confirm = Confirm::default();
        let first = confirm.press_at("reboot", start);
        let second = confirm.press_at("off", after(start, 1000));
        assert!(matches!(second, Press::Armed(_)));
        assert_ne!(first, second);
        assert!(confirm.is_armed(&"off"));
    }

    #[test]
    fn only_the_current_arming_expires() {
        let start = Instant::now();
        let mut confirm = Confirm::default();
        let Press::Armed(stale) = confirm.press_at("reboot", start) else {
            panic!("first press arms");
        };
        let _ = confirm.press_at("off", after(start, 1000));
        confirm.expire(stale);
        assert!(
            confirm.is_armed(&"off"),
            "a replaced arming's timer is inert"
        );
        let Press::Armed(current) = confirm.press_at("logout", after(start, 2000)) else {
            panic!("a new key arms");
        };
        confirm.expire(current);
        assert_eq!(confirm.armed(), None);
    }

    #[test]
    fn a_press_after_the_window_arms_again() {
        let start = Instant::now();
        let mut confirm = Confirm::default();
        let _ = confirm.press_at("off", start);
        let late = after(start, WINDOW.as_millis() as u64 + 10);
        assert!(matches!(confirm.press_at("off", late), Press::Armed(_)));
    }

    #[test]
    fn cancel_disarms() {
        let mut confirm = Confirm::default();
        let _ = confirm.press("off");
        confirm.cancel();
        assert_eq!(confirm.armed(), None);
    }
}
