//! NetworkManager module: the primary connection, its addresses, the known
//! profiles and the live wifi scan.
//!
//! Push driven end to end. One system-bus connection subscribes to
//! `PropertiesChanged` from NetworkManager — the manager itself
//! (`PrimaryConnection`, `State`, `Connectivity`, `WirelessEnabled`), the
//! active connections, the devices (`Device`, `Device.Wired`,
//! `Device.Wireless`), the access points and the IP configs — plus the
//! `Settings` and `Device.Wireless` object signals, and re-reads only what a
//! signal invalidated. Access-point strength updates are patched in place
//! instead of triggering a re-read, and bursts are coalesced, so a wifi scan
//! costs a handful of D-Bus round trips rather than one per signal.
//!
//! The popup's own content — the saved profiles and the list of neighbouring
//! access points — is read only while that popup is on screen: `open` is part
//! of the subscription's identity, so the session restarts with those reads,
//! and with the signals that only touch them, switched on and off. While the
//! popup is shut a snapshot that would draw the identical bar cell is dropped
//! rather than sent, so a neighbour's wifi scan costs the bar nothing.
//!
//! The one polled source is `/sys/class/net/<iface>/statistics/{rx,tx}_bytes`:
//! the kernel has no push interface for byte counters. It is sampled once a
//! second, and only while this module's popup is on screen, because the
//! sampler lives in a subscription that only exists then.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use cosmic::Element;
use cosmic::app::Task;
use cosmic::iced::futures::{SinkExt, Stream, StreamExt, channel::mpsc::Sender};
use cosmic::iced::Subscription;
use cosmic::widget;
use zbus::message::{Message as BusMessage, Type as MessageType};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream, Proxy};

use crate::bar::Message;
use crate::history::{History, Step};
use crate::modules::{Ctx, ModuleEvent};
use crate::plot::{self, Plot};
use crate::popup::{self, Card, Chip, Outcome};
use crate::theme::{Island, Palette};

/// waybar drew `#network` on the `@tray` (mantle) background.
pub const ISLAND: Island = Island::Start;

const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
const IF_MANAGER: &str = "org.freedesktop.NetworkManager";
const IF_SETTINGS: &str = "org.freedesktop.NetworkManager.Settings";
const IF_PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const IF_ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
/// Prefix shared by `Device`, `Device.Wired`, `Device.Wireless` and friends.
const IF_DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const IF_WIRED: &str = "org.freedesktop.NetworkManager.Device.Wired";
const IF_WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const IF_AP: &str = "org.freedesktop.NetworkManager.AccessPoint";
const IF_IP4: &str = "org.freedesktop.NetworkManager.IP4Config";
const IF_PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const DBUS: &str = "org.freedesktop.DBus";

/// NMActiveConnectionState.
const ACTIVE_ACTIVATING: u32 = 1;
const ACTIVE_ACTIVATED: u32 = 2;
const ACTIVE_DEACTIVATING: u32 = 3;
const ACTIVE_DEACTIVATED: u32 = 4;
/// What a row says once its join or its disconnect worked. The second also
/// tells a disconnect in flight apart from a join.
const CONNECTED: &str = "connected";
const DISCONNECTED: &str = "disconnected";
/// How long a join may stay "connecting…" in its row before the row gives up
/// on it. NetworkManager's own timeouts (association, DHCP) are well inside
/// this, so reaching it means the answer got lost, not that NM is still busy.
const ACTIVATION_LIMIT: Duration = Duration::from_secs(90);
/// NMConnectivityState. `UNKNOWN` is what a machine with the connectivity
/// check disabled reports, so it must not be read as "no internet".
const CONNECTIVITY_UNKNOWN: u32 = 0;
const CONNECTIVITY_FULL: u32 = 4;
/// NMDeviceType.
const DEVICE_ETHERNET: u32 = 1;
const DEVICE_WIFI: u32 = 2;
/// NMDeviceState: an ethernet device sits here while no cable is plugged in.
const DEVICE_UNAVAILABLE: u32 = 20;
/// NMActivationStateFlags: the connection was brought up by something other
/// than NetworkManager (tailscaled's tun, a docker bridge), which only
/// mirrors it. Taking it down from here would fight its real owner.
const ACTIVATION_EXTERNAL: u32 = 0x80;
/// NMState: NM_STATE_CONNECTING.
const STATE_CONNECTING: u32 = 40;

/// Glyphs, all verified against the CommitMono Nerd Font cmap. The first seven
/// are exactly the ones `~/.config/waybar/modules/network.jsonc` used.
const ICON_ETHERNET: &str = "\u{f0200}";
const ICON_WIFI: [&str; 4] = ["\u{f091f}", "\u{f0922}", "\u{f0925}", "\u{f0928}"];
const ICON_WIFI_OFF: &str = "\u{f092e}";
const ICON_WIFI_DOWN: &str = "\u{f092f}";
/// md-wifi_strength_alert_outline: associated, but no route out.
const ICON_NO_INTERNET: &str = "\u{f092b}";
/// md-lan_disconnect, for a machine with no wifi at all.
const ICON_LAN_DOWN: &str = "\u{f0319}";
/// md-lan, for tunnels and anything that is neither wifi nor wired.
const ICON_OTHER: &str = "\u{f0317}";
const ICON_LOCK: &str = "\u{f033e}";
const ICON_DOWN: &str = "\u{f01da}";
const ICON_UP: &str = "\u{f0552}";
const ICON_SCAN: &str = "\u{f0450}";
/// md-shield_lock: a tunnel, whatever carries it.
const ICON_TUNNEL: &str = "\u{f099d}";
/// md-check: on this network, though not the one the hero shows.
const ICON_CHECK: &str = "\u{f012c}";
/// md-chevron_down / md-chevron_up: what a fold will do when pressed.
const ICON_UNFOLD: &str = "\u{f0140}";
const ICON_FOLD: &str = "\u{f0143}";

/// Longest SSID rendered in a popup row.
const SSID_LIMIT: usize = 22;
/// Networks listed before the rest fold away. The tail of a scan is the
/// neighbours' weakest networks; six keeps every network worth joining in view
/// and the card short enough that its header and the connection stay put.
const NETWORK_LIMIT: usize = 6;
/// Samples in the traffic chart: its last minute.
const RATE_SLOTS: usize = 60;
const CHART_HEIGHT: f32 = 34.0;
/// The chart's floor for its top edge. An idle link's few hundred bytes of
/// chatter would otherwise fill the chart, as if it were saturated.
const CHART_FLOOR: f32 = 16_000.0;
/// Signal bursts are coalesced for this long: one wifi scan retunes the
/// strength of every visible access point.
const COALESCE: Duration = Duration::from_millis(180);
/// Enough room for a scan's worth of signals while a snapshot is being read.
const SIGNAL_QUEUE: usize = 256;
/// Reconnect ladder for a NetworkManager that is down or restarting.
const RECONNECT_BACKOFF_SECS: [u64; 5] = [1, 2, 5, 10, 30];
/// A session that lasted this long was healthy: the next failure starts the
/// ladder over instead of inheriting an old outage's delay.
const STABLE_SESSION: Duration = Duration::from_secs(60);
/// Byte counters have no push interface; this is the popup-only sample rate.
const RATE_INTERVAL: Duration = Duration::from_secs(1);
/// NetworkManager rate-limits scans itself; this only nudges it while the
/// popup is open.
const SCAN_INTERVAL: Duration = Duration::from_secs(20);

/// Manager properties that change what the bar shows.
const MANAGER_KEYS: &[&str] = &[
    "PrimaryConnection",
    "PrimaryConnectionType",
    "ActiveConnections",
    "ActivatingConnection",
    "State",
    "Connectivity",
    "WirelessEnabled",
    "WirelessHardwareEnabled",
    "Devices",
    "AllDevices",
];

/// Device properties worth a re-read. Everything else a device emits
/// (`Device.Statistics` counters above all) is ignored.
const DEVICE_KEYS: &[&str] = &[
    "State",
    "ActiveConnection",
    "Ip4Config",
    "Carrier",
    "Speed",
    "ActiveAccessPoint",
    "Bitrate",
    "LastScan",
];

#[derive(Debug, Clone)]
pub enum Event {
    Snapshot(Arc<Snapshot>),
    /// NetworkManager is gone or unreachable; the subscriber is retrying.
    Unavailable,
    /// One `/sys` sample pair, in bytes per second.
    Rates {
        rx: f64,
        tx: f64,
    },
    Activate {
        profile: String,
        device: String,
        specific: String,
        /// The popup row it was pressed in, where its answer goes.
        row: Row,
    },
    /// Join a network nothing is saved for. Only offered for an open one: a
    /// secured network needs a passphrase, and the bar has no secret agent
    /// to ask for it.
    Join {
        device: String,
        ap: String,
        ssid: String,
    },
    Deactivate {
        active: String,
        /// The saved profile behind it: the row the answer belongs in, which
        /// outlives the active connection being taken down.
        profile: String,
    },
    Rescan,
    SetWireless(bool),
    /// Flip the radio, whichever way it is set right now: a right-click on the
    /// bar cell has no room to say which way it meant.
    ToggleWireless,
    /// A brand-new SSID needs a passphrase prompt, which belongs in a TUI.
    Nmtui(crate::programs::Terminal),
    /// Result of a mutation, so a failure is visible instead of silent.
    Done(Result<(), String>),
    /// How the activation or deactivation numbered `attempt` ended.
    Settled {
        attempt: u64,
        result: Result<(), String>,
    },
    /// Show or hide the connection's technical details.
    Details,
    /// Show or hide the networks past the list's limit and the saved
    /// profiles with nothing to come up on.
    More,
    /// The popup opened.
    Opened,
    /// The popup closed.
    Closed,
}

#[derive(Debug, Default)]
pub struct State {
    snapshot: Option<Arc<Snapshot>>,
    available: bool,
    /// Last sampled rx/tx rate of the primary device, in bytes per second.
    rates: Option<(f64, f64)>,
    /// The samples behind `rates`, one per [`RATE_INTERVAL`], for the
    /// popup's traffic chart. Only the popup samples, so these only cover
    /// the time it has been open: they start over on each opening rather
    /// than bridging the gap with a line across time nobody measured.
    rx: History,
    tx: History,
    /// When the last sample arrived, so a sample the sampler skipped (a
    /// counter that could not be read) still costs the chart its slot.
    sampled: Option<Instant>,
    chart: Plot,
    /// The connection's technical details are shown. Popup-local, so every
    /// opening starts with the summary.
    details: bool,
    /// The list's overflow and the out-of-reach saved profiles are shown.
    more: bool,
    /// The popup is on screen. A rate sample already queued when it closed
    /// arrives after `Closed` cleared the chart, and is dropped rather than
    /// starting the next opening's chart with a stale slot.
    open: bool,
    /// The last join or disconnect started from a popup row, and how far it
    /// has got. Shown in that row; see [`Attempt`].
    attempt: Option<Attempt>,
    /// Source of [`Attempt::id`]s.
    attempts: u64,
    /// The last failure of anything else (a scan, the radio switch).
    error: Option<String>,
}

/// A connection change started from one row of the popup, so the answer lands
/// where the press was.
#[derive(Debug)]
struct Attempt {
    /// Which change this is. A slow answer to an earlier one (pressed, then a
    /// second row pressed before NM replied) carries an older id and is
    /// dropped instead of landing on the newer row.
    id: u64,
    row: Row,
    /// The saved profile it acts on, if there is one yet. While this is
    /// pending, the same change pressed again from any row showing that
    /// profile (its saved row, or the nearby network it joins) is dropped as
    /// a repeat; see [`State::repeats`].
    profile: Option<String>,
    /// What the row says once it worked.
    done: &'static str,
    outcome: Outcome,
    /// The popup closed while this was pending, and has not opened since. A
    /// success then has nobody waiting for it: "connected" appearing on the next opening, maybe hours
    /// later, would be news about the past, and the row already shows the
    /// connection as active. A failure is still kept, since nothing else says
    /// it happened.
    unseen: bool,
}

/// The popup row a connection change belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row<S = String> {
    /// A saved profile, by object path.
    Saved(S),
    /// A nearby network, by SSID. Not by access point: the list shows one AP
    /// per SSID, the strongest, and which one that is can change between two
    /// snapshots while the join is pending; the name does not.
    Nearby(S),
}

impl Row {
    fn as_deref(&self) -> Row<&str> {
        match self {
            Row::Saved(path) => Row::Saved(path),
            Row::Nearby(ssid) => Row::Nearby(ssid),
        }
    }
}

/// Everything the module renders, resolved by the subscription so that
/// `view`/`popup` never touch D-Bus.
#[derive(Debug, Default, Clone)]
pub struct Snapshot {
    state: u32,
    connectivity: u32,
    wireless_enabled: bool,
    /// The wifi device, when the machine has one. Known even when the primary
    /// connection is wired, because the popup still lists access points.
    wifi: Option<Device>,
    /// An ethernet device has a cable in. Without one, the wired profiles have
    /// nothing to come up on, and the popup folds them away with the other
    /// saved profiles that are out of reach.
    cabled: bool,
    primary: Option<Active>,
    /// Active connections that are not the primary one: VPNs, tunnels.
    secondary: Vec<Active>,
    profiles: Vec<Profile>,
    aps: Vec<Ap>,
}

/// What the bar cell draws, and nothing else: `headline`'s glyph, the words it
/// puts after the glyph, and the colour tier it picked. Two snapshots with the
/// same key paint the same cell, so the second one is not worth a frame.
///
/// The wifi glyph is bucketed — `wifi_icon` picks one of four icons per 25
/// strength points, exactly as waybar did — so the raw strength deliberately
/// stays out of the key: a link that drifts inside one bucket redraws nothing.
type BarKey = (&'static str, &'static str, Tier);

/// The colour half of a headline, without a palette in hand. Split out of
/// `headline` — the same split as cpu's `usage_tier`/`usage_state` — so the key
/// above can compare colours a subscription has no palette to look up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    /// Connected, with a route out.
    Up,
    /// Coming up.
    Pending,
    /// Associated, but nothing past the local link.
    Degraded,
    /// Radio switched off: the user's own doing, not a fault.
    Off,
    /// Nothing connected.
    Down,
}

impl Tier {
    fn color(self, palette: &Palette) -> cosmic::iced::Color {
        match self {
            Tier::Up => palette.fg(),
            Tier::Pending => palette.peach,
            Tier::Degraded => palette.yellow,
            Tier::Off => palette.muted(),
            Tier::Down => palette.red,
        }
    }
}

#[derive(Debug, Default, Clone)]
struct Device {
    path: String,
    iface: String,
    kind: u32,
    /// NMDeviceState.
    state: u32,
}

#[derive(Debug, Default, Clone)]
struct Active {
    path: String,
    /// Object path of the profile in `Settings` that this came from.
    profile: String,
    id: String,
    kind: String,
    state: u32,
    /// Brought up outside NetworkManager; see [`ACTIVATION_EXTERNAL`].
    external: bool,
    device: Device,
    ap: Option<ApLink>,
    /// Wifi link rate, in kb/s.
    bitrate: Option<u32>,
    /// Wired link speed, in Mb/s.
    speed: Option<u32>,
    carrier: Option<bool>,
    ip4: Ip4,
}

#[derive(Debug, Default, Clone)]
struct ApLink {
    path: String,
    ssid: String,
    strength: u8,
    /// MHz.
    frequency: u32,
}

#[derive(Debug, Default, Clone)]
struct Ip4 {
    addresses: Vec<String>,
    gateway: Option<String>,
    dns: Vec<String>,
}

#[derive(Debug, Clone)]
struct Profile {
    path: String,
    id: String,
    kind: String,
    ssid: Option<String>,
    /// Object path of the active connection using this profile, when it is up.
    active: Option<String>,
}

#[derive(Debug, Clone)]
struct Ap {
    path: String,
    ssid: String,
    strength: u8,
    security: &'static str,
    /// MHz.
    frequency: u32,
    active: bool,
    /// Profile that can be activated for this SSID, when one is saved.
    profile: Option<String>,
}

impl State {
    /// The always-on signal subscription, plus — only while the popup is on
    /// screen — a 1s `/sys` byte-counter sampler and a scan nudge. iced starts
    /// and stops those two as they enter and leave this list.
    ///
    /// `open` is part of the signal subscription's identity too: the session
    /// behind it reads the popup's own content only while the popup is up, so
    /// iced restarts it with those reads switched on and off.
    pub fn subscription(&self, open: bool) -> Subscription<Message> {
        let mut subscriptions = vec![Subscription::run_with(open, events)];
        if open && self.available {
            if let Some(iface) = self
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.primary.as_ref())
                .map(|active| Arc::<str>::from(active.device.iface.as_str()))
                .filter(|iface| !iface.is_empty())
            {
                subscriptions.push(Subscription::run_with(iface, rate_stream));
            }
            if let Some(device) = self
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.wifi.as_ref())
                .filter(|_| self.snapshot.as_ref().is_some_and(|s| s.wireless_enabled))
                .map(|wifi| Arc::<str>::from(wifi.path.as_str()))
            {
                subscriptions.push(Subscription::run_with(device, scan_stream));
            }
        }
        Subscription::batch(subscriptions)
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Snapshot(snapshot) => {
                // The sampler follows the primary interface; a chart that
                // carried on across the switch would draw two links as one.
                let iface = |snapshot: &Snapshot| snapshot.subscription_keys().0.to_owned();
                if self.snapshot.as_deref().map(iface).as_deref()
                    != Some(snapshot.subscription_keys().0)
                {
                    self.reset_traffic();
                }
                self.snapshot = Some(snapshot);
                self.available = true;
                Task::none()
            }
            Event::Unavailable => {
                self.available = false;
                self.rates = None;
                self.attempt = None;
                Task::none()
            }
            Event::Rates { .. } if !self.open => Task::none(),
            Event::Rates { rx, tx } => {
                let now = Instant::now();
                let missed = self.sampled.replace(now).map_or(0, |then| {
                    let slots =
                        now.duration_since(then).as_secs_f64() / RATE_INTERVAL.as_secs_f64();
                    (slots.round() as usize).saturating_sub(1).min(RATE_SLOTS)
                });
                self.rates = Some((rx, tx));
                self.rx.record(Step::Next { missed }, rx as f32);
                self.tx.record(Step::Next { missed }, tx as f32);
                self.chart.invalidate();
                Task::none()
            }
            Event::Details => {
                self.details = !self.details;
                Task::none()
            }
            Event::More => {
                self.more = !self.more;
                Task::none()
            }
            // The popup stays up: the row says "connecting…" and then how it
            // went, which is the whole answer to "did that work". Closing on
            // the press used to leave a failure to a red cell, later.
            Event::Activate {
                profile,
                device,
                specific,
                row,
            } => {
                let target = Some(profile.clone());
                self.start(row, target, "connecting…", CONNECTED, async move {
                    activate(profile, device, specific).await
                })
            }
            Event::Join { device, ap, ssid } => self.start(
                Row::Nearby(ssid),
                None,
                "connecting…",
                CONNECTED,
                async move { add_and_activate(device, ap).await },
            ),
            Event::Deactivate { active, profile } => {
                let row = Row::Saved(profile.clone());
                let target = Some(profile);
                self.start(row, target, "disconnecting…", DISCONNECTED, async move {
                    deactivate(active).await
                })
            }
            Event::Settled {
                attempt: id,
                result,
            } => {
                let Some(attempt) = self.attempt.as_mut().filter(|attempt| attempt.id == id) else {
                    return Task::none();
                };
                match result {
                    Ok(()) if attempt.unseen => self.attempt = None,
                    Ok(()) => attempt.outcome = Outcome::Succeeded(attempt.done),
                    Err(error) => {
                        log::warn!("network: {error}");
                        attempt.outcome = Outcome::Failed(error);
                    }
                }
                Task::none()
            }
            Event::Opened => {
                self.open = true;
                if let Some(attempt) = self.attempt.as_mut() {
                    attempt.unseen = false;
                }
                Task::none()
            }
            Event::Closed => {
                self.open = false;
                self.details = false;
                self.more = false;
                // A scan that failed an hour ago is not news on the next
                // opening; a failed join is, and keeps its row below.
                self.error = None;
                self.reset_traffic();
                // A call still out keeps its row, so a failure that lands
                // while the popup is shut is there on the next opening.
                match self.attempt.as_mut() {
                    Some(attempt) if attempt.outcome.is_pending() => attempt.unseen = true,
                    _ => self.attempt = None,
                }
                Task::none()
            }
            Event::Rescan => match self.snapshot.as_ref().and_then(|s| s.wifi.as_ref()) {
                Some(wifi) => {
                    let device = wifi.path.clone();
                    mutate(async move { request_scan(&device).await })
                }
                None => Task::none(),
            },
            Event::SetWireless(enabled) => mutate(async move { set_wireless(enabled).await }),
            Event::ToggleWireless => match self.snapshot.as_ref() {
                Some(snapshot) => {
                    let enabled = !snapshot.wireless_enabled;
                    mutate(async move { set_wireless(enabled).await })
                }
                None => Task::none(),
            },
            Event::Nmtui(terminal) => Task::batch([
                mutate(async move { terminal.run("nmtui").await }),
                close_popup(),
            ]),
            Event::Done(result) => {
                self.error = result.err();
                Task::none()
            }
        }
    }

    /// Drop the traffic chart's samples: the popup closed, or the link they
    /// measured is no longer the one being sampled.
    fn reset_traffic(&mut self) {
        self.rates = None;
        self.rx = History::default();
        self.tx = History::default();
        self.sampled = None;
        self.chart.invalidate();
    }

    /// Start a connection change from `row`, pending until `call` answers.
    fn start(
        &mut self,
        row: Row,
        profile: Option<String>,
        pending: &'static str,
        done: &'static str,
        call: impl Future<Output = anyhow::Result<()>> + Send + 'static,
    ) -> Task<Message> {
        // Rows stay pressable while their call is out, so the keyboard focus
        // that pressed one stays on it; the same request again is dropped
        // here instead. The other direction is not a repeat: a disconnect
        // pressed while the join is still out is how a hung join is undone.
        if self.repeats(row.as_deref(), profile.as_deref(), done) {
            return Task::none();
        }
        self.error = None;
        self.attempts = self.attempts.wrapping_add(1);
        let id = self.attempts;
        self.attempt = Some(Attempt {
            id,
            row,
            profile,
            done,
            outcome: Outcome::Pending(pending),
            unseen: false,
        });
        Task::future(async move {
            let result = call.await.map_err(|error| format!("{error:#}"));
            cosmic::Action::App(event_message(Event::Settled {
                attempt: id,
                result,
            }))
        })
    }

    /// The attempt started from any of `rows`. A network is drawn as more
    /// than one kind of row over a join's life - pressed in the list, then
    /// the hero once up, then the list again once it is left - and its
    /// answer has to follow it to wherever it is drawn now.
    fn attempt_from(&self, rows: &[Row<&str>]) -> Option<&Attempt> {
        self.attempt
            .as_ref()
            .filter(|attempt| rows.contains(&attempt.row.as_deref()))
    }

    /// The outcome line for a row drawn as any of `rows`.
    fn outcome<'a>(&'a self, rows: &[Row<&str>], ctx: &Ctx) -> Option<Element<'a, Message>> {
        self.attempt_from(rows)
            .map(|attempt| attempt.outcome.view(ctx).into())
    }

    /// `None` hides the module: no NetworkManager, nothing to say.
    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let snapshot = self.snapshot.as_ref().filter(|_| self.available)?;
        let (glyph, rest, color) = snapshot.headline(&ctx.palette);
        Some(crate::theme::label(
            glyph,
            rest,
            ctx.font_size,
            cosmic::theme::Text::Color(color),
        ))
    }

    /// The rate sampler pushes its own redraw once a second while the popup
    /// is open, and the connection state pushes one when it changes, so the
    /// bar never needs a per-second tick for this module.
    pub fn fast_tick(&self, _open: bool) -> bool {
        false
    }

    /// Mirrors `popup`'s own test, so the bar can ask which cells are
    /// clickable without building any popup's contents.
    pub fn has_popup(&self) -> bool {
        self.available && self.snapshot.is_some()
    }

    /// The quick-settings tile: the Wi-Fi radio and the network it is on, or
    /// for a machine without one, the wired link, which is not a switch.
    pub fn tile(&self) -> Option<crate::modules::group::Tile<'_>> {
        let snapshot = self.snapshot.as_ref().filter(|_| self.available)?;
        let (glyph, state, _) = snapshot.bar_key();
        let active = snapshot.primary.as_ref();
        let detail = match active {
            Some(active) if state.is_empty() => active.id.as_str().into(),
            Some(active) => format!("{} · {state}", active.id).into(),
            None if state.is_empty() => "not connected".into(),
            None => state.into(),
        };
        Some(match snapshot.wifi.is_some() {
            true => crate::modules::group::Tile {
                glyph,
                name: "Wi-Fi",
                detail: match snapshot.wireless_enabled {
                    true => detail,
                    false => "off".into(),
                },
                on: snapshot.wireless_enabled,
                toggle: Some(event_message(Event::SetWireless(
                    !snapshot.wireless_enabled,
                ))),
            },
            false => crate::modules::group::Tile {
                glyph,
                name: "Network",
                detail,
                on: active.is_some(),
                toggle: None,
            },
        })
    }

    /// A Wi-Fi menu, in the order a glance asks its questions: is the radio
    /// on and which network is it on (the header), is that connection healthy
    /// and busy (the hero, with its live traffic), and what else could it join
    /// (one list of networks, best first, each row joining on a press).
    /// Tunnels and wired links get a switch each. What needs neither a glance
    /// nor a press - addresses, a long scan's weakest tail, profiles with
    /// nothing to come up on - is folded away until asked for.
    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let snapshot = self.snapshot.as_ref().filter(|_| self.available)?;
        let lists = snapshot.lists();
        Some(
            Card::new()
                .block(self.header(snapshot, ctx))
                .maybe(self.hero(snapshot, ctx))
                .maybe(self.networks(snapshot, &lists, ctx))
                .maybe(self.switches("vpn", &lists.tunnels, snapshot, ctx))
                .maybe(self.switches("wired", &lists.wired, snapshot, ctx))
                .maybe(self.error.as_ref().map(|error| {
                    popup::detail(error.as_str(), ctx)
                        .class(cosmic::theme::Text::Color(ctx.palette.red))
                }))
                .build(),
        )
    }

    /// The radio and the network it is on, as the control center's tile says
    /// them, with the radio's switch. A machine without Wi-Fi has no radio to
    /// switch, so its header names the connection instead.
    fn header<'a>(&self, snapshot: &'a Snapshot, ctx: &Ctx) -> Element<'a, Message> {
        let (bar, rest, _) = snapshot.bar_key();
        // The cell's glyph, which is the Wi-Fi link's when that is the
        // primary one and the wired link's when nothing else is up - unless
        // it would contradict the line beside it.
        let link = snapshot.wifi_link();
        let glyph = match link {
            _ if snapshot.wifi.is_some() && !snapshot.wireless_enabled => ICON_WIFI_OFF,
            Some(link)
                if link.path != snapshot.primary.as_ref().map_or("", |p| p.path.as_str()) =>
            {
                wifi_icon(link.ap.as_ref().map_or(0, |ap| ap.strength))
            }
            _ => bar,
        };
        // NetworkManager's own TUI, for everything this menu does not do:
        // passphrases, hidden networks, editing a profile.
        let nmtui = popup::popout(ctx, Some(event_message(Event::Nmtui(ctx.terminal.clone()))));
        if snapshot.wifi.is_none() {
            let name = snapshot
                .primary
                .as_ref()
                .map_or("Network", |active| active.id.as_str());
            let state = match rest {
                "" => "connected",
                rest => rest,
            };
            return popup::switch_header(glyph, name, state, None, [nmtui], ctx).into();
        }
        let on = snapshot.wireless_enabled;
        let rescan = on.then(|| {
            popup::icon_chip(
                ICON_SCAN,
                Chip::Plain,
                ctx,
                Some(event_message(Event::Rescan)),
            )
        });
        popup::switch_header(
            glyph,
            "Wi-Fi",
            snapshot.wifi_state(),
            Some((on, Some(event_message(Event::SetWireless(!on))))),
            rescan.into_iter().chain([nmtui]),
            ctx,
        )
        .into()
    }

    /// The primary connection: whether it actually reaches the internet, how
    /// good the link is, the last minute of its traffic, and a way off it.
    /// The addresses behind it fold away under `details`.
    fn hero<'a>(&'a self, snapshot: &'a Snapshot, ctx: &Ctx) -> Option<Element<'a, Message>> {
        let active = snapshot.primary.as_ref()?;
        let palette = ctx.palette;
        let (status, color) = match snapshot.health(active) {
            Health::Connecting => ("connecting…", palette.peach),
            Health::Disconnecting => ("disconnecting…", palette.peach),
            Health::Portal => ("sign-in required", palette.yellow),
            Health::Offline => ("no internet", palette.yellow),
            Health::Online => ("connected", palette.green),
        };

        // The header already names a Wi-Fi link, and on a machine with no
        // Wi-Fi it names whatever is up; only a wired link under a Wi-Fi
        // header is still anonymous here.
        let mut facts: Vec<Cow<'a, str>> = Vec::new();
        if snapshot.wifi.is_some() && active.ap.is_none() {
            facts.push(popup::elide(&active.id, SSID_LIMIT));
        }
        if let Some(ap) = &active.ap {
            facts.push(format!("{}% signal", ap.strength).into());
            facts.push(band(ap.frequency).into());
        }
        if let Some(rate) = link_rate(active) {
            facts.push(rate.into());
        }
        // Its join was pressed in the list, its disconnect here. A success
        // is left out: the status line above already says it, in green.
        let rows: Vec<Row<&str>> = std::iter::once(Row::Saved(active.profile.as_str()))
            .chain(active.ap.as_ref().map(|ap| Row::Nearby(ap.ssid.as_str())))
            .collect();
        let outcome = self
            .attempt_from(&rows)
            .filter(|attempt| !matches!(attempt.outcome, Outcome::Succeeded(_)))
            .map(|attempt| attempt.outcome.view(ctx));
        let summary = popup::lines()
            .push(popup::item(status, ctx).class(cosmic::theme::Text::Color(color)))
            .push_maybe((!facts.is_empty()).then(|| popup::detail(facts.join(" · "), ctx)))
            .push_maybe(outcome);
        // A connection something else brought up is that thing's to end.
        // One still coming up can be: a join that hangs is exactly when the
        // way out matters.
        let disconnect = (!active.external).then(|| {
            popup::chip(
                "disconnect",
                Chip::Plain,
                ctx,
                Some(event_message(Event::Deactivate {
                    active: active.path.clone(),
                    profile: active.profile.clone(),
                })),
            )
        });

        let (down, up) = (self.rx.last(RATE_SLOTS), self.tx.last(RATE_SLOTS));
        // Both directions on one scale, so the taller line is the busier one.
        let top = down
            .iter()
            .chain(up)
            .copied()
            .filter(|value| !value.is_nan())
            .fold(CHART_FLOOR, f32::max);
        let line = |values, color, style| plot::Line {
            values,
            min: Some(0.0),
            max: Some(top),
            color,
            style,
        };
        let chart = plot::chart(
            &self.chart,
            [
                line(down, palette.blue, plot::Style::Area),
                line(up, palette.mauve, plot::Style::Solid),
            ],
            RATE_SLOTS,
            palette.hairline(),
            CHART_HEIGHT,
            Vec::new(),
        );
        // The legend is the reading: each direction's rate in its line's
        // colour, held to a fixed width so the pair does not shuffle as the
        // digits change once a second.
        let reading = |glyph, rate: Option<f64>, color| {
            crate::theme::label_fixed(
                glyph,
                rate.map_or(Cow::Borrowed("…"), |bytes| Cow::Owned(self::rate(bytes))),
                "99.9 MB/s",
                ctx.small(),
                cosmic::theme::Text::Color(color),
            )
        };
        let legend = widget::Row::new()
            .push(reading(
                ICON_DOWN,
                self.rates.map(|(rx, _)| rx),
                palette.blue,
            ))
            .push(reading(
                ICON_UP,
                self.rates.map(|(_, tx)| tx),
                palette.mauve,
            ))
            .spacing(popup::ROW_GAP)
            .align_y(cosmic::iced::Alignment::Center);
        let fold = popup::glyph_chip(
            if self.details { ICON_FOLD } else { ICON_UNFOLD },
            "details",
            Chip::Plain,
            ctx,
            Some(event_message(Event::Details)),
        );

        Some(
            popup::column()
                .push(popup::split(summary, disconnect))
                .push(chart)
                .push(popup::split(legend, [fold]))
                .push_maybe(self.details.then(|| snapshot.details(active, ctx)))
                .into(),
        )
    }

    /// Every Wi-Fi network in range but the one the hero shows, best first,
    /// and under the fold the rest of a long scan and the saved profiles
    /// with nothing to come up on.
    fn networks<'a>(
        &'a self,
        snapshot: &'a Snapshot,
        lists: &Lists<'a>,
        ctx: &Ctx,
    ) -> Option<Element<'a, Message>> {
        let wifi = snapshot.wifi.as_ref().filter(|_| snapshot.wireless_enabled);
        if wifi.is_none() && lists.saved.is_empty() {
            return None;
        }
        // Everything the fold shows or hides goes in `rows`, and the fold's
        // chip after it in a column of its own: a widget's state follows its
        // index in its column, and a chip whose index moved with every row
        // it unfolded would hand its keyboard focus to one of them.
        let mut rows = popup::column();
        let mut hidden = Vec::new();
        if let Some(wifi) = wifi {
            rows = rows.push(popup::section("networks", ctx));
            if lists.networks.is_empty() {
                rows = rows.push(popup::detail(
                    match snapshot.aps.is_empty() {
                        true => "scanning…",
                        false => "no other networks",
                    },
                    ctx,
                ));
            }
            let shown = match self.more {
                true => usize::MAX,
                false => NETWORK_LIMIT,
            };
            let networks = crate::keyed::column(
                lists
                    .networks
                    .iter()
                    .take(shown)
                    .map(|&ap| (ap.ssid.as_str(), self.network(ap, wifi, snapshot, ctx))),
            );
            rows = rows.push(networks);
            let over = lists.networks.len().saturating_sub(NETWORK_LIMIT);
            if over > 0 {
                hidden.push(format!("{over} more"));
            }
        }
        if !lists.saved.is_empty() {
            if self.more {
                rows = rows.push(popup::section("saved", ctx));
                for &profile in &lists.saved {
                    rows = rows.push(self.saved(profile, ctx));
                }
            }
            hidden.push(format!("{} saved", lists.saved.len()));
        }
        let fold = (!hidden.is_empty()).then(|| {
            let (glyph, label) = match self.more {
                true => (ICON_FOLD, "show less".to_string()),
                false => (ICON_UNFOLD, hidden.join(" · ")),
            };
            popup::glyph_chip(
                glyph,
                label,
                Chip::Plain,
                ctx,
                Some(event_message(Event::More)),
            )
        });
        Some(popup::column().push(rows).push_maybe(fold).into())
    }

    /// One network in range. The row is the action: a saved network joins,
    /// an open one is saved and joined, and a secured one nothing is saved
    /// for opens nmtui, which can ask for its passphrase.
    fn network<'a>(
        &'a self,
        ap: &'a Ap,
        wifi: &Device,
        snapshot: &'a Snapshot,
        ctx: &Ctx,
    ) -> Element<'a, Message> {
        let palette = ctx.palette;
        let row = Row::Nearby(ap.ssid.as_str());
        let rows: Vec<Row<&str>> = std::iter::once(row)
            .chain(ap.profile.as_deref().map(Row::Saved))
            .collect();
        let press = match (&ap.profile, ap.security) {
            _ if ap.active => None,
            (Some(profile), _) => Some(Event::Activate {
                profile: profile.clone(),
                device: wifi.path.clone(),
                specific: ap.path.clone(),
                row: Row::Nearby(ap.ssid.clone()),
            }),
            // Enhanced open needs no passphrase either: NetworkManager fills
            // its encryption in from the access point.
            (None, "open" | "owe") => Some(Event::Join {
                device: wifi.path.clone(),
                ap: ap.path.clone(),
                ssid: ap.ssid.clone(),
            }),
            (None, _) => Some(Event::Nmtui(ctx.terminal.clone())),
        };
        let (glyph, name) = match ap.active {
            true => (palette.green, palette.green),
            false => (palette.muted(), palette.fg()),
        };
        let identity = widget::Row::new()
            .push(
                crate::theme::glyph_text(wifi_icon(ap.strength), ctx.body())
                    .class(cosmic::theme::Text::Color(glyph)),
            )
            .push(with_outcome(
                popup::item(popup::elide(&ap.ssid, SSID_LIMIT), ctx)
                    .class(cosmic::theme::Text::Color(name)),
                self.outcome(&rows, ctx),
            ))
            .spacing(popup::ROW_GAP)
            .align_y(cosmic::iced::Alignment::Center);
        let faint = cosmic::theme::Text::Color(palette.faint());
        let mut facts: Vec<Element<'a, Message>> = Vec::new();
        // Up, but not the hero (a wired link is primary): the row is not a
        // join any more, and this is the only place left to leave it from.
        let link = snapshot
            .secondary
            .iter()
            .find(|active| active.ap.as_ref().is_some_and(|link| link.ssid == ap.ssid))
            .filter(|_| ap.active);
        if let Some(link) = link {
            facts.push(popup::chip(
                "disconnect",
                Chip::Plain,
                ctx,
                Some(event_message(Event::Deactivate {
                    active: link.path.clone(),
                    profile: link.profile.clone(),
                })),
            ));
        }
        if ap.active {
            facts.push(
                crate::theme::icon_text(ICON_CHECK)
                    .size(ctx.small())
                    .class(cosmic::theme::Text::Color(palette.green))
                    .into(),
            );
        } else if ap.profile.is_some() {
            facts.push(popup::detail("saved", ctx).into());
        }
        facts.push(popup::detail(band(ap.frequency), ctx).class(faint).into());
        // An open network keeps the padlock's cell, blank, so every band
        // lines up in one column.
        facts.push(
            crate::theme::icon_text(match ap.security {
                "open" => " ",
                _ => ICON_LOCK,
            })
            .size(ctx.small())
            .class(faint)
            .into(),
        );
        popup::row(
            popup::split(identity, facts),
            palette,
            press.map(event_message),
        )
    }

    /// Profiles that come up as a whole rather than by picking a network -
    /// tunnels, wired links - each a row with its switch.
    fn switches<'a>(
        &'a self,
        label: &'static str,
        profiles: &[&'a Profile],
        snapshot: &'a Snapshot,
        ctx: &Ctx,
    ) -> Option<Element<'a, Message>> {
        if profiles.is_empty() {
            return None;
        }
        let rows = profiles.iter().fold(
            popup::column().push(popup::section(label, ctx)),
            |column, profile| column.push(self.switch(profile, snapshot, ctx)),
        );
        Some(rows.into())
    }

    /// One profile and its switch. The whole row presses the switch, so the
    /// switch itself is not a second keyboard stop for the same thing.
    fn switch<'a>(
        &'a self,
        profile: &'a Profile,
        snapshot: &'a Snapshot,
        ctx: &Ctx,
    ) -> Element<'a, Message> {
        let palette = ctx.palette;
        let active = profile
            .active
            .as_deref()
            .and_then(|path| snapshot.active(path));
        let row = Row::Saved(profile.path.as_str());
        let event = match active {
            Some(active) => Event::Deactivate {
                active: active.path.clone(),
                profile: profile.path.clone(),
            },
            None => Event::Activate {
                profile: profile.path.clone(),
                device: "/".into(),
                specific: "/".into(),
                row: Row::Saved(profile.path.clone()),
            },
        };
        // tailscaled's tun is NetworkManager's only to watch: switching it
        // off here would be undone by its daemon, or break it. So it has no
        // switch, only the word that it is up; a dimmed switch read as off.
        let external = active.is_some_and(|active| active.external);
        let press = (!external).then(|| event_message(event));
        let mut facts = vec![kind_name(&profile.kind).to_string()];
        if let Some(rate) = active.and_then(link_rate) {
            facts.push(rate);
        }
        if external {
            facts.push("managed elsewhere".into());
        }
        let glyph = match profile.kind.as_str() {
            "802-3-ethernet" => ICON_ETHERNET,
            _ => ICON_TUNNEL,
        };
        let content = popup::split(
            identity(
                glyph,
                profile,
                facts.join(" · ").into(),
                active.is_some(),
                self.outcome(&[row], ctx),
                ctx,
            ),
            [match external {
                true => popup::detail("on", ctx)
                    .class(cosmic::theme::Text::Color(palette.green))
                    .into(),
                false => crate::focus::inert(crate::toggle::toggle(
                    active.is_some(),
                    press.clone(),
                    palette,
                )),
            }],
        );
        popup::row(content, palette, press)
    }

    /// A saved profile with nothing to come up on: a network out of range, a
    /// wired link with no cable. A network can still be pressed, because a
    /// hidden one never shows up in range at all.
    fn saved<'a>(&'a self, profile: &'a Profile, ctx: &Ctx) -> Element<'a, Message> {
        let row = Row::Saved(profile.path.as_str());
        let (glyph, why, pressable) = match profile.kind.as_str() {
            "802-11-wireless" => (ICON_WIFI_DOWN, "not in range", true),
            "802-3-ethernet" => (ICON_LAN_DOWN, "no cable", false),
            _ => (ICON_OTHER, kind_name(&profile.kind), true),
        };
        let on = profile.active.is_some();
        let press = (pressable && !on).then(|| {
            event_message(Event::Activate {
                profile: profile.path.clone(),
                device: "/".into(),
                specific: "/".into(),
                row: Row::Saved(profile.path.clone()),
            })
        });
        popup::row(
            identity(
                glyph,
                profile,
                why.into(),
                on,
                self.outcome(&[row], ctx),
                ctx,
            ),
            ctx.palette,
            press,
        )
    }

    /// Whether a change toward `done`, on `profile` or started from `row`,
    /// is still out: pressing for it again would only send it twice.
    fn repeats(&self, row: Row<&str>, profile: Option<&str>, done: &str) -> bool {
        self.attempt.as_ref().is_some_and(|attempt| {
            attempt.outcome.is_pending()
                && attempt.done == done
                && (attempt.row.as_deref() == row
                    || profile.is_some_and(|profile| attempt.profile.as_deref() == Some(profile)))
        })
    }
}

/// The popup's lists, sorted out of one snapshot. A saved profile lands in at
/// most one of them, and in none when something else already speaks for it:
/// the primary connection is the hero, a Wi-Fi profile in range is its
/// network's row, the radio's switch is every network while it is off, and a
/// profile NetworkManager generated to mirror a device something else runs
/// (docker's bridges and veths, the loopback) is not the user's to manage.
#[derive(Debug, Default)]
struct Lists<'a> {
    /// Wi-Fi in range, best first (see [`Snapshot::sort_aps`]).
    networks: Vec<&'a Ap>,
    tunnels: Vec<&'a Profile>,
    /// Shown only while a cable is in, or one of them is up anyway.
    wired: Vec<&'a Profile>,
    /// Folded: nothing to come up on right now, or a kind this menu has no
    /// section for (bridges, bonds).
    saved: Vec<&'a Profile>,
}

/// Whether the primary connection is any use, which is not the same as up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Health {
    Connecting,
    Disconnecting,
    /// Up, but a captive portal is holding traffic until someone signs in.
    Portal,
    /// Up, with nothing past the local link.
    Offline,
    Online,
}

impl Snapshot {
    fn lists(&self) -> Lists<'_> {
        let primary = self.primary.as_ref();
        let hero = primary
            .and_then(|active| active.ap.as_ref())
            .map(|ap| ap.ssid.as_str());
        let radio = self.wifi.is_some() && self.wireless_enabled;
        let mut lists = Lists {
            networks: match radio {
                true => self
                    .aps
                    .iter()
                    .filter(|ap| Some(ap.ssid.as_str()) != hero)
                    .collect(),
                false => Vec::new(),
            },
            ..Lists::default()
        };
        for profile in &self.profiles {
            if primary.is_some_and(|active| active.profile == profile.path) {
                continue;
            }
            let external = profile
                .active
                .as_deref()
                .and_then(|path| self.active(path))
                .is_some_and(|active| active.external);
            match profile.kind.as_str() {
                "loopback" => {}
                // With the radio off a network is neither in range nor out
                // of it, and the switch in the header is the whole story.
                "802-11-wireless" if !radio || profile.active.is_some() => {}
                "802-11-wireless" => {
                    let in_range = self
                        .aps
                        .iter()
                        .any(|ap| Some(ap.ssid.as_str()) == profile.ssid.as_deref());
                    if !in_range {
                        lists.saved.push(profile);
                    }
                }
                "802-3-ethernet" if self.cabled || profile.active.is_some() => {
                    lists.wired.push(profile);
                }
                // tailscaled's tun is external too, and still worth showing:
                // it is a tunnel the user chose to run.
                "vpn" | "wireguard" | "tun" | "ip-tunnel" => lists.tunnels.push(profile),
                _ if external => {}
                _ => lists.saved.push(profile),
            }
        }
        lists
    }

    /// The Wi-Fi connection, primary or not.
    fn wifi_link(&self) -> Option<&Active> {
        self.primary
            .iter()
            .chain(&self.secondary)
            .find(|active| active.kind.starts_with("802-11-wireless"))
    }

    /// The header's line under "Wi-Fi": the network it is on, else what the
    /// radio is doing.
    fn wifi_state(&self) -> Cow<'_, str> {
        if !self.wireless_enabled {
            return "off".into();
        }
        match self.wifi_link() {
            None => "not connected".into(),
            Some(active) if active.state == ACTIVE_DEACTIVATING => "disconnecting…".into(),
            Some(active) if active.state != ACTIVE_ACTIVATED => "connecting…".into(),
            Some(active) => active
                .ap
                .as_ref()
                .map(|ap| ap.ssid.as_str())
                .filter(|ssid| !ssid.is_empty())
                .map_or(Cow::Borrowed(active.id.as_str()), |ssid| {
                    popup::elide(ssid, SSID_LIMIT)
                }),
        }
    }

    /// NetworkManager's connectivity check, for the connection it ran on.
    /// `UNKNOWN` (the check switched off) reads as online, as it does in the
    /// bar cell.
    fn health(&self, active: &Active) -> Health {
        const CONNECTIVITY_PORTAL: u32 = 2;
        match self.connectivity {
            _ if active.state == ACTIVE_DEACTIVATING => Health::Disconnecting,
            _ if active.state != ACTIVE_ACTIVATED => Health::Connecting,
            CONNECTIVITY_FULL | CONNECTIVITY_UNKNOWN => Health::Online,
            CONNECTIVITY_PORTAL => Health::Portal,
            _ => Health::Offline,
        }
    }

    /// The active connection at `path`.
    fn active(&self, path: &str) -> Option<&Active> {
        self.primary
            .iter()
            .chain(&self.secondary)
            .find(|active| active.path == path)
    }

    /// The technical half of the hero, behind its `details` fold: what a
    /// debugging session wants and a glance does not.
    fn details<'a>(&'a self, active: &'a Active, ctx: &Ctx) -> Element<'a, Message> {
        let mut rows = popup::column().push(popup::detail_row(
            "state",
            state_name(self.state, self.connectivity),
            ctx,
        ));
        if !active.device.iface.is_empty() {
            rows = rows.push(popup::detail_row(
                "interface",
                active.device.iface.as_str(),
                ctx,
            ));
        }
        if !active.ip4.addresses.is_empty() {
            rows = rows.push(popup::detail_row(
                "ipv4",
                active.ip4.addresses.join(", "),
                ctx,
            ));
        }
        if let Some(gateway) = &active.ip4.gateway {
            rows = rows.push(popup::detail_row("gateway", gateway.as_str(), ctx));
        }
        if !active.ip4.dns.is_empty() {
            rows = rows.push(popup::detail_row("dns", active.ip4.dns.join(", "), ctx));
        }
        if let Some(ap) = &active.ap {
            rows = rows.push(popup::detail_row(
                "channel",
                format!("{:.3} GHz", ap.frequency as f32 / 1000.0),
                ctx,
            ));
            if let Some(found) = self.aps.iter().find(|found| found.ssid == ap.ssid) {
                rows = rows.push(popup::detail_row("security", found.security, ctx));
            }
        }
        if let Some(rate) = link_rate(active) {
            let carrier = match active.carrier {
                Some(false) => " · no carrier",
                _ => "",
            };
            rows = rows.push(popup::detail_row("link", format!("{rate}{carrier}"), ctx));
        }
        rows.into()
    }

    fn is_active_ap(&self, path: &str) -> bool {
        self.primary
            .iter()
            .chain(self.secondary.iter())
            .filter_map(|active| active.ap.as_ref())
            .any(|ap| ap.path == path)
    }

    /// Glyph, the rest of the label, and its colour. Split because the bar
    /// draws the two halves as separate text runs: one string would carry a
    /// full mono space between icon and name.
    fn headline(&self, palette: &Palette) -> (&'static str, &'static str, cosmic::iced::Color) {
        let (glyph, rest, tier) = self.bar_key();
        (glyph, rest, tier.color(palette))
    }

    /// The cell's visual identity, palette-free. `headline` is the only other
    /// caller and does nothing but look the tier's colour up, so this key
    /// cannot drift from what `view` draws.
    ///
    /// A working connection is the glyph alone — the wifi bars already say
    /// "connected, this strong", and which network it is belongs in the popup.
    /// Only the states a glyph cannot spell out keep words.
    fn bar_key(&self) -> BarKey {
        if let Some(active) = &self.primary {
            let icon = if active.kind.starts_with("802-11-wireless") {
                wifi_icon(active.ap.as_ref().map_or(0, |ap| ap.strength))
            } else if active.kind.starts_with("802-3-ethernet") {
                ICON_ETHERNET
            } else {
                ICON_OTHER
            };
            if active.state != ACTIVE_ACTIVATED {
                return (icon, "connecting…", Tier::Pending);
            }
            if self.connectivity != CONNECTIVITY_FULL && self.connectivity != CONNECTIVITY_UNKNOWN {
                return (ICON_NO_INTERNET, "no internet", Tier::Degraded);
            }
            return (icon, "", Tier::Up);
        }

        let down = if self.wifi.is_some() {
            ICON_WIFI_DOWN
        } else {
            ICON_LAN_DOWN
        };
        if self.wifi.is_some() && !self.wireless_enabled {
            return (ICON_WIFI_OFF, "off", Tier::Off);
        }
        if self.state == STATE_CONNECTING
            || self
                .secondary
                .iter()
                .any(|active| active.state == ACTIVE_ACTIVATING)
        {
            return (down, "connecting…", Tier::Pending);
        }
        (down, "offline", Tier::Down)
    }

    /// The device identities `State::subscription` keys its popup-only children
    /// on. None of it is visible in the cell, but a change here must still
    /// reach the bar: the rate sampler and the scan nudge are built from the
    /// snapshot the bar is holding the instant the popup opens, before the
    /// restarted session's first detailed snapshot can land, so a stale
    /// interface would sample a device that is gone and a stale radio flag
    /// would ask a switched-off radio to scan.
    fn subscription_keys(&self) -> (&str, &str, bool) {
        (
            self.primary
                .as_ref()
                .map_or("", |active| active.device.iface.as_str()),
            self.wifi.as_ref().map_or("", |wifi| wifi.path.as_str()),
            self.wireless_enabled,
        )
    }

    /// One row per SSID: the connected one first, then the ones a press
    /// joins outright (saved), then the rest. A weak saved network outranks a
    /// strong stranger, because it is the one that is actually a press away.
    ///
    /// Within each, by the signal glyph's level and then by name, not by raw
    /// strength. Every row is a one-press join, and strength wobbles with
    /// every scan: sorted by it, the row under the pointer or the keyboard
    /// focus would turn into another network between aiming and pressing.
    /// A level only changes when the glyph drawn beside it does, so a row
    /// moves only when it visibly has a reason to.
    fn sort_aps(&mut self) {
        self.aps.sort_by(|a, b| {
            a.ssid
                .cmp(&b.ssid)
                .then(b.active.cmp(&a.active))
                .then(b.strength.cmp(&a.strength))
        });
        self.aps.dedup_by(|a, b| a.ssid == b.ssid);
        self.aps.sort_by(|a, b| {
            b.active
                .cmp(&a.active)
                .then(b.profile.is_some().cmp(&a.profile.is_some()))
                .then(level(b.strength).cmp(&level(a.strength)))
                .then(a.ssid.cmp(&b.ssid))
        });
    }
}

/// Wrap a module event for the bar's message type.
fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Network(event))
}

/// A row's name with the outcome of what it started, if anything, under it.
fn with_outcome<'a>(
    name: impl Into<Element<'a, Message>>,
    outcome: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    match outcome {
        Some(outcome) => popup::lines().push(name).push(outcome).into(),
        None => name.into(),
    }
}

fn close_popup() -> Task<Message> {
    Task::done(cosmic::Action::App(Message::ClosePopup))
}

/// Run a mutation and report its outcome, so a refused call is visible.
fn mutate(call: impl Future<Output = anyhow::Result<()>> + Send + 'static) -> Task<Message> {
    Task::future(async move {
        cosmic::Action::App(event_message(Event::Done(
            call.await.map_err(|error| format!("{error:#}")),
        )))
    })
}

fn wifi_icon(strength: u8) -> &'static str {
    ICON_WIFI[level(strength)]
}

/// Which of the four signal glyphs `strength` draws: waybar picked one by
/// `strength / 25`.
fn level(strength: u8) -> usize {
    (strength as usize / 25).min(ICON_WIFI.len() - 1)
}

/// Wifi band from an access point's channel frequency.
fn band(mhz: u32) -> &'static str {
    match mhz {
        0 => "?",
        1..3000 => "2.4 GHz",
        3000..5925 => "5 GHz",
        _ => "6 GHz",
    }
}

fn kind_name(kind: &str) -> &str {
    match kind {
        "802-11-wireless" => "wifi",
        "802-3-ethernet" => "ethernet",
        "vpn" | "wireguard" => "vpn",
        other => other,
    }
}

fn state_name(state: u32, connectivity: u32) -> String {
    let state = match state {
        10 => "asleep",
        20 => "disconnected",
        30 => "disconnecting",
        40 => "connecting",
        50 => "connected (local)",
        60 => "connected (site)",
        70 => "connected",
        _ => "unknown",
    };
    let connectivity = match connectivity {
        1 => " · no connectivity",
        2 => " · captive portal",
        3 => " · limited",
        _ => "",
    };
    format!("{state}{connectivity}")
}

fn rate(bytes: f64) -> String {
    match bytes {
        bytes if bytes < 1_000.0 => format!("{bytes:.0} B/s"),
        bytes if bytes < 1_000_000.0 => format!("{:.0} kB/s", bytes / 1_000.0),
        bytes => format!("{:.1} MB/s", bytes / 1_000_000.0),
    }
}

/// A profile row's left side: its glyph, lit while the profile is up, its
/// name, and a line of detail under it, then the outcome of anything started
/// from the row.
fn identity<'a>(
    glyph: &'static str,
    profile: &'a Profile,
    detail: Cow<'a, str>,
    on: bool,
    outcome: Option<Element<'a, Message>>,
    ctx: &Ctx,
) -> Element<'a, Message> {
    let palette = ctx.palette;
    widget::Row::new()
        .push(
            crate::theme::glyph_text(glyph, ctx.body()).class(cosmic::theme::Text::Color(
                match on {
                    true => palette.green,
                    false => palette.muted(),
                },
            )),
        )
        .push(
            popup::lines()
                .push(popup::item(popup::elide(&profile.id, SSID_LIMIT), ctx))
                .push(popup::detail(detail, ctx))
                .push_maybe(outcome),
        )
        .spacing(popup::ROW_GAP)
        .align_y(cosmic::iced::Alignment::Center)
        .into()
}

/// How fast the link itself is, as its device reports it: a Wi-Fi bitrate or
/// an ethernet speed.
fn link_rate(active: &Active) -> Option<String> {
    if let Some(kbps) = active.bitrate.filter(|kbps| *kbps > 0) {
        return Some(format!("{} Mb/s", kbps / 1000));
    }
    match active.speed.filter(|speed| *speed > 0)? {
        speed if speed % 1000 == 0 => Some(format!("{} Gb/s", speed / 1000)),
        speed => Some(format!("{speed} Mb/s")),
    }
}

// ---------------------------------------------------------------- subscription

/// The always-on half: NetworkManager's signals, turned into snapshots. `open`
/// is part of the subscription's identity, so opening the popup restarts the
/// session with the popup-only reads switched on and closing it switches them
/// back off.
fn events(open: &bool) -> impl Stream<Item = Message> + use<> {
    let detailed = *open;
    cosmic::iced::stream::channel(8, async move |mut sender| {
        let mut attempt = 0usize;
        loop {
            let started = Instant::now();
            if let Err(error) = session(&mut sender, detailed).await {
                log::debug!("network: session ended: {error:#}");
            }
            let _ = sender.send(event_message(Event::Unavailable)).await;
            if started.elapsed() >= STABLE_SESSION {
                attempt = 0;
            }
            let delay = RECONNECT_BACKOFF_SECS[attempt.min(RECONNECT_BACKOFF_SECS.len() - 1)];
            attempt = attempt.saturating_add(1);
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    })
}

/// One connection's worth of snapshots. Returns when NetworkManager's bus name
/// changes owner, so the caller re-reads everything from scratch.
///
/// `detailed` is the popup's state. While the popup is shut nothing on screen
/// reads the saved profiles or the neighbourhood scan, so this session neither
/// reads them nor wakes for the signals that only touch them.
async fn session(sender: &mut Sender<Message>, detailed: bool) -> anyhow::Result<()> {
    session_on(sender, detailed, Bus::system().await?).await
}

async fn session_on(sender: &mut Sender<Message>, detailed: bool, bus: Bus) -> anyhow::Result<()> {
    // Subscribed before the ownership check, so a NetworkManager that starts
    // during the check is not missed.
    let owner = signals(
        &bus.conn,
        DBUS,
        Some(DBUS),
        Some("NameOwnerChanged"),
        Some(NM),
    )
    .await?;
    let mut owner = owner;
    if !bus.has_owner(NM).await? {
        let _ = sender.send(event_message(Event::Unavailable)).await;
        log::debug!("network: waiting for {NM} on the bus");
        loop {
            let message = owner.next().await.context("bus stream ended")??;
            if new_owner(&message).is_some_and(|owner| !owner.is_empty()) {
                break;
            }
        }
    }

    let changed = signals(
        &bus.conn,
        NM,
        Some(IF_PROPERTIES),
        Some("PropertiesChanged"),
        None,
    )
    .await?;
    let wireless = signals(&bus.conn, NM, Some(IF_WIRELESS), None, None).await?;
    let settings = signals(&bus.conn, NM, Some(IF_SETTINGS), None, None).await?;
    let mut signals = futures::stream::select_all(vec![changed, wireless, settings, owner]);

    let mut snapshot = read_snapshot(&bus, detailed).await;
    // The snapshot the bar is holding, so the next one can be measured against
    // what is actually on screen before it costs a relayout.
    let mut drawn = None;
    if !publish(sender, &mut drawn, &snapshot, detailed).await {
        return Ok(());
    }

    let mut reread = false;
    let mut dirty = false;
    let mut deadline = None;
    loop {
        // With work pending, the loop waits only for the coalescing window:
        // a scan's worth of strength updates becomes one snapshot.
        let message = if dirty {
            match next_before_deadline(
                &mut signals,
                deadline.expect("dirty snapshot has a deadline"),
            )
            .await
            {
                Ok(Some(message)) => message,
                Ok(None) => return Ok(()),
                Err(_) => {
                    if reread {
                        snapshot = read_snapshot(&bus, detailed).await;
                        reread = false;
                    } else {
                        snapshot.sort_aps();
                    }
                    dirty = false;
                    deadline = None;
                    if !publish(sender, &mut drawn, &snapshot, detailed).await {
                        return Ok(());
                    }
                    continue;
                }
            }
        } else {
            match signals.next().await {
                Some(message) => message,
                None => return Ok(()),
            }
        };

        match classify(&message?, &mut snapshot, detailed) {
            Change::Ignore => {}
            Change::Patch => dirty = true,
            Change::Reread => {
                reread = true;
                dirty = true;
            }
            // NetworkManager restarted: every object path we hold is stale.
            Change::Restart => return Ok(()),
        }
        if dirty && deadline.is_none() {
            deadline = Some(tokio::time::Instant::now() + COALESCE);
        }
    }
}

async fn next_before_deadline<S: Stream + Unpin>(
    signals: &mut S,
    deadline: tokio::time::Instant,
) -> Result<Option<S::Item>, ()> {
    // Once the first change's window ends, publish even if the signal queue
    // never empties. Giving the timer priority also bounds an always-ready burst.
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => Err(()),
        message = signals.next() => Ok(message),
    }
}

/// Hand a snapshot to the bar unless the bar would redraw the module exactly as
/// it already looks. Returns `false` once the bar has dropped the subscription.
///
/// While the popup is shut the cell is the whole module, and NetworkManager's
/// property churn keeps resolving to the same cell: a link's strength drifts
/// inside one `wifi_icon` bucket, a device republishes its bitrate, a scan
/// stamps `LastScan`. Each of those snapshots would cost a relayout and a
/// repaint of identical pixels. With the popup open every snapshot carries rows
/// the cell does not, so all of them go through.
async fn publish(
    sender: &mut Sender<Message>,
    drawn: &mut Option<Arc<Snapshot>>,
    snapshot: &Snapshot,
    detailed: bool,
) -> bool {
    if !detailed
        && drawn.as_ref().is_some_and(|last| {
            last.bar_key() == snapshot.bar_key()
                && last.subscription_keys() == snapshot.subscription_keys()
        })
    {
        return true;
    }
    let snapshot = Arc::new(snapshot.clone());
    *drawn = Some(Arc::clone(&snapshot));
    sender
        .send(event_message(Event::Snapshot(snapshot)))
        .await
        .is_ok()
}

enum Change {
    Ignore,
    /// The snapshot was updated in place; emit it.
    Patch,
    /// Re-read the snapshot from D-Bus, then emit it.
    Reread,
    Restart,
}

fn classify(message: &BusMessage, snapshot: &mut Snapshot, detailed: bool) -> Change {
    let header = message.header();
    let member = header.member().map(|member| member.as_str()).unwrap_or("");
    let path = header.path().map(|path| path.as_str()).unwrap_or("");
    match member {
        "NameOwnerChanged" => Change::Restart,
        // Neighbouring access points and saved profiles are popup-only rows.
        // With the popup shut, re-reading them would spend a GetSettings round
        // trip per profile and a GetAll per access point to build a snapshot
        // that draws the identical cell, so the signal is dropped instead.
        "AccessPointAdded" | "AccessPointRemoved" | "NewConnection" | "ConnectionRemoved" => {
            if detailed {
                Change::Reread
            } else {
                Change::Ignore
            }
        }
        "PropertiesChanged" => {
            let Ok((interface, changed, _invalidated)) =
                message
                    .body()
                    .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
            else {
                return Change::Ignore;
            };
            match interface.as_str() {
                IF_MANAGER => {
                    if changed
                        .keys()
                        .any(|key| MANAGER_KEYS.contains(&key.as_str()))
                    {
                        Change::Reread
                    } else {
                        Change::Ignore
                    }
                }
                IF_ACTIVE | IF_IP4 => Change::Reread,
                IF_AP => patch_strength(snapshot, path, &changed),
                interface if interface.starts_with(IF_DEVICE) => {
                    if changed
                        .keys()
                        .any(|key| DEVICE_KEYS.contains(&key.as_str()))
                    {
                        Change::Reread
                    } else {
                        Change::Ignore
                    }
                }
                _ => Change::Ignore,
            }
        }
        _ => Change::Ignore,
    }
}

/// Access-point strength moves constantly; patching it costs no round trips.
/// With the popup shut the access-point list is empty, so the only strength
/// this can touch is the primary link's own — and the cell draws that in
/// buckets, which is what `publish` compares.
fn patch_strength(
    snapshot: &mut Snapshot,
    path: &str,
    changed: &HashMap<String, OwnedValue>,
) -> Change {
    let Some(strength) = u8_of(changed, "Strength") else {
        return Change::Ignore;
    };
    let mut touched = false;
    if let Some(ap) = snapshot.aps.iter_mut().find(|ap| ap.path == path) {
        touched |= ap.strength != strength;
        ap.strength = strength;
    }
    if let Some(link) = snapshot
        .primary
        .as_mut()
        .and_then(|active| active.ap.as_mut())
        .filter(|link| link.path == path)
    {
        touched |= link.strength != strength;
        link.strength = strength;
    }
    if touched {
        Change::Patch
    } else {
        Change::Ignore
    }
}

/// A signal stream for one match rule, filtered by the bus.
async fn signals(
    conn: &Connection,
    sender: &str,
    interface: Option<&str>,
    member: Option<&str>,
    arg0: Option<&str>,
) -> anyhow::Result<MessageStream> {
    let mut rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(sender.to_owned())?;
    if let Some(interface) = interface {
        rule = rule.interface(interface.to_owned())?;
    }
    if let Some(member) = member {
        rule = rule.member(member.to_owned())?;
    }
    if let Some(arg0) = arg0 {
        rule = rule.add_arg(arg0.to_owned())?;
    }
    Ok(MessageStream::for_match_rule(rule.build(), conn, Some(SIGNAL_QUEUE)).await?)
}

/// Third field of `NameOwnerChanged(name, old_owner, new_owner)`.
fn new_owner(message: &BusMessage) -> Option<String> {
    message
        .body()
        .deserialize::<(String, String, String)>()
        .ok()
        .map(|(_, _, new_owner)| new_owner)
}

// ------------------------------------------------------------- popup sampling

/// `Subscription::run_with` takes a plain function pointer, so a popup-only
/// stream is boxed instead of returning an opaque type tied to the argument's
/// lifetime.
type Boxed = std::pin::Pin<Box<dyn Stream<Item = Message> + Send>>;

/// Byte counters are the one source with no push interface, so they are
/// polled — once a second, and only while the popup is on screen.
///
/// A sample that prints the same as the last is still sent: each is a slot
/// of the popup's traffic chart, which moves a step left per second whatever
/// the numbers under it say. Once a whole chart's worth of samples has read
/// the same, though, the chart is a flat line that scrolling leaves pixel for
/// pixel as it was, and the stream holds its samples back until the reading
/// changes. The module fills the slots that skipped with the held value, so
/// the chart comes out the same: an idle link costs nothing a second.
fn rate_stream(iface: &Arc<str>) -> Boxed {
    let iface = Arc::clone(iface);
    Box::pin(cosmic::iced::stream::channel(4, async move |mut sender| {
        let mut previous: Option<(Instant, u64, u64)> = None;
        let mut last: Option<(f64, f64)> = None;
        let mut repeats = 0usize;
        loop {
            if let Some((rx, tx)) = counters(&iface) {
                let now = Instant::now();
                if let Some((then, rx0, tx0)) = previous {
                    let seconds = now.duration_since(then).as_secs_f64().max(0.001);
                    let rx = rx.saturating_sub(rx0) as f64 / seconds;
                    let tx = tx.saturating_sub(tx0) as f64 / seconds;
                    repeats = match last == Some((rx, tx)) {
                        true => repeats.saturating_add(1),
                        false => 0,
                    };
                    last = Some((rx, tx));
                    let flat = repeats >= RATE_SLOTS;
                    if !flat
                        && sender
                            .send(event_message(Event::Rates { rx, tx }))
                            .await
                            .is_err()
                    {
                        return;
                    }
                }
                previous = Some((now, rx, tx));
            }
            tokio::time::sleep_until(crate::bar::beat(RATE_INTERVAL)).await;
        }
    }))
}

/// Two `read`s of a sysfs u64 each second; not worth a thread hop.
fn counters(iface: &str) -> Option<(u64, u64)> {
    let counter = |name: &str| -> Option<u64> {
        std::fs::read_to_string(format!("/sys/class/net/{iface}/statistics/{name}_bytes"))
            .ok()?
            .trim()
            .parse()
            .ok()
    };
    Some((counter("rx")?, counter("tx")?))
}

/// Opening the popup asks for a fresh scan; the results arrive as signals.
fn scan_stream(device: &Arc<str>) -> Boxed {
    let device = Arc::clone(device);
    Box::pin(cosmic::iced::stream::channel(1, async move |mut sender| {
        loop {
            if let Err(error) = request_scan(&device).await {
                log::debug!("network: RequestScan: {error:#}");
                let _ = sender
                    .send(event_message(Event::Done(Err(format!("{error:#}")))))
                    .await;
            }
            tokio::time::sleep(SCAN_INTERVAL).await;
        }
    }))
}

// ------------------------------------------------------------------ D-Bus I/O

struct Bus {
    conn: Connection,
}

impl Bus {
    async fn system() -> anyhow::Result<Self> {
        Ok(Self {
            conn: Connection::system()
                .await
                .context("connecting to the system bus")?,
        })
    }

    async fn has_owner(&self, name: &str) -> anyhow::Result<bool> {
        let dbus = zbus::fdo::DBusProxy::new(&self.conn).await?;
        Ok(dbus.name_has_owner(name.try_into()?).await?)
    }

    /// Every property of one interface in one round trip. A vanished object or
    /// an unexpected reply degrades to an empty map: a snapshot with holes in
    /// it beats no snapshot at all.
    async fn props(&self, path: &str, interface: &'static str) -> HashMap<String, OwnedValue> {
        match self.try_props(path, interface).await {
            Ok(props) => props,
            Err(error) => {
                log::debug!("network: GetAll {interface} on {path}: {error:#}");
                HashMap::new()
            }
        }
    }

    async fn try_props(
        &self,
        path: &str,
        interface: &'static str,
    ) -> anyhow::Result<HashMap<String, OwnedValue>> {
        let proxy = zbus::fdo::PropertiesProxy::builder(&self.conn)
            .destination(NM)?
            .path(path.to_owned())?
            .build()
            .await?;
        Ok(proxy.get_all(interface.try_into()?).await?)
    }

    async fn proxy(&self, path: &str, interface: &'static str) -> anyhow::Result<Proxy<'static>> {
        Ok(Proxy::new(&self.conn, NM, path.to_owned(), interface).await?)
    }
}

/// `detailed` adds the two halves only the popup shows: the saved profiles and
/// the neighbourhood scan, which cost a round trip per profile and per access
/// point. With the popup shut they stay empty, and opening it restarts the
/// session with them switched on.
async fn read_snapshot(bus: &Bus, detailed: bool) -> Snapshot {
    let manager = bus.props(NM_PATH, IF_MANAGER).await;
    let mut snapshot = Snapshot {
        state: u32_of(&manager, "State").unwrap_or(0),
        connectivity: u32_of(&manager, "Connectivity").unwrap_or(CONNECTIVITY_UNKNOWN),
        wireless_enabled: bool_of(&manager, "WirelessEnabled").unwrap_or(false),
        ..Snapshot::default()
    };

    // Devices first: the popup lists access points even when the primary
    // connection is the wired one.
    let mut devices: HashMap<String, Device> = HashMap::new();
    for path in paths_of(&manager, "Devices") {
        let props = bus.props(&path, IF_DEVICE).await;
        let device = Device {
            path: path.clone(),
            iface: string_of(&props, "Interface").unwrap_or_default(),
            kind: u32_of(&props, "DeviceType").unwrap_or(0),
            state: u32_of(&props, "State").unwrap_or(0),
        };
        if device.kind == DEVICE_WIFI && snapshot.wifi.is_none() {
            snapshot.wifi = Some(device.clone());
        }
        if device.kind == DEVICE_ETHERNET && device.state > DEVICE_UNAVAILABLE {
            snapshot.cabled = true;
        }
        devices.insert(path, device);
    }

    let primary = path_of(&manager, "PrimaryConnection").filter(|path| path != "/");
    for path in paths_of(&manager, "ActiveConnections") {
        let active = read_active(bus, &path, &devices).await;
        if primary.as_deref() == Some(path.as_str()) {
            snapshot.primary = Some(active);
        } else {
            snapshot.secondary.push(active);
        }
    }
    // A connection that is still coming up is not primary yet, but the bar
    // should say "connecting" with its name rather than "offline".
    if snapshot.primary.is_none()
        && let Some(index) = snapshot.secondary.iter().position(|active| {
            active.state == ACTIVE_ACTIVATING
                && (active.kind.starts_with("802-11-wireless")
                    || active.kind.starts_with("802-3-ethernet"))
        })
    {
        snapshot.primary = Some(snapshot.secondary.remove(index));
    }

    if detailed {
        snapshot.profiles = read_profiles(bus, &snapshot).await;
        if let Some(wifi) = snapshot.wifi.clone() {
            snapshot.aps = read_access_points(bus, &wifi, &snapshot).await;
        }
        snapshot.sort_aps();
    }
    snapshot
}

async fn read_active(bus: &Bus, path: &str, devices: &HashMap<String, Device>) -> Active {
    let props = bus.props(path, IF_ACTIVE).await;
    let device = paths_of(&props, "Devices")
        .into_iter()
        .find_map(|path| devices.get(&path).cloned())
        .unwrap_or_default();
    let mut active = Active {
        path: path.to_owned(),
        profile: path_of(&props, "Connection").unwrap_or_default(),
        id: string_of(&props, "Id").unwrap_or_default(),
        kind: string_of(&props, "Type").unwrap_or_default(),
        state: u32_of(&props, "State").unwrap_or(0),
        external: u32_of(&props, "StateFlags")
            .is_some_and(|flags| flags & ACTIVATION_EXTERNAL != 0),
        device,
        ..Active::default()
    };

    if let Some(ip4) = path_of(&props, "Ip4Config").filter(|path| path != "/") {
        active.ip4 = read_ip4(bus, &ip4).await;
    }
    if active.device.path.is_empty() {
        return active;
    }
    if active.kind.starts_with("802-11-wireless") {
        let wireless = bus.props(&active.device.path, IF_WIRELESS).await;
        active.bitrate = u32_of(&wireless, "Bitrate");
        if let Some(path) = path_of(&wireless, "ActiveAccessPoint").filter(|path| path != "/") {
            let props = bus.props(&path, IF_AP).await;
            active.ap = Some(ApLink {
                ssid: ssid_of(&props).unwrap_or_default(),
                strength: u8_of(&props, "Strength").unwrap_or(0),
                frequency: u32_of(&props, "Frequency").unwrap_or(0),
                path,
            });
        }
    } else if active.kind.starts_with("802-3-ethernet") {
        let wired = bus.props(&active.device.path, IF_WIRED).await;
        active.speed = u32_of(&wired, "Speed");
        active.carrier = bool_of(&wired, "Carrier");
    }
    active
}

async fn read_ip4(bus: &Bus, path: &str) -> Ip4 {
    let props = bus.props(path, IF_IP4).await;
    Ip4 {
        addresses: dicts_of(&props, "AddressData")
            .into_iter()
            .filter_map(|entry| {
                let address = dict_string(&entry, "address")?;
                Some(match dict_u32(&entry, "prefix") {
                    Some(prefix) => format!("{address}/{prefix}"),
                    None => address,
                })
            })
            .collect(),
        gateway: string_of(&props, "Gateway").filter(|gateway| !gateway.is_empty()),
        dns: dicts_of(&props, "NameserverData")
            .into_iter()
            .filter_map(|entry| dict_string(&entry, "address"))
            .collect(),
    }
}

async fn read_profiles(bus: &Bus, snapshot: &Snapshot) -> Vec<Profile> {
    let paths: Vec<OwnedObjectPath> = match bus.proxy(SETTINGS_PATH, IF_SETTINGS).await {
        Ok(proxy) => match proxy.call("ListConnections", &()).await {
            Ok(paths) => paths,
            Err(error) => {
                log::debug!("network: ListConnections: {error}");
                return Vec::new();
            }
        },
        Err(error) => {
            log::debug!("network: Settings proxy: {error:#}");
            return Vec::new();
        }
    };

    let mut profiles = Vec::with_capacity(paths.len());
    for path in paths {
        let path = path.as_str().to_owned();
        let Ok(proxy) = bus.proxy(&path, IF_PROFILE).await else {
            continue;
        };
        let settings: HashMap<String, HashMap<String, OwnedValue>> =
            match proxy.call("GetSettings", &()).await {
                Ok(settings) => settings,
                Err(error) => {
                    log::debug!("network: GetSettings on {path}: {error}");
                    continue;
                }
            };
        let Some(connection) = settings.get("connection") else {
            continue;
        };
        let active = snapshot
            .primary
            .iter()
            .chain(snapshot.secondary.iter())
            .find(|active| active.profile == path)
            .map(|active| active.path.clone());
        profiles.push(Profile {
            id: string_of(connection, "id").unwrap_or_else(|| path.clone()),
            kind: string_of(connection, "type").unwrap_or_default(),
            ssid: settings.get("802-11-wireless").and_then(ssid_of),
            active,
            path,
        });
    }
    profiles.sort_by(|a, b| {
        b.active
            .is_some()
            .cmp(&a.active.is_some())
            .then_with(|| a.id.to_lowercase().cmp(&b.id.to_lowercase()))
    });
    profiles
}

async fn read_access_points(bus: &Bus, wifi: &Device, snapshot: &Snapshot) -> Vec<Ap> {
    let Ok(proxy) = bus.proxy(&wifi.path, IF_WIRELESS).await else {
        return Vec::new();
    };
    let paths: Vec<OwnedObjectPath> = match proxy.call("GetAllAccessPoints", &()).await {
        Ok(paths) => paths,
        Err(error) => {
            log::debug!("network: GetAllAccessPoints: {error}");
            return Vec::new();
        }
    };
    let mut aps = Vec::with_capacity(paths.len());
    for path in paths {
        let path = path.as_str().to_owned();
        let props = bus.props(&path, IF_AP).await;
        // A hidden SSID has nothing to show and nothing to click.
        let Some(ssid) = ssid_of(&props).filter(|ssid| !ssid.is_empty()) else {
            continue;
        };
        let profile = snapshot
            .profiles
            .iter()
            .find(|profile| profile.ssid.as_deref() == Some(ssid.as_str()))
            .map(|profile| profile.path.clone());
        aps.push(Ap {
            strength: u8_of(&props, "Strength").unwrap_or(0),
            security: security(
                u32_of(&props, "Flags").unwrap_or(0),
                u32_of(&props, "WpaFlags").unwrap_or(0),
                u32_of(&props, "RsnFlags").unwrap_or(0),
            ),
            frequency: u32_of(&props, "Frequency").unwrap_or(0),
            active: snapshot.is_active_ap(&path),
            ssid,
            profile,
            path,
        });
    }
    aps
}

/// NM80211ApFlags / NM80211ApSecurityFlags, narrowed to the label a human
/// needs before clicking.
fn security(flags: u32, wpa: u32, rsn: u32) -> &'static str {
    const PRIVACY: u32 = 0x1;
    const PSK: u32 = 0x100;
    const EAP: u32 = 0x200;
    const SAE: u32 = 0x400;
    const OWE: u32 = 0x800;
    const OWE_TM: u32 = 0x1000;
    const EAP_SUITE_B: u32 = 0x2000;
    if rsn & SAE != 0 {
        "wpa3"
    } else if rsn & EAP_SUITE_B != 0 {
        "wpa3-enterprise"
    } else if (rsn | wpa) & EAP != 0 {
        "802.1x"
    } else if rsn & (OWE | OWE_TM) != 0 {
        "owe"
    } else if rsn & PSK != 0 {
        "wpa2"
    } else if wpa & PSK != 0 {
        "wpa"
    } else if flags & PRIVACY != 0 {
        "wep"
    } else {
        "open"
    }
}

/// Activate `profile` and wait for the answer that matters: NetworkManager's
/// reply only says the attempt started, so this follows the active connection
/// it created until it is up or has failed, and a failure carries NM's reason.
async fn activate(profile: String, device: String, specific: String) -> anyhow::Result<()> {
    let bus = Bus::system().await?;
    let proxy = bus.proxy(NM_PATH, IF_MANAGER).await?;
    let active: OwnedObjectPath = proxy
        .call(
            "ActivateConnection",
            &(objpath(&profile)?, objpath(&device)?, objpath(&specific)?),
        )
        .await
        .with_context(|| format!("activating {profile}"))?;
    match tokio::time::timeout(ACTIVATION_LIMIT, settle(&bus, active.as_str())).await {
        Ok(result) => result,
        Err(_) => anyhow::bail!("no answer after {}s", ACTIVATION_LIMIT.as_secs()),
    }
}

/// Follow the active connection at `path` until it is activated or gone.
async fn settle(bus: &Bus, path: &str) -> anyhow::Result<()> {
    let active = bus.proxy(path, IF_ACTIVE).await?;
    // Listen before reading the state, so a change between the two is not
    // missed; the read covers a connection that settled before the listen.
    let mut changes = active.receive_signal("StateChanged").await?;
    let state: u32 = active
        .get_property("State")
        .await
        .map_err(|_| anyhow::anyhow!("the connection failed"))?;
    if let Some(verdict) = verdict(state, None) {
        return verdict;
    }
    while let Some(change) = changes.next().await {
        let (state, reason): (u32, u32) = change.body().deserialize()?;
        if let Some(verdict) = verdict(state, Some(reason)) {
            return verdict;
        }
    }
    anyhow::bail!("the connection failed")
}

/// Whether an active connection in `state` has finished coming up, one way or
/// the other.
fn verdict(state: u32, reason: Option<u32>) -> Option<anyhow::Result<()>> {
    match state {
        ACTIVE_ACTIVATED => Some(Ok(())),
        ACTIVE_DEACTIVATING | ACTIVE_DEACTIVATED => Some(Err(anyhow::anyhow!(
            "{}",
            reason.map_or("the connection failed", failure_reason)
        ))),
        _ => None,
    }
}

/// NMActiveConnectionStateReason, as a row can say it.
fn failure_reason(reason: u32) -> &'static str {
    match reason {
        2 => "disconnected by request",
        3 => "the device disconnected",
        4 => "the VPN service stopped",
        5 => "no valid IP configuration",
        6 => "timed out connecting",
        7 => "the VPN service did not start in time",
        8 => "the VPN service failed to start",
        9 => "no password or secrets",
        10 => "login failed",
        11 => "the profile was deleted",
        12 => "a connection it depends on failed",
        13 => "the device could not be set up",
        14 => "the device went away",
        _ => "the connection failed",
    }
}

/// Save and join an open network in one call: NetworkManager fills the new
/// profile in from the access point. Followed like [`activate`], so the row
/// hears how it went rather than that it started.
async fn add_and_activate(device: String, ap: String) -> anyhow::Result<()> {
    let bus = Bus::system().await?;
    let proxy = bus.proxy(NM_PATH, IF_MANAGER).await?;
    let settings: HashMap<&str, HashMap<&str, Value<'_>>> = HashMap::new();
    let (profile, active): (OwnedObjectPath, OwnedObjectPath) = proxy
        .call(
            "AddAndActivateConnection",
            &(settings, objpath(&device)?, objpath(&ap)?),
        )
        .await
        .context("joining the network")?;
    let result = match tokio::time::timeout(ACTIVATION_LIMIT, settle(&bus, active.as_str())).await {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!(
            "no answer after {}s",
            ACTIVATION_LIMIT.as_secs()
        )),
    };
    // The profile was saved before the join was tried. Left behind after a
    // failure it would list the network as saved, and the next press would
    // retry through it instead of starting clean - so it goes, as nmcli's
    // does.
    if result.is_err() {
        let forget = async {
            bus.proxy(profile.as_str(), IF_PROFILE)
                .await?
                .call::<_, _, ()>("Delete", &())
                .await?;
            anyhow::Ok(())
        };
        if let Err(error) = forget.await {
            log::debug!("network: deleting {}: {error:#}", profile.as_str());
        }
    }
    result
}

async fn deactivate(active: String) -> anyhow::Result<()> {
    let bus = Bus::system().await?;
    let proxy = bus.proxy(NM_PATH, IF_MANAGER).await?;
    proxy
        .call::<_, _, ()>("DeactivateConnection", &(objpath(&active)?,))
        .await
        .with_context(|| format!("deactivating {active}"))?;
    Ok(())
}

async fn request_scan(device: &str) -> anyhow::Result<()> {
    let bus = Bus::system().await?;
    let proxy = bus.proxy(device, IF_WIRELESS).await?;
    let options: HashMap<String, Value<'_>> = HashMap::new();
    proxy
        .call::<_, _, ()>("RequestScan", &(options,))
        .await
        .context("requesting a wifi scan")?;
    Ok(())
}

async fn set_wireless(enabled: bool) -> anyhow::Result<()> {
    let bus = Bus::system().await?;
    let proxy = bus.proxy(NM_PATH, IF_PROPERTIES).await?;
    proxy
        .call::<_, _, ()>(
            "Set",
            &(IF_MANAGER, "WirelessEnabled", Value::Bool(enabled)),
        )
        .await
        .context("setting WirelessEnabled")?;
    Ok(())
}

fn objpath(path: &str) -> anyhow::Result<ObjectPath<'static>> {
    ObjectPath::try_from(path.to_owned()).with_context(|| format!("bad object path {path}"))
}

// ------------------------------------------------------- D-Bus value plumbing

/// Unwrap nested variants, so a `v` inside a `a{sv}` reads like the value it
/// carries.
fn peel<'a>(value: &'a Value<'a>) -> &'a Value<'a> {
    match value {
        Value::Value(inner) => peel(inner),
        other => other,
    }
}

fn property<'a>(props: &'a HashMap<String, OwnedValue>, key: &str) -> Option<&'a Value<'a>> {
    props.get(key).map(|value| peel(value))
}

fn u32_of(props: &HashMap<String, OwnedValue>, key: &str) -> Option<u32> {
    match property(props, key)? {
        Value::U32(value) => Some(*value),
        Value::I32(value) => u32::try_from(*value).ok(),
        Value::U16(value) => Some(u32::from(*value)),
        Value::U8(value) => Some(u32::from(*value)),
        Value::U64(value) => u32::try_from(*value).ok(),
        _ => None,
    }
}

fn u8_of(props: &HashMap<String, OwnedValue>, key: &str) -> Option<u8> {
    match property(props, key)? {
        Value::U8(value) => Some(*value),
        Value::U32(value) => u8::try_from(*value).ok(),
        Value::I32(value) => u8::try_from(*value).ok(),
        _ => None,
    }
}

fn bool_of(props: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    match property(props, key)? {
        Value::Bool(value) => Some(*value),
        _ => None,
    }
}

fn string_of(props: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    match property(props, key)? {
        Value::Str(value) => Some(value.as_str().to_owned()),
        Value::ObjectPath(value) => Some(value.as_str().to_owned()),
        _ => None,
    }
}

fn path_of(props: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    match property(props, key)? {
        Value::ObjectPath(value) => Some(value.as_str().to_owned()),
        Value::Str(value) => Some(value.as_str().to_owned()),
        _ => None,
    }
}

fn paths_of(props: &HashMap<String, OwnedValue>, key: &str) -> Vec<String> {
    let Some(Value::Array(array)) = property(props, key) else {
        return Vec::new();
    };
    array
        .inner()
        .iter()
        .filter_map(|value| match peel(value) {
            Value::ObjectPath(path) => Some(path.as_str().to_owned()),
            Value::Str(path) => Some(path.as_str().to_owned()),
            _ => None,
        })
        .collect()
}

/// `ay` SSID, which is bytes and not guaranteed to be UTF-8.
fn ssid_of(props: &HashMap<String, OwnedValue>) -> Option<String> {
    let Value::Array(array) = property(props, "Ssid").or_else(|| property(props, "ssid"))? else {
        return None;
    };
    let bytes: Vec<u8> = array
        .inner()
        .iter()
        .filter_map(|value| match peel(value) {
            Value::U8(byte) => Some(*byte),
            _ => None,
        })
        .collect();
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The `a{sv}` entries of an `aa{sv}` property, flattened to owned pairs so
/// callers do not have to juggle zvariant lifetimes.
fn dicts_of(props: &HashMap<String, OwnedValue>, key: &str) -> Vec<Vec<(String, OwnedValue)>> {
    let Some(Value::Array(array)) = property(props, key) else {
        return Vec::new();
    };
    array
        .inner()
        .iter()
        .filter_map(|value| match peel(value) {
            Value::Dict(dict) => Some(
                dict.iter()
                    .filter_map(|(key, value)| {
                        let key = match peel(key) {
                            Value::Str(key) => key.as_str().to_owned(),
                            _ => return None,
                        };
                        let value = OwnedValue::try_from(peel(value).try_clone().ok()?).ok()?;
                        Some((key, value))
                    })
                    .collect(),
            ),
            _ => None,
        })
        .collect()
}

fn dict_string(entry: &[(String, OwnedValue)], key: &str) -> Option<String> {
    entry
        .iter()
        .find(|(name, _)| name == key)
        .and_then(|(_, value)| match peel(value) {
            Value::Str(value) => Some(value.as_str().to_owned()),
            _ => None,
        })
}

fn dict_u32(entry: &[(String, OwnedValue)], key: &str) -> Option<u32> {
    entry
        .iter()
        .find(|(name, _)| name == key)
        .and_then(|(_, value)| match peel(value) {
            Value::U32(value) => Some(*value),
            Value::I32(value) => u32::try_from(*value).ok(),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_activation_settles_only_when_it_is_up_or_gone() {
        assert!(verdict(ACTIVE_ACTIVATING, None).is_none());
        assert!(matches!(verdict(ACTIVE_ACTIVATED, None), Some(Ok(()))));
        let failure = verdict(ACTIVE_DEACTIVATED, Some(9)).unwrap().unwrap_err();
        assert_eq!(failure.to_string(), "no password or secrets");
        let unknown = verdict(ACTIVE_DEACTIVATING, Some(999))
            .unwrap()
            .unwrap_err();
        assert_eq!(unknown.to_string(), "the connection failed");
    }

    #[test]
    fn a_join_answers_in_its_own_row_and_survives_a_close_while_pending() {
        let mut state = State::default();
        let _ = state.update(Event::Activate {
            profile: "/profile/1".into(),
            device: "/device/1".into(),
            specific: "/ap/7".into(),
            row: Row::Nearby("home".into()),
        });
        let attempt = state.attempt.as_ref().unwrap();
        assert_eq!(attempt.row, Row::Nearby("home".into()));
        assert!(attempt.outcome.is_pending());
        let first = attempt.id;

        // A second press replaces it; the first one's late answer is not the
        // second's.
        let _ = state.update(Event::Activate {
            profile: "/profile/2".into(),
            device: "/device/1".into(),
            specific: "/ap/9".into(),
            row: Row::Nearby("cafe".into()),
        });
        let second = state.attempt.as_ref().unwrap().id;
        let _ = state.update(Event::Settled {
            attempt: first,
            result: Ok(()),
        });
        assert!(state.attempt.as_ref().unwrap().outcome.is_pending());

        let _ = state.update(Event::Closed);
        assert!(state.attempt.is_some(), "a pending join outlives the popup");
        let _ = state.update(Event::Settled {
            attempt: second,
            result: Err("no password or secrets".into()),
        });
        assert_eq!(
            state.attempt.as_ref().unwrap().outcome,
            Outcome::Failed("no password or secrets".into())
        );
        let _ = state.update(Event::Closed);
        assert!(
            state.attempt.is_none(),
            "a settled answer goes with the popup"
        );
    }

    #[test]
    fn a_success_is_dropped_only_when_nobody_is_there_to_see_it() {
        let mut state = State::default();
        let _ = state.update(Event::Activate {
            profile: "/profile/1".into(),
            device: "/".into(),
            specific: "/".into(),
            row: Row::Saved("/profile/1".into()),
        });
        let id = state.attempt.as_ref().unwrap().id;
        let _ = state.update(Event::Closed);
        let _ = state.update(Event::Settled {
            attempt: id,
            result: Ok(()),
        });
        assert!(state.attempt.is_none());

        // Reopened before it answered: someone is watching again.
        let _ = state.update(Event::Activate {
            profile: "/profile/1".into(),
            device: "/".into(),
            specific: "/".into(),
            row: Row::Saved("/profile/1".into()),
        });
        let id = state.attempt.as_ref().unwrap().id;
        let _ = state.update(Event::Closed);
        let _ = state.update(Event::Opened);
        let _ = state.update(Event::Settled {
            attempt: id,
            result: Ok(()),
        });
        assert_eq!(
            state.attempt.as_ref().unwrap().outcome,
            Outcome::Succeeded("connected")
        );
    }

    #[test]
    fn a_disconnect_answers_in_the_profile_row() {
        let mut state = State::default();
        let _ = state.update(Event::Deactivate {
            active: "/active/3".into(),
            profile: "/profile/1".into(),
        });
        let attempt = state.attempt.as_ref().unwrap();
        assert_eq!(attempt.row, Row::Saved("/profile/1".into()));
        let id = attempt.id;
        let _ = state.update(Event::Settled {
            attempt: id,
            result: Ok(()),
        });
        assert_eq!(
            state.attempt.as_ref().unwrap().outcome,
            Outcome::Succeeded("disconnected")
        );
    }

    struct NetworkManagerFixture(Arc<std::sync::atomic::AtomicU32>);

    #[zbus::interface(name = "org.freedesktop.NetworkManager")]
    impl NetworkManagerFixture {
        #[zbus(property)]
        fn state(&self) -> u32 {
            self.0.load(std::sync::atomic::Ordering::Acquire)
        }
    }

    #[tokio::test]
    async fn an_always_ready_signal_queue_cannot_overrun_its_coalescing_deadline() {
        let mut signals = futures::stream::repeat(());
        assert!(
            next_before_deadline(
                &mut signals,
                tokio::time::Instant::now() - Duration::from_millis(1)
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn sustained_network_changes_publish_before_the_signal_burst_ends() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut daemon = tokio::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .await
            .unwrap();
        let state = Arc::new(std::sync::atomic::AtomicU32::new(20));
        let service = zbus::connection::Builder::address(address.trim())
            .unwrap()
            .name(NM)
            .unwrap()
            .serve_at(NM_PATH, NetworkManagerFixture(state.clone()))
            .unwrap()
            .build()
            .await
            .unwrap();
        let conn = zbus::connection::Builder::address(address.trim())
            .unwrap()
            .build()
            .await
            .unwrap();
        let (mut sender, mut receiver) = cosmic::iced::futures::channel::mpsc::channel(8);
        let worker = tokio::spawn(async move { session_on(&mut sender, true, Bus { conn }).await });
        let initial = tokio::time::timeout(Duration::from_secs(2), receiver.next())
            .await
            .unwrap();
        assert!(
            matches!(initial, Some(Message::Module(ModuleEvent::Network(Event::Snapshot(snapshot)))) if snapshot.state == 20)
        );
        let flood = tokio::spawn(async move {
            for count in 0..60 {
                let current = if count % 2 == 0 { 60 } else { 70 };
                state.store(current, std::sync::atomic::Ordering::Release);
                service
                    .emit_signal(
                        None::<&str>,
                        NM_PATH,
                        IF_PROPERTIES,
                        "PropertiesChanged",
                        &(
                            IF_MANAGER,
                            HashMap::from([("State".to_owned(), OwnedValue::from(current))]),
                            Vec::<String>::new(),
                        ),
                    )
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let update = tokio::time::timeout(Duration::from_millis(450), receiver.next()).await;
        flood.abort();
        worker.abort();
        assert!(
            matches!(update, Ok(Some(Message::Module(ModuleEvent::Network(Event::Snapshot(snapshot))))) if matches!(snapshot.state, 60 | 70))
        );
        daemon.kill().await.unwrap();
        daemon.wait().await.unwrap();
    }

    fn ap(path: &str, strength: u8, active: bool) -> Ap {
        Ap {
            path: path.into(),
            ssid: "Home".into(),
            strength,
            security: "wpa2",
            frequency: 2412,
            active,
            profile: Some("/profile".into()),
        }
    }

    #[test]
    fn deduplication_keeps_the_connected_bssid_even_when_a_sibling_is_stronger() {
        let mut snapshot = Snapshot {
            aps: vec![ap("/connected", 40, true), ap("/stronger", 80, false)],
            ..Snapshot::default()
        };
        snapshot.sort_aps();
        assert_eq!(snapshot.aps.len(), 1);
        assert_eq!(snapshot.aps[0].path, "/connected");
        assert!(snapshot.aps[0].active);
    }

    #[test]
    fn deduplication_keeps_the_strongest_bssid_for_an_unconnected_network() {
        let mut snapshot = Snapshot {
            aps: vec![ap("/weak", 40, false), ap("/strong", 80, false)],
            ..Snapshot::default()
        };
        snapshot.sort_aps();
        assert_eq!(snapshot.aps[0].path, "/strong");
    }

    fn named(ssid: &str, strength: u8, profile: Option<&str>) -> Ap {
        Ap {
            path: format!("/ap/{ssid}/{strength}"),
            ssid: ssid.into(),
            strength,
            security: "wpa2",
            frequency: 5180,
            active: false,
            profile: profile.map(Into::into),
        }
    }

    fn profile(path: &str, kind: &str, ssid: Option<&str>) -> Profile {
        Profile {
            path: path.into(),
            id: path.trim_start_matches('/').into(),
            kind: kind.into(),
            ssid: ssid.map(Into::into),
            active: None,
        }
    }

    #[test]
    fn the_connected_network_leads_then_saved_ones_then_the_rest_by_strength() {
        let mut snapshot = Snapshot {
            aps: vec![
                named("stranger", 90, None),
                named("weak-saved", 20, Some("/weak")),
                named("other", 50, None),
                named("strong-saved", 70, Some("/strong")),
                Ap {
                    active: true,
                    ..named("home", 10, Some("/home"))
                },
            ],
            ..Snapshot::default()
        };
        snapshot.sort_aps();
        let order: Vec<_> = snapshot.aps.iter().map(|ap| ap.ssid.as_str()).collect();
        assert_eq!(
            order,
            ["home", "strong-saved", "weak-saved", "stranger", "other"]
        );
    }

    /// A machine on "home" over Wi-Fi with every kind of saved profile.
    fn sorted_out() -> Snapshot {
        Snapshot {
            wireless_enabled: true,
            wifi: Some(Device::default()),
            primary: Some(Active {
                profile: "/home".into(),
                kind: "802-11-wireless".into(),
                ap: Some(ApLink {
                    ssid: "home".into(),
                    ..ApLink::default()
                }),
                ..Active::default()
            }),
            aps: vec![
                named("home", 80, Some("/home")),
                named("cafe", 60, Some("/cafe")),
                named("stranger", 40, None),
            ],
            profiles: vec![
                profile("/home", "802-11-wireless", Some("home")),
                profile("/cafe", "802-11-wireless", Some("cafe")),
                profile("/cabin", "802-11-wireless", Some("cabin")),
                profile("/lan", "802-3-ethernet", None),
                profile("/tailscale0", "tun", None),
                profile("/work", "wireguard", None),
                profile("/lo", "loopback", None),
                profile("/br0", "bridge", None),
                Profile {
                    active: Some("/active/docker0".into()),
                    ..profile("/docker0", "bridge", None)
                },
            ],
            secondary: vec![Active {
                path: "/active/docker0".into(),
                profile: "/docker0".into(),
                kind: "bridge".into(),
                external: true,
                ..Active::default()
            }],
            ..Snapshot::default()
        }
    }

    fn paths<'a>(profiles: &[&'a Profile]) -> Vec<&'a str> {
        profiles
            .iter()
            .map(|profile| profile.path.as_str())
            .collect()
    }

    #[test]
    fn every_profile_lands_in_one_place_and_the_hero_in_none() {
        let snapshot = sorted_out();
        let lists = snapshot.lists();
        let networks: Vec<_> = lists.networks.iter().map(|ap| ap.ssid.as_str()).collect();
        // The hero shows "home", and "cafe" is its network's row.
        assert_eq!(networks, ["cafe", "stranger"]);
        assert_eq!(paths(&lists.tunnels), ["/tailscale0", "/work"]);
        // No cable: the wired profile folds away with what is out of range.
        // docker's bridge is NetworkManager's mirror of a device it does not
        // run, so it is nowhere; a bridge the user made is folded.
        assert!(lists.wired.is_empty());
        assert_eq!(paths(&lists.saved), ["/cabin", "/lan", "/br0"]);
    }

    #[test]
    fn a_cable_brings_the_wired_profiles_out_of_the_fold() {
        let snapshot = Snapshot {
            cabled: true,
            ..sorted_out()
        };
        let lists = snapshot.lists();
        assert_eq!(paths(&lists.wired), ["/lan"]);
        assert_eq!(paths(&lists.saved), ["/cabin", "/br0"]);
    }

    #[test]
    fn with_the_radio_off_no_network_is_listed_in_range_or_out() {
        let snapshot = Snapshot {
            wireless_enabled: false,
            ..sorted_out()
        };
        let lists = snapshot.lists();
        assert!(lists.networks.is_empty());
        assert_eq!(paths(&lists.saved), ["/lan", "/br0"]);
    }

    #[test]
    fn a_repeated_press_is_dropped_while_the_first_is_out() {
        let mut state = State::default();
        let join = || Event::Activate {
            profile: "/cafe".into(),
            device: "/device/1".into(),
            specific: "/ap/3".into(),
            row: Row::Nearby("cafe".into()),
        };
        let _ = state.update(join());
        let first = state.attempt.as_ref().unwrap().id;
        // The row stays pressable for the keyboard's sake; a second press,
        // from it or from the profile's saved row, is the same request.
        let _ = state.update(join());
        let _ = state.update(Event::Activate {
            profile: "/cafe".into(),
            device: "/".into(),
            specific: "/".into(),
            row: Row::Saved("/cafe".into()),
        });
        assert_eq!(state.attempt.as_ref().unwrap().id, first);

        // Leaving is not a repeat of joining: it is how a hung join ends.
        let _ = state.update(Event::Deactivate {
            active: "/active/1".into(),
            profile: "/cafe".into(),
        });
        let leaving = state.attempt.as_ref().unwrap().id;
        assert_ne!(leaving, first);
        let _ = state.update(Event::Deactivate {
            active: "/active/1".into(),
            profile: "/cafe".into(),
        });
        assert_eq!(state.attempt.as_ref().unwrap().id, leaving);

        // A network nothing is saved for has only its row to go by.
        let open = || Event::Join {
            device: "/device/1".into(),
            ap: "/ap/9".into(),
            ssid: "library".into(),
        };
        let _ = state.update(open());
        let library = state.attempt.as_ref().unwrap().id;
        let _ = state.update(open());
        assert_eq!(state.attempt.as_ref().unwrap().id, library);
        let _ = state.update(Event::Settled {
            attempt: library,
            result: Err("the connection failed".into()),
        });
        // Answered: pressing again is a retry, not a repeat.
        let _ = state.update(open());
        assert_ne!(state.attempt.as_ref().unwrap().id, library);
    }

    #[test]
    fn a_sample_queued_before_the_close_does_not_land_after_it() {
        let mut state = State::default();
        let _ = state.update(Event::Opened);
        let _ = state.update(Event::Rates { rx: 5.0, tx: 1.0 });
        let _ = state.update(Event::Closed);
        let _ = state.update(Event::Rates { rx: 7.0, tx: 2.0 });
        assert!(state.rates.is_none() && state.rx.all().is_empty());
    }

    #[test]
    fn rows_hold_their_place_while_strength_wobbles_inside_a_glyph_level() {
        let mut snapshot = Snapshot {
            aps: vec![named("beta", 74, None), named("alpha", 51, None)],
            ..Snapshot::default()
        };
        snapshot.sort_aps();
        let order = |snapshot: &Snapshot| -> Vec<String> {
            snapshot.aps.iter().map(|ap| ap.ssid.clone()).collect()
        };
        assert_eq!(order(&snapshot), ["alpha", "beta"]);
        snapshot.aps[0].strength = 60;
        snapshot.aps[1].strength = 52;
        snapshot.sort_aps();
        assert_eq!(order(&snapshot), ["alpha", "beta"]);
        // Crossing into another glyph is a visible reason to move.
        snapshot.aps[1].strength = 80;
        snapshot.sort_aps();
        assert_eq!(order(&snapshot), ["beta", "alpha"]);
    }

    #[test]
    fn the_folds_and_the_traffic_start_over_with_each_opening() {
        let mut state = State::default();
        let _ = state.update(Event::Opened);
        let _ = state.update(Event::Details);
        let _ = state.update(Event::More);
        let _ = state.update(Event::Rates {
            rx: 1_000.0,
            tx: 10.0,
        });
        assert!(state.details && state.more);
        assert_eq!(state.rx.all(), [1_000.0]);
        let _ = state.update(Event::Closed);
        assert!(!state.details && !state.more);
        assert!(state.rates.is_none());
        assert!(state.rx.all().is_empty() && state.tx.all().is_empty());
    }

    #[test]
    fn a_captive_portal_is_not_mistaken_for_no_internet() {
        let up = Active {
            state: ACTIVE_ACTIVATED,
            ..Active::default()
        };
        let health = |connectivity| {
            Snapshot {
                connectivity,
                ..Snapshot::default()
            }
            .health(&up)
        };
        assert_eq!(health(CONNECTIVITY_FULL), Health::Online);
        assert_eq!(health(CONNECTIVITY_UNKNOWN), Health::Online);
        assert_eq!(health(2), Health::Portal);
        assert_eq!(health(1), Health::Offline);
        let coming = Active {
            state: ACTIVE_ACTIVATING,
            ..Active::default()
        };
        assert_eq!(Snapshot::default().health(&coming), Health::Connecting);
        let going = Active {
            state: ACTIVE_DEACTIVATING,
            ..Active::default()
        };
        assert_eq!(Snapshot::default().health(&going), Health::Disconnecting);
    }

    fn on(iface: &str) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            primary: Some(Active {
                device: Device {
                    iface: iface.into(),
                    ..Device::default()
                },
                ..Active::default()
            }),
            ..Snapshot::default()
        })
    }

    #[test]
    fn the_chart_starts_over_when_the_sampled_link_changes() {
        let mut state = State::default();
        let _ = state.update(Event::Opened);
        let _ = state.update(Event::Snapshot(on("wlan0")));
        let _ = state.update(Event::Rates { rx: 5.0, tx: 1.0 });
        // A snapshot of the same link keeps the chart going.
        let _ = state.update(Event::Snapshot(on("wlan0")));
        assert_eq!(state.rx.all(), [5.0]);
        let _ = state.update(Event::Snapshot(on("enp9s0")));
        assert!(state.rx.all().is_empty() && state.rates.is_none());
    }

    #[test]
    fn a_disconnect_reports_wherever_the_network_is_drawn_next() {
        let mut state = State::default();
        let _ = state.update(Event::Deactivate {
            active: "/active/1".into(),
            profile: "/home".into(),
        });
        // Left, the network is a row of the list again, keyed by its name.
        let rows = [Row::Nearby("home"), Row::Saved("/home")];
        assert!(state.attempt_from(&rows).is_some());
        assert!(state.attempt_from(&[Row::Nearby("home")]).is_none());
    }

    #[test]
    fn link_rates_read_as_the_device_reports_them() {
        let wifi = Active {
            bitrate: Some(866_700),
            ..Active::default()
        };
        assert_eq!(link_rate(&wifi).as_deref(), Some("866 Mb/s"));
        let gigabit = Active {
            speed: Some(1000),
            ..Active::default()
        };
        assert_eq!(link_rate(&gigabit).as_deref(), Some("1 Gb/s"));
        let fast = Active {
            speed: Some(2500),
            ..Active::default()
        };
        assert_eq!(link_rate(&fast).as_deref(), Some("2500 Mb/s"));
        assert_eq!(link_rate(&Active::default()), None);
    }

    #[test]
    fn secondary_wifi_connection_is_still_active_when_ethernet_is_primary() {
        let snapshot = Snapshot {
            primary: Some(Active {
                kind: "802-3-ethernet".into(),
                ..Active::default()
            }),
            secondary: vec![Active {
                ap: Some(ApLink {
                    path: "/wifi".into(),
                    ..ApLink::default()
                }),
                ..Active::default()
            }],
            ..Snapshot::default()
        };
        assert!(snapshot.is_active_ap("/wifi"));
        assert!(!snapshot.is_active_ap("/other"));
    }
}
