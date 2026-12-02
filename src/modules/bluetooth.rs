//! BlueZ module: adapter state, connected devices and their batteries.
//!
//! Push driven. One system-bus connection reads the whole BlueZ object tree
//! once through `org.freedesktop.DBus.ObjectManager`, then keeps it current
//! from signals: `InterfacesAdded`/`InterfacesRemoved` as devices appear and
//! vanish, and `PropertiesChanged` on `org.bluez.Adapter1` (`Powered`,
//! `Discovering`), `org.bluez.Device1` (`Connected`, `Name`, `Paired`, …) and
//! `org.bluez.Battery1` (`Percentage`). Nothing polls, nothing shells out to
//! `bluetoothctl`, and no property is read twice: every update is applied to
//! the tree in memory.
//!
//! While any client is discovering, every device in range readvertises its
//! RSSI and manufacturer data several times a second, and decoding that stream
//! was most of what the bar did at rest. So with the popup shut and a scan
//! running, `PropertiesChanged` is only asked of the objects the cell can
//! draw, the adapter and devices that are paired or connected, and
//! path-scoped match rules leave the rest at the bus. Without a scan the tree
//! is quiet and all of it is heard.
//!
//! Mutations (`Connect`, `Disconnect`, `Pair`, `Powered`, discovery) go out on
//! a cached connection that lives as long as the bar, because BlueZ stops a
//! discovery session as soon as the client that started it disconnects. The
//! bar's own discovery session belongs to the popup: opening it starts one
//! unless a device is connected, and closing it stops the scan.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use cosmic::Element;
use cosmic::app::Task;
use cosmic::iced::futures::stream::{AbortHandle, Abortable, SelectAll, abortable};
use cosmic::iced::futures::{SinkExt, Stream, StreamExt, channel::mpsc::Sender};
use cosmic::iced::advanced::widget::{Operation, Tree, tree};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use cosmic::iced::{Alignment, Length, Rectangle, Size, Subscription, Vector};
use cosmic::widget;
use zbus::message::{Message as BusMessage, Type as MessageType};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream, Proxy};

use crate::bar::Message;
use crate::modules::{Ctx, ModuleEvent};
use crate::popup::{self, Card, Chip, Outcome};
use crate::theme::{Island, Palette};

/// waybar drew `#bluetooth` on the `@tray` (mantle) background.
pub const ISLAND: Island = Island::Join;

const BLUEZ: &str = "org.bluez";
const IF_ADAPTER: &str = "org.bluez.Adapter1";
const IF_DEVICE: &str = "org.bluez.Device1";
const IF_BATTERY: &str = "org.bluez.Battery1";
const IF_OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const IF_PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const DBUS: &str = "org.freedesktop.DBus";

/// Glyphs. The four state icons are exactly the ones
/// `~/.config/waybar/modules/bluetooth.jsonc` used; the rest are verified
/// against the CommitMono Nerd Font cmap.
const ICON_BLUETOOTH: &str = "\u{f00af}";
const ICON_ON: &str = "\u{f00b0}";
const ICON_CONNECTED: &str = "\u{f00b1}";
const ICON_OFF: &str = "\u{f00b2}";
const ICON_HEADPHONES: &str = "\u{f02cb}";
const ICON_HEADSET: &str = "\u{f02ce}";
const ICON_SPEAKER: &str = "\u{f04c3}";
const ICON_KEYBOARD: &str = "\u{f030c}";
const ICON_MOUSE: &str = "\u{f037d}";
const ICON_GAMEPAD: &str = "\u{f0297}";
const ICON_PHONE: &str = "\u{f011c}";
const ICON_COMPUTER: &str = "\u{f0322}";
const ICON_DISPLAY: &str = "\u{f0379}";
const ICON_PRINTER: &str = "\u{f042a}";
const ICON_WATCH: &str = "\u{f0589}";
const ICON_TABLET: &str = "\u{f04f6}";
const ICON_CAMERA: &str = "\u{f0100}";
const ICON_PLAYER: &str = "\u{f075a}";
const ICON_SEARCH: &str = "\u{f0349}";
const ICON_STOP: &str = "\u{f0156}";

/// Longest device name a popup row keeps before the pixels run out. The row
/// cuts at its own width; this only bounds the work for a name that is
/// absurdly long, as an advertised one can be.
const NAME_LIMIT: usize = 48;
/// Width of a device row's battery meter: enough to read a quarter from a
/// half at a glance, small enough to sit beside the percentage it draws.
const BATTERY_METER: f32 = 22.0;
/// A discovery session emits a signal per advertisement; coalesce the burst.
const COALESCE: Duration = Duration::from_millis(180);
/// Enough room for a discovery burst while the tree is being read.
const SIGNAL_QUEUE: usize = 256;
/// Reconnect ladder for a bluetoothd that is down or restarting.
const RECONNECT_BACKOFF_SECS: [u64; 5] = [1, 2, 5, 10, 30];
/// A session that lasted this long was healthy: the next failure starts the
/// ladder over instead of inheriting an old outage's delay.
const STABLE_SESSION: Duration = Duration::from_secs(60);

/// Battery levels that mirror the waybar CSS meanings (warning, critical).
const BATTERY_CRITICAL: u8 = 20;
const BATTERY_WARNING: u8 = 35;

#[derive(Debug, Clone)]
pub enum Event {
    Snapshot(Arc<Snapshot>),
    /// BlueZ is gone or unreachable; the subscriber is retrying.
    Unavailable {
        /// BlueZ's discovery sessions went with it: the daemon left the bus
        /// or restarted, or the bar's connection to the bus closed. A session
        /// that failed for any other reason - a tree read or a match rule
        /// refused - leaves the bar's connection, and its scan, running.
        scan_ended: bool,
    },
    SetPowered(bool),
    /// Flip the adapter's power, whichever way it is set right now.
    TogglePowered,
    SetDiscovering(bool),
    /// `StartDiscovery` answered.
    Started(Result<(), String>),
    /// The popup came on screen.
    Opened,
    /// The popup left the screen.
    Closed,
    Connect(String),
    Disconnect(String),
    Pair(String),
    /// Pairing that needs a PIN prompt belongs in a TUI.
    Terminal(crate::programs::Terminal),
    /// An adapter call answered.
    Done {
        /// Object path the call was made on, so the switch stops being busy.
        subject: Option<String>,
        result: Result<(), String>,
    },
    /// A device row's call answered: see [`Attempt`].
    Settled {
        device: String,
        result: Result<(), String>,
    },
}

#[derive(Debug, Default)]
pub struct State {
    snapshot: Option<Arc<Snapshot>>,
    available: bool,
    /// The adapter, while a power change is in flight: the switch goes inert
    /// and the header says which way it is going.
    busy: Option<String>,
    /// The last connect, disconnect or pairing pressed in a device row.
    attempt: Option<Attempt>,
    /// The last adapter call that failed. A device's failure is its row's.
    error: Option<String>,
    /// The bar's own BlueZ discovery session. Only a session of its own is
    /// the bar's to stop: discovery is shared between clients, and another
    /// one's scan is not undone by closing a popup.
    scan: Scan,
    /// The popup is on screen: the adapter powering on under it starts the
    /// scan opening it would have.
    open: bool,
}

/// Where the bar's discovery session is. BlueZ gives a client one session,
/// and a stop that reaches it while the start is still being answered is
/// refused, so a start in flight is a state of its own: closing and opening
/// the popup again inside that window changes what its answer should do
/// instead of sending a second start that BlueZ would refuse.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Scan {
    #[default]
    Off,
    /// `StartDiscovery` is out. `keep` says whether the session is still
    /// wanted once it answers, or is to be stopped straight away.
    Starting { keep: bool },
    On,
}

/// A call started from one device row, so its answer lands in that row
/// instead of in a footer the eye has to go looking for.
#[derive(Debug)]
struct Attempt {
    /// Object path of the device. A second row pressed before the first one
    /// answered takes the slot over, and the first one's late answer, which
    /// no longer matches, is dropped.
    device: String,
    /// Pending while the call is out, failed if it was refused. Success
    /// clears the attempt: the row turning accent, or moving up into the
    /// connected devices, already says it worked.
    outcome: Outcome,
}

/// The BlueZ object tree, reduced to what the module renders.
#[derive(Debug, Default, Clone)]
pub struct Snapshot {
    adapter: Option<Adapter>,
    devices: Vec<Device>,
}

#[derive(Debug, Default, Clone)]
struct Adapter {
    path: String,
    alias: String,
    address: String,
    powered: bool,
    discovering: bool,
}

#[derive(Debug, Default, Clone)]
struct Device {
    path: String,
    address: String,
    name: String,
    icon: Option<String>,
    connected: bool,
    paired: bool,
    battery: Option<u8>,
}

impl State {
    /// BlueZ pushes everything this module needs, but the popup reads far more
    /// of the tree than the cell does: every device in range, its pairing
    /// state, its kind and its name. `open` is part of
    /// the subscription's identity, so opening the popup restarts the session
    /// with those changes emitted again and closing it drops them.
    pub fn subscription(&self, open: bool) -> Subscription<Message> {
        Subscription::run_with(open, events)
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Snapshot(snapshot) => {
                let powered = |snapshot: Option<&Snapshot>| {
                    snapshot
                        .and_then(|snapshot| snapshot.adapter.as_ref())
                        .is_some_and(|adapter| adapter.powered)
                };
                let connected =
                    |snapshot: Option<&Snapshot>| snapshot.is_some_and(|s| s.connected().next().is_some());
                let before = self.snapshot.as_deref().filter(|_| self.available);
                let (was_powered, was_connected) = (powered(before), connected(before));
                let (powered, connected) = (powered(Some(&snapshot)), connected(Some(&snapshot)));
                self.snapshot = Some(snapshot);
                self.available = true;
                if !powered {
                    // Powering the adapter off, or losing it, ends every
                    // discovery session on it, the bar's included.
                    self.ended();
                    Task::none()
                } else if connected && !was_connected {
                    // A device connected: one paired from the nearby list, or a
                    // headset that came back on its own. The scan that found it
                    // has done its job, and goes on to cost its link the
                    // dropouts `Opened` avoids.
                    self.update(Event::SetDiscovering(false))
                } else if !was_powered && self.open {
                    // Switched on under an open popup: it scans as though it
                    // had just opened.
                    self.update(Event::Opened)
                } else {
                    Task::none()
                }
            }
            Event::Unavailable { scan_ended } => {
                self.available = false;
                self.busy = None;
                // BlueZ ends a session with the client or daemon behind it.
                // Otherwise the scan is still the bar's, and still the popup's
                // to stop when it closes.
                if scan_ended {
                    self.ended();
                }
                Task::none()
            }
            Event::SetPowered(powered) => match self.adapter_path() {
                Some(adapter) => {
                    self.busy = Some(adapter.clone());
                    self.error = None;
                    mutate(adapter.clone(), async move {
                        set_property(&adapter, IF_ADAPTER, "Powered", Value::Bool(powered)).await
                    })
                }
                None => Task::none(),
            },
            Event::TogglePowered => {
                let powered = self
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.adapter.as_ref())
                    .map(|adapter| adapter.powered);
                match powered {
                    Some(powered) => self.update(Event::SetPowered(!powered)),
                    None => Task::none(),
                }
            }
            // Discovery leaves `busy` alone: the popup starts a scan as it
            // opens, and the power switch going inert for that round trip
            // would take the keyboard focus off it for nothing.
            Event::SetDiscovering(true) => match (self.scan, self.adapter_path()) {
                (Scan::Off, Some(adapter)) => {
                    self.error = None;
                    self.scan = Scan::Starting { keep: true };
                    Task::future(async move {
                        let result = call(&adapter, IF_ADAPTER, "StartDiscovery").await;
                        cosmic::Action::App(event_message(Event::Started(
                            result.map_err(|error| format!("{error:#}")),
                        )))
                    })
                }
                (Scan::Starting { .. }, _) => {
                    self.scan = Scan::Starting { keep: true };
                    Task::none()
                }
                _ => Task::none(),
            },
            Event::SetDiscovering(false) => match self.scan {
                Scan::On => {
                    self.scan = Scan::Off;
                    self.stop_scan()
                }
                // The answer to the start stops what it started.
                Scan::Starting { .. } => {
                    self.scan = Scan::Starting { keep: false };
                    Task::none()
                }
                Scan::Off => Task::none(),
            },
            Event::Started(result) => {
                let keep = match self.scan {
                    Scan::Starting { keep } => keep,
                    // The adapter or the daemon went away while the call was
                    // out, and the session with them.
                    _ => return Task::none(),
                };
                // BlueZ calls a second start from a client that already has
                // a session "in progress": the session exists either way.
                let started = match result {
                    Ok(()) => true,
                    Err(error) if error.contains("InProgress") => true,
                    Err(error) => {
                        self.scan = Scan::Off;
                        self.error = Some(explain(&error));
                        false
                    }
                };
                match (started, keep) {
                    (true, true) => {
                        self.scan = Scan::On;
                        Task::none()
                    }
                    (true, false) => {
                        self.scan = Scan::Off;
                        self.stop_scan()
                    }
                    (false, _) => Task::none(),
                }
            }
            // Nearby devices only exist while something discovers, so the
            // popup scans for as long as it is open instead of making the
            // list wait for a click. Not while a device is connected, though:
            // inquiry shares the radio with the link, and on most controllers
            // a scan is heard as dropouts in a headset's audio or a mouse's
            // motion. Whoever opens the popup to check a battery or switch
            // a headset off does not need it, and the nearby section offers
            // the scan to whoever does.
            Event::Opened => {
                self.open = true;
                match self.snapshot.as_ref().filter(|_| self.available) {
                    Some(snapshot)
                        if snapshot.adapter.as_ref().is_some_and(|adapter| adapter.powered)
                            && snapshot.connected().next().is_none() =>
                    {
                        self.update(Event::SetDiscovering(true))
                    }
                    _ => Task::none(),
                }
            }
            Event::Closed => {
                self.open = false;
                // A refusal has been read by now; one still pending keeps its
                // row, so the answer is there on the next opening.
                if self
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| !attempt.outcome.is_pending())
                {
                    self.attempt = None;
                }
                self.update(Event::SetDiscovering(false))
            }
            Event::Connect(device) => self.attempt(device, "connecting…", |device| async move {
                settled(call(&device, IF_DEVICE, "Connect").await, "AlreadyConnected")
            }),
            Event::Disconnect(device) => {
                self.attempt(device, "disconnecting…", |device| async move {
                    settled(call(&device, IF_DEVICE, "Disconnect").await, "NotConnected")
                })
            }
            Event::Pair(device) => self.attempt(device, "pairing…", |device| async move {
                // Pairing first, then the connection it was wanted for. A
                // device that turns out to be paired already only wants the
                // second half.
                settled(call(&device, IF_DEVICE, "Pair").await, "AlreadyExists")?;
                settled(call(&device, IF_DEVICE, "Connect").await, "AlreadyConnected")
            }),
            Event::Terminal(terminal) => Task::batch([
                mutate(
                    "".into(),
                    async move { terminal.run("bluetoothctl").await },
                ),
                Task::done(cosmic::Action::App(Message::ClosePopup)),
            ]),
            Event::Done { subject, result } => {
                if subject.is_none() || subject.as_deref() == self.busy.as_deref() {
                    self.busy = None;
                }
                // A terminal that would not start says so in its own words;
                // BlueZ's answers are put in the popup's.
                self.error = result.err().map(|error| match subject.as_deref() {
                    Some("") | None => error,
                    Some(_) => explain(&error),
                });
                Task::none()
            }
            Event::Settled { device, result } => {
                if let Some(attempt) = self
                    .attempt
                    .as_mut()
                    .filter(|attempt| attempt.device == device)
                {
                    match result {
                        Ok(()) => self.attempt = None,
                        Err(error) => {
                            log::warn!("bluetooth: {error}");
                            attempt.outcome = Outcome::Failed(explain(&error));
                        }
                    }
                }
                Task::none()
            }
        }
    }

    /// BlueZ ended the bar's session, or is about to: the adapter is off or
    /// gone. A start still in flight is answered later, and that answer stops
    /// whatever it started rather than keeping it.
    fn ended(&mut self) {
        self.scan = match self.scan {
            Scan::Starting { .. } => Scan::Starting { keep: false },
            _ => Scan::Off,
        };
    }

    /// Start `call` on `device`'s behalf, with its row saying `pending` until
    /// it answers. Pressing the row again meanwhile does nothing: the row
    /// stays pressable, so the keyboard focus that pressed it stays too, but
    /// the same request twice is one BlueZ refuses as already in progress.
    fn attempt<F>(
        &mut self,
        device: String,
        pending: &'static str,
        call: impl FnOnce(String) -> F,
    ) -> Task<Message>
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        if self
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.device == device && attempt.outcome.is_pending())
        {
            return Task::none();
        }
        self.attempt = Some(Attempt {
            device: device.clone(),
            outcome: Outcome::Pending(pending),
        });
        let call = call(device.clone());
        Task::future(async move {
            cosmic::Action::App(event_message(Event::Settled {
                device,
                result: call.await.map_err(|error| format!("{error:#}")),
            }))
        })
    }

    /// `None` hides the module: no BlueZ, or no adapter to talk about.
    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let snapshot = self.snapshot.as_ref().filter(|_| self.available)?;
        let adapter = snapshot.adapter.as_ref()?;
        let palette = ctx.palette;

        if !adapter.powered {
            return Some(
                crate::theme::glyph_only(ICON_OFF, ctx.font_size)
                    .class(cosmic::theme::Text::Color(palette.muted()))
                    .align_y(Alignment::Center)
                    .into(),
            );
        }

        let connected = snapshot.connected().count();
        // Which device it is belongs to the popup: a headset's name is longer
        // than everything else on the bar put together, and it moves the clock
        // every time it connects. The glyph already says something is connected,
        // so a count is only worth its space past the first one. Scanning is the
        // popup's business too - the cell keeps saying what is connected while a
        // scan runs behind it.
        let (glyph, rest) = match connected {
            0 => (ICON_ON, String::new()),
            1 => (ICON_CONNECTED, String::new()),
            count => (ICON_CONNECTED, count.to_string()),
        };

        let class = cosmic::theme::Text::Color(if connected == 0 {
            palette.muted()
        } else {
            palette.fg()
        });
        let mut row = widget::Row::new()
            .align_y(Alignment::Center)
            .spacing(crate::theme::GLYPH_GAP)
            .push(crate::theme::label(glyph, rest, ctx.font_size, class));
        // The battery a connected device advertises, worst one first, once
        // it is low enough to act on: a headset at 80% is not news.
        if let Some(battery) = snapshot.low_battery() {
            row = row.push(crate::theme::text_fixed(
                format!("{battery}%"),
                "100%",
                ctx.font_size,
                cosmic::theme::Text::Color(battery_color(battery, &palette)),
            ));
        }
        Some(row.into())
    }

    pub fn fast_tick(&self, _open: bool) -> bool {
        false
    }

    /// The quick-settings tile: the adapter's power, and the device it is
    /// talking to with its battery.
    pub fn tile(&self) -> Option<crate::modules::group::Tile<'_>> {
        let snapshot = self.snapshot.as_ref().filter(|_| self.available)?;
        let adapter = snapshot.adapter.as_ref()?;
        let connected = snapshot.devices.iter().find(|device| device.connected);
        let (glyph, detail) = match (adapter.powered, connected) {
            (false, _) => (ICON_OFF, "off".into()),
            (true, None) => (ICON_ON, "no device".into()),
            (true, Some(device)) => (
                ICON_CONNECTED,
                match device.battery {
                    Some(battery) => format!("{} · {battery}%", device.name).into(),
                    None => device.name.as_str().into(),
                },
            ),
        };
        Some(crate::modules::group::Tile {
            glyph,
            name: "Bluetooth",
            detail,
            on: adapter.powered,
            toggle: self
                .busy
                .is_none()
                .then(|| event_message(Event::TogglePowered)),
        })
    }

    /// Mirrors `popup`'s own test, so the bar can ask which cells are
    /// clickable without building any popup's contents.
    pub fn has_popup(&self) -> bool {
        self.available
            && self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.adapter.is_some())
    }

    /// The popup answers what a Bluetooth menu is opened to ask, in the order
    /// it is asked: is it on, what is connected and how charged it is, and
    /// what else could connect. Every device is one row and the row is its
    /// verb - press a connected device to let it go, a paired one to bring it
    /// back, a nearby one to pair it - so there is no column of chips to
    /// read before knowing which line is which.
    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let snapshot = self.snapshot.as_ref().filter(|_| self.available)?;
        let adapter = snapshot.adapter.as_ref()?;

        let connected = snapshot.connected().count();
        let switching = self.busy.as_deref() == Some(adapter.path.as_str());
        let state: Cow<'_, str> = match (adapter.powered, switching, connected) {
            (true, true, _) => "turning off…".into(),
            (false, true, _) => "turning on…".into(),
            (false, false, _) => "off".into(),
            (true, false, 0) => "on".into(),
            (true, false, count) => format!("on · {count} connected").into(),
        };
        // The cell's own glyph, so the header is the cell it hangs under.
        let glyph = match (adapter.powered, connected) {
            (false, _) => ICON_OFF,
            (true, 0) => ICON_ON,
            (true, _) => ICON_CONNECTED,
        };
        let switch = (
            adapter.powered,
            (!switching).then(|| event_message(Event::SetPowered(!adapter.powered))),
        );
        let mut card = Card::new().block(popup::switch_header(
            glyph,
            "Bluetooth",
            state,
            Some(switch),
            [],
            ctx,
        ));

        // Powered off, BlueZ still lists every paired device, but none of
        // them can be reached: the switch is the whole of what there is to do.
        if adapter.powered {
            let known = snapshot.known();
            if !known.is_empty() {
                let rows = known
                    .into_iter()
                    .map(|device| (row_key(&device.path), self.device_row(device, ctx)));
                card = card.block(keyed(
                    std::iter::once((row_key(""), popup::section("devices", ctx).into())).chain(rows),
                ));
            }
            // How much is in range is the neighbourhood's business, not the
            // bar's, so this is the block that scrolls.
            card = card.list(self.nearby(snapshot, adapter, ctx));
        }
        Some(self.footer(card, adapter, ctx).build())
    }

    /// Unpaired devices in range, under a label that says whether anything
    /// is looking for more of them, or offers to.
    fn nearby<'a>(
        &'a self,
        snapshot: &'a Snapshot,
        adapter: &Adapter,
        ctx: &Ctx,
    ) -> Element<'a, Message> {
        // Another client's scan fills this list as well as the bar's does,
        // so either one is "searching"; only the bar's own is stopped when
        // the popup closes.
        let ours = self.scan != Scan::Off;
        let searching = ours || adapter.discovering;
        // The chip stays where it is as it turns from one verb into the
        // other, so the keyboard focus that pressed it stays on it. Another
        // client's scan has nothing for it to do.
        let chip = match (ours, searching) {
            (true, _) => Some((ICON_STOP, "stop", Event::SetDiscovering(false))),
            (false, false) => Some((ICON_SEARCH, "search", Event::SetDiscovering(true))),
            (false, true) => None,
        };
        // Present but empty while nothing searches, so the chip beside it
        // keeps its index in this row, and with it its widget state.
        let status = widget::Row::new()
            .push(popup::detail(if searching { "searching…" } else { "" }, ctx))
            .push_maybe(chip.map(|(glyph, verb, event)| {
                popup::glyph_chip(glyph, verb, Chip::Plain, ctx, Some(event_message(event)))
            }))
            .spacing(popup::ROW_GAP)
            .align_y(Alignment::Center)
            .into();
        let (named, unnamed) = snapshot.nearby();
        let mut block: Vec<(u64, Element<'a, Message>)> = vec![(
            row_key(""),
            popup::split(popup::section("nearby", ctx), [status]).into(),
        )];
        for device in named {
            block.push((row_key(&device.path), self.device_row(device, ctx)));
        }
        // A device that advertises no name is a beacon, a tag or somebody
        // else's appliance far more often than it is something to pair, and
        // a row for each would be a list of addresses. Their count still
        // says the scan is hearing things.
        if unnamed > 0 {
            block.push((
                row_key("unnamed"),
                popup::detail(format!("+{unnamed} unnamed"), ctx)
                    .class(cosmic::theme::Text::Color(ctx.palette.faint()))
                    .into(),
            ));
        }
        keyed(block)
    }

    /// One device: what kind of thing it is, its name, where its last call
    /// got to, and its battery. The whole row is the device's one verb.
    /// Connected devices are drawn in the accent, as the switch that is on
    /// is; a red `disconnect` beside each would make the device in use look
    /// like an error.
    fn device_row<'a>(&'a self, device: &'a Device, ctx: &Ctx) -> Element<'a, Message> {
        let palette = ctx.palette;
        let outcome = self
            .attempt
            .as_ref()
            .filter(|attempt| attempt.device == device.path)
            .map(|attempt| &attempt.outcome);
        let (ink, glyph_ink) = match device.connected {
            true => (palette.accent(), palette.accent()),
            false => (palette.fg(), palette.muted()),
        };
        let status = match outcome {
            Some(outcome) => Some(outcome.view(ctx)),
            None if device.connected => Some(popup::detail("connected", ctx)),
            None => None,
        };
        let lines = popup::lines()
            .push(popup::one_line(
                popup::item(popup::elide(&device.name, NAME_LIMIT), ctx)
                    .class(cosmic::theme::Text::Color(ink)),
            ))
            .push_maybe(status);
        let glyph = crate::theme::icon_text(device_glyph(device.icon.as_deref()))
            .size(ctx.font_size + 2.0)
            .class(cosmic::theme::Text::Color(glyph_ink))
            .width(Length::Fixed(ctx.font_size + 6.0))
            .align_x(Alignment::Center);
        let content = widget::Row::new()
            .push(glyph)
            .push(popup::split(lines, device.battery.map(|level| battery(level, ctx))))
            .spacing(popup::ROW_GAP)
            .align_y(Alignment::Center);
        let verb = match (device.connected, device.paired) {
            (true, _) => Event::Disconnect(device.path.clone()),
            (false, true) => Event::Connect(device.path.clone()),
            (false, false) => Event::Pair(device.path.clone()),
        };
        // Pressable while its call is out too: `attempt` drops the second
        // press, and a row turning inert would drop the keyboard focus.
        popup::row(content, palette, Some(event_message(verb)))
    }

    /// The card's last block: the name this computer goes by over the air,
    /// which is what a phone pairing with it lists, and the way out to
    /// `bluetoothctl` for a pairing that wants a PIN typed. Then whatever the
    /// last adapter call failed with.
    fn footer<'a>(&'a self, card: Card<'a>, adapter: &'a Adapter, ctx: &Ctx) -> Card<'a> {
        let faint = cosmic::theme::Text::Color(ctx.palette.faint());
        let mut identity = widget::Row::new()
            .push(
                crate::theme::icon_text(ICON_COMPUTER)
                    .size(ctx.small())
                    .class(faint),
            )
            .spacing(popup::GAP)
            .align_y(Alignment::Center);
        // With no alias the address is the only name the adapter has, so it
        // is said once.
        identity = match adapter.alias.is_empty() {
            true => identity.push(popup::detail(adapter.address.as_str(), ctx)),
            // A long alias is cut rather than squeezing the address onto
            // several lines beside it.
            false => identity
                .push(popup::one_line(popup::detail(adapter.alias.as_str(), ctx)).width(Length::Fill))
                .push(popup::one_line(popup::detail(adapter.address.as_str(), ctx).class(faint))),
        };
        card.block(popup::split(
            identity,
            [popup::popout(
                ctx,
                Some(event_message(Event::Terminal(ctx.terminal.clone()))),
            )],
        ))
        .maybe(self.error.as_ref().map(|error| {
            popup::detail(error.as_str(), ctx).class(cosmic::theme::Text::Color(ctx.palette.red))
        }))
    }

    /// End the bar's own discovery session, with nobody left to tell: the
    /// popup that asked for it is gone, and a session BlueZ already ended
    /// (adapter powered off, daemon restarted) refuses the call harmlessly.
    fn stop_scan(&self) -> Task<Message> {
        let Some(adapter) = self.adapter_path() else {
            return Task::none();
        };
        Task::future(async move {
            if let Err(error) = call(&adapter, IF_ADAPTER, "StopDiscovery").await {
                log::debug!("bluetooth: stopping discovery: {error:#}");
            }
            cosmic::Action::None
        })
    }

    fn adapter_path(&self) -> Option<String> {
        self.snapshot
            .as_ref()?
            .adapter
            .as_ref()
            .map(|adapter| adapter.path.clone())
    }
}

/// What the bar cell draws, and nothing else. Must mirror `view`: an absent
/// adapter hides the module, an unpowered one draws the off glyph alone, and a
/// powered one draws the connected count - which picks the glyph, its colour,
/// and whether a number is printed at all - beside the worst connected battery
/// with the tier that colours it. Neither the connected device's name nor the
/// scan belongs in here: both are the popup's. Two snapshots with the same key
/// paint the same pixels, so the second one is not worth a relayout.
#[derive(Debug, PartialEq, Eq)]
enum BarKey {
    /// `view` returned `None`: no adapter, so no cell at all.
    Hidden,
    Off,
    On {
        connected: usize,
        /// Percentage of the worst connected battery, and its colour tier.
        battery: Option<(u8, u8)>,
    },
}

impl Snapshot {
    fn connected(&self) -> impl Iterator<Item = &Device> {
        self.devices.iter().filter(|device| device.connected)
    }

    /// Lowest battery among connected devices: the one worth knowing about.
    fn worst_battery(&self) -> Option<u8> {
        self.connected().filter_map(|device| device.battery).min()
    }

    /// The worst battery, only while it is at or below the warning level:
    /// what the cell shows.
    fn low_battery(&self) -> Option<u8> {
        self.worst_battery()
            .filter(|battery| *battery <= BATTERY_WARNING)
    }

    fn bar_key(&self) -> BarKey {
        let Some(adapter) = self.adapter.as_ref() else {
            return BarKey::Hidden;
        };
        if !adapter.powered {
            return BarKey::Off;
        }
        BarKey::On {
            connected: self.connected().count(),
            battery: self
                .low_battery()
                .map(|battery| (battery, battery_tier(battery))),
        }
    }

    /// Devices this computer knows - connected or paired - connected first
    /// and then by name. Not by signal: RSSI moves with every advertisement
    /// while a scan runs, and a row that swaps places under the pointer is
    /// pressed by mistake.
    fn known(&self) -> Vec<&Device> {
        let mut known: Vec<&Device> = self
            .devices
            .iter()
            .filter(|device| device.paired || device.connected)
            .collect();
        known.sort_by_cached_key(|device| (!device.connected, device.name.to_lowercase()));
        known
    }

    /// Unpaired devices in range that have a name, by name for the same
    /// reason as [`Self::known`], and how many more have none.
    fn nearby(&self) -> (Vec<&Device>, usize) {
        let (mut named, unnamed): (Vec<&Device>, Vec<&Device>) = self
            .devices
            .iter()
            .filter(|device| !device.paired && !device.connected)
            .partition(|device| !device.unnamed());
        named.sort_by_cached_key(|device| device.name.to_lowercase());
        (named, unnamed.len())
    }

    fn device_mut(&mut self, path: &str) -> Option<&mut Device> {
        self.devices.iter_mut().find(|device| device.path == path)
    }

    /// Connected first, then paired, then by name: an order that holds
    /// still, so the tile's "first connected device" is the same one from
    /// one snapshot to the next.
    fn sort(&mut self) {
        self.devices.sort_by(|a, b| {
            b.connected
                .cmp(&a.connected)
                .then(b.paired.cmp(&a.paired))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
    }
}

impl Device {
    /// Whether the device has never said what it is called. BlueZ then
    /// offers its address as its `Alias`, spelled with dashes, and the tree
    /// falls back to the address itself when even that is missing.
    fn unnamed(&self) -> bool {
        self.name.is_empty()
            || self
                .name
                .replace('-', ":")
                .eq_ignore_ascii_case(&self.address)
    }
}

/// Wrap a module event for the bar's message type.
fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Bluetooth(event))
}

/// Run a mutation and report its outcome, so a refused call is visible and the
/// row it belongs to stops being busy.
fn mutate(
    subject: String,
    call: impl Future<Output = anyhow::Result<()>> + Send + 'static,
) -> Task<Message> {
    Task::future(async move {
        cosmic::Action::App(event_message(Event::Done {
            subject: Some(subject),
            result: call.await.map_err(|error| format!("{error:#}")),
        }))
    })
}

/// Which of the waybar CSS battery states a percentage is in: 0 below the
/// warning level, 1 from it, 2 from critical. Split out from the colour so two
/// snapshots can be compared for "draws the same" without a palette in hand.
fn battery_tier(battery: u8) -> u8 {
    (battery <= BATTERY_WARNING) as u8 + (battery <= BATTERY_CRITICAL) as u8
}

fn battery_color(battery: u8, palette: &Palette) -> cosmic::iced::Color {
    match battery_tier(battery) {
        2 => palette.red,
        1 => palette.yellow,
        _ => palette.muted(),
    }
}

/// The glyph for BlueZ's `Icon`: a freedesktop icon name BlueZ derives from
/// the device's class of device, or from its LE appearance, so one property
/// covers classic and low-energy devices alike. Headphones and a headset are
/// told apart because a headset is also the computer's microphone, which is
/// worth knowing before it connects. Anything unknown is just a Bluetooth
/// device.
fn device_glyph(icon: Option<&str>) -> &'static str {
    match icon.unwrap_or_default() {
        "audio-headphones" => ICON_HEADPHONES,
        "audio-headset" => ICON_HEADSET,
        "audio-card" | "audio-speakers" => ICON_SPEAKER,
        "input-keyboard" => ICON_KEYBOARD,
        "input-mouse" => ICON_MOUSE,
        "input-tablet" => ICON_TABLET,
        "input-gaming" => ICON_GAMEPAD,
        "phone" | "modem" => ICON_PHONE,
        "computer" => ICON_COMPUTER,
        "video-display" => ICON_DISPLAY,
        "camera-video" | "camera-photo" => ICON_CAMERA,
        "printer" | "scanner" => ICON_PRINTER,
        "multimedia-player" => ICON_PLAYER,
        "watch" | "wearable" => ICON_WATCH,
        _ => ICON_BLUETOOTH,
    }
}

/// A device's battery in its row: a short meter and the percentage it
/// draws. The meter is green while the charge is nothing to think about and
/// takes the cell's warning colours below that; the number only turns with
/// it once it is low, so a healthy row stays quiet.
fn battery<'a>(level: u8, ctx: &Ctx) -> Element<'a, Message> {
    let palette = ctx.palette;
    let (fill, ink) = match battery_tier(level) {
        0 => (palette.green, palette.muted()),
        _ => {
            let color = battery_color(level, &palette);
            (color, color)
        }
    };
    widget::Row::new()
        .push(
            widget::container(popup::meter(f32::from(level) / 100.0, fill, &palette, 5.0))
                .width(Length::Fixed(BATTERY_METER)),
        )
        .push(crate::theme::text_fixed(
            format!("{level}%"),
            "100%",
            ctx.small(),
            cosmic::theme::Text::Color(ink),
        ))
        .spacing(popup::GAP)
        .align_y(Alignment::Center)
        .into()
}

/// A call's answer, with `already` - BlueZ's way of saying the call has
/// nothing left to do, such as connecting a device that is connected - taken
/// as the success it amounts to.
fn settled(result: anyhow::Result<()>, already: &str) -> anyhow::Result<()> {
    match result {
        Err(error) if format!("{error:#}").contains(already) => Ok(()),
        result => result,
    }
}

/// What a refused device call means, in the few words a row has room for.
/// BlueZ answers with an error name and a reason code meant for a log:
/// `org.bluez.Error.Failed: br-connection-page-timeout` is a headset that is
/// switched off or out of range.
fn explain(error: &str) -> String {
    const UNREACHABLE: &str = "no answer · is it on and in range?";
    // First match wins, so the specific reasons go before the families
    // they belong to.
    const KNOWN: [(&str, &str); 14] = [
        ("page-timeout", UNREACHABLE),
        ("le-connection-abort-by-local", UNREACHABLE),
        ("ConnectionAttemptFailed", UNREACHABLE),
        ("Host is down", UNREACHABLE),
        ("NoReply", UNREACHABLE),
        ("profile-unavailable", "nothing here can use it"),
        ("key-missing", "it forgot this computer · pair it again"),
        ("AuthenticationRejected", "it declined to pair"),
        ("AuthenticationCanceled", "pairing was cancelled"),
        // Without an agent the bar can only pair what needs no code.
        ("Authentication", "needs a PIN · pair it in bluetoothctl"),
        ("InProgress", "already in progress"),
        ("DoesNotExist", "no longer in range"),
        ("UnknownObject", "no longer in range"),
        ("NotReady", "bluetooth is off"),
    ];
    if let Some((_, meaning)) = KNOWN.iter().find(|(needle, _)| error.contains(needle)) {
        return (*meaning).to_owned();
    }
    // Otherwise the reason without the path and error name ahead of it.
    error
        .rsplit(": ")
        .next()
        .filter(|reason| !reason.is_empty())
        .unwrap_or(error)
        .to_owned()
}

// ------------------------------------------------------------------ keyed rows

/// The key a block's child keeps its widget state under: a device's object
/// path, or a fixed name for the label and the lines around the rows.
fn row_key(id: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut hasher);
    hasher.finish()
}

/// A block of rows whose widget state - above all the keyboard focus - is
/// kept by key rather than by position.
///
/// Rows move: a device that connects jumps to the top of the known devices,
/// one that pairs leaves the nearby list, a scan inserts strangers anywhere
/// in it. iced matches widget state to children by index, so the focus a
/// pressed row held would land on whichever device took its place, and the
/// next Enter would disconnect the wrong headset or pair a stranger's
/// speaker. iced's own `keyed::Column` does not help here: it only
/// recognises one run of insertions or removals, and a row moving within an
/// unchanged list is diffed by index all the same.
///
/// So the column's child states are reordered by key before a plain column
/// diffs them: a row that moved takes its own state along, a new one starts
/// fresh, and a row that left the block takes its focus with it rather than
/// passing it on.
fn keyed<'a>(children: impl IntoIterator<Item = (u64, Element<'a, Message>)>) -> Element<'a, Message> {
    let (keys, children): (Vec<u64>, Vec<Element<'a, Message>>) = children.into_iter().unzip();
    Element::new(Keyed {
        keys,
        column: popup::column().extend(children).into(),
    })
}

struct Keyed<'a> {
    keys: Vec<u64>,
    column: Element<'a, Message>,
}

/// What a child state of the column was last drawn for.
struct KeyedState(Vec<u64>);

/// `states`, last drawn for `old`, rearranged to line up with `new`: a key
/// in both keeps its state, a new key gets an empty one that its widget's
/// own diff fills in.
fn rekey(states: Vec<Tree>, old: &[u64], new: &[u64]) -> Vec<Tree> {
    let mut states: Vec<Option<Tree>> = states.into_iter().map(Some).collect();
    new.iter()
        .map(|key| {
            old.iter()
                .position(|old| old == key)
                .and_then(|index| states.get_mut(index)?.take())
                .unwrap_or_else(Tree::empty)
        })
        .collect()
}

impl Widget<Message, cosmic::Theme, cosmic::Renderer> for Keyed<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<KeyedState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(KeyedState(self.keys.clone()))
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.column)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<KeyedState>();
        if state.0 != self.keys
            && let Some(column) = tree.children.first_mut()
        {
            let states = std::mem::take(&mut column.children);
            column.children = rekey(states, &state.0, &self.keys);
        }
        state.0.clone_from(&self.keys);
        tree.diff_children(std::slice::from_mut(&mut self.column));
    }

    fn size(&self) -> Size<Length> {
        self.column.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.column.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.column
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.column
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &cosmic::iced::Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.column.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        self.column
            .as_widget()
            .mouse_interaction(&tree.children[0], layout, cursor, viewport, renderer)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.column.as_widget().draw(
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
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>> {
        self.column.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

// ---------------------------------------------------------------- subscription

/// One connection either way; `open` is part of the subscription's identity, so
/// opening the popup restarts the session with popup-only property changes
/// emitted again, and closing it stops them at the bus.
fn events(open: &bool) -> impl Stream<Item = Message> + use<> {
    let detailed = *open;
    cosmic::iced::stream::channel(8, async move |mut sender| {
        let mut attempt = 0usize;
        loop {
            let started = Instant::now();
            // A session returns cleanly only when BlueZ's bus name changed
            // owner; an error ends the bar's scan only if it took the bus
            // connection the scan was started on with it.
            let scan_ended = match session(&mut sender, detailed).await {
                Ok(()) => true,
                Err(error) => {
                    log::debug!("bluetooth: session ended: {error:#}");
                    connection_lost().await
                }
            };
            let _ = sender
                .send(event_message(Event::Unavailable { scan_ended }))
                .await;
            if started.elapsed() >= STABLE_SESSION {
                attempt = 0;
            }
            let delay = RECONNECT_BACKOFF_SECS[attempt.min(RECONNECT_BACKOFF_SECS.len() - 1)];
            attempt = attempt.saturating_add(1);
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    })
}

/// One connection's worth of snapshots. Returns when BlueZ's bus name changes
/// owner, so the tree is read again from scratch. `detailed` means the popup is
/// on screen; with it shut, only changes the cell can draw are emitted.
async fn session(sender: &mut Sender<Message>, detailed: bool) -> anyhow::Result<()> {
    session_on(sender, detailed, connection().await?).await
}

async fn session_on(
    sender: &mut Sender<Message>,
    detailed: bool,
    conn: Connection,
) -> anyhow::Result<()> {
    // Subscribed before the ownership check, so a bluetoothd that starts
    // during the check is not missed.
    let mut owner = signals(
        &conn,
        DBUS,
        Rule {
            interface: Some(DBUS),
            member: Some("NameOwnerChanged"),
            arg0: Some(BLUEZ),
            path: None,
        },
    )
    .await?;
    if !has_owner(&conn, BLUEZ).await? {
        let _ = sender
            .send(event_message(Event::Unavailable { scan_ended: true }))
            .await;
        log::debug!("bluetooth: waiting for {BLUEZ} on the bus");
        loop {
            let message = owner.next().await.context("bus stream ended")??;
            if new_owner(&message).is_some_and(|owner| !owner.is_empty()) {
                break;
            }
        }
    }

    let interfaces = signals(
        &conn,
        BLUEZ,
        Rule {
            interface: Some(IF_OBJECT_MANAGER),
            ..Rule::default()
        },
    )
    .await?;
    let mut signals = SelectAll::new();
    signals.push(abortable(owner).0);
    signals.push(abortable(interfaces).0);
    // The popup renders the whole tree, so it hears every object; the cell
    // only ever draws the adapter and the devices `Scope` follows.
    let mut scope = match detailed {
        true => {
            signals.push(abortable(properties_changed(&conn, None).await?).0);
            None
        }
        false => Some(Scope::default()),
    };

    let mut snapshot = read_tree(&conn).await?;
    if let Some(scope) = &mut scope {
        // The first read says which objects to follow, and a change between it
        // and the rules taking effect would be lost, so the tree is read again
        // once they are in place.
        while scope.follow(&conn, &snapshot, &mut signals).await? {
            snapshot = read_tree(&conn).await?;
        }
    }
    snapshot.sort();
    // What the cell drew last. The first snapshot always goes out: it is what
    // populates the module.
    let mut drawn = snapshot.bar_key();
    if sender
        .send(event_message(Event::Snapshot(Arc::new(snapshot.clone()))))
        .await
        .is_err()
    {
        return Ok(());
    }

    let mut dirty = false;
    let mut deadline = None;
    loop {
        // With work pending the loop waits only for the coalescing window, so
        // a discovery burst becomes one snapshot rather than dozens.
        let message = if dirty {
            match next_before_deadline(&mut signals, deadline.expect("dirty change has a deadline"))
                .await
            {
                Ok(Some(message)) => message,
                Ok(None) => return Ok(()),
                Err(_) => {
                    dirty = false;
                    deadline = None;
                    snapshot.sort();
                    // With the popup shut the cell is the whole module, and at
                    // rest most patches land on the same glyph, name and
                    // percentage: sending one costs a relayout and a repaint
                    // for identical pixels.
                    let key = snapshot.bar_key();
                    if !detailed && key == drawn {
                        continue;
                    }
                    drawn = key;
                    if sender
                        .send(event_message(Event::Snapshot(Arc::new(snapshot.clone()))))
                        .await
                        .is_err()
                    {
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

        let change = apply(&message?, &mut snapshot);
        match change {
            Change::Ignore => {}
            // Patched in memory, but not worth waking the bar for: the cell
            // cannot draw the difference, and the popup that can is not on
            // screen. Opening the popup restarts this subscription and the new
            // session reads the whole tree again, so what the popup shows is at
            // worst one round trip behind and never diverges.
            Change::Detail => dirty |= detailed,
            Change::Patch => dirty = true,
            // An object grew under a device nobody was following: it is
            // connecting, and its `Connected` went by unheard. The tree is read
            // again below, which is also what starts following it.
            Change::Resync => {
                dirty = true;
                if scope.is_some() {
                    snapshot = read_tree(&conn).await?;
                }
            }
            // BlueZ restarted: every object path we hold is stale.
            Change::Restart => return Ok(()),
        }
        // A device that paired, connected, unpaired or vanished changes which
        // objects the cell depends on.
        if change >= Change::Detail
            && let Some(scope) = &mut scope
        {
            while scope.follow(&conn, &snapshot, &mut signals).await? {
                snapshot = read_tree(&conn).await?;
                dirty = true;
            }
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
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => Err(()),
        message = signals.next() => Ok(message),
    }
}

/// How far one signal reached, in ascending order of what it costs the bar, so
/// folding several interfaces of one object keeps the loudest thing that
/// happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Change {
    Ignore,
    /// The tree was updated in place, but only in fields the popup renders: a
    /// device's icon or pairing state, a device in range appearing, the
    /// adapter's alias. None of it fits in the cell.
    Detail,
    /// The tree was updated in place and the cell can draw the difference;
    /// emit it.
    Patch,
    /// Something happened on an object whose properties are not being
    /// followed (see [`Scope`]), so the tree in memory may be behind: read it
    /// again.
    Resync,
    Restart,
}

/// A device's own state reaches the bar only while it is connected: the cell
/// counts connected devices and prints the worst battery among them, and the
/// control center's tile names one with its battery. Everything about an idle
/// device is a popup row.
fn device_change(connected: bool) -> Change {
    if connected {
        Change::Patch
    } else {
        Change::Detail
    }
}

/// Apply one signal to the tree, and report how far the change reached.
fn apply(message: &BusMessage, snapshot: &mut Snapshot) -> Change {
    let header = message.header();
    let member = header.member().map(|member| member.as_str()).unwrap_or("");
    match member {
        "NameOwnerChanged" => Change::Restart,
        "InterfacesAdded" => {
            let Ok((path, interfaces)) = message.body().deserialize::<(
                OwnedObjectPath,
                HashMap<String, HashMap<String, OwnedValue>>,
            )>() else {
                return Change::Ignore;
            };
            let path = path.as_str().to_owned();
            // New interfaces on a device that is known but neither paired nor
            // connected — `Battery1` on the device, a transport or a GATT
            // service under it — come with a connection. The popup's session
            // heard `Connected` itself; a session following only paired and
            // connected devices did not.
            let resync = snapshot
                .devices
                .iter()
                .any(|device| !device.paired && !device.connected && within(&path, &device.path));
            let mut interfaces: Vec<_> = interfaces.iter().collect();
            interfaces.sort_by_key(|(interface, _)| merge_order(interface));
            let mut change = Change::Ignore;
            for (interface, props) in interfaces {
                change = change.max(merge(snapshot, &path, interface, props));
            }
            match resync {
                true => change.max(Change::Resync),
                false => change,
            }
        }
        "InterfacesRemoved" => {
            let Ok((path, interfaces)) = message
                .body()
                .deserialize::<(OwnedObjectPath, Vec<String>)>()
            else {
                return Change::Ignore;
            };
            let path = path.as_str();
            let mut change = Change::Ignore;
            for interface in interfaces {
                match interface.as_str() {
                    IF_DEVICE => {
                        snapshot.devices.retain(|device| {
                            if device.path != path {
                                return true;
                            }
                            change = change.max(device_change(device.connected));
                            false
                        });
                    }
                    IF_BATTERY => {
                        if let Some(device) = snapshot.device_mut(path)
                            && device.battery.take().is_some()
                        {
                            change = change.max(device_change(device.connected));
                        }
                    }
                    IF_ADAPTER
                        if snapshot
                            .adapter
                            .as_ref()
                            .is_some_and(|adapter| adapter.path == path) =>
                    {
                        snapshot.adapter = None;
                        snapshot.devices.clear();
                        // The module goes away with its adapter.
                        change = Change::Patch;
                    }
                    _ => {}
                }
            }
            change
        }
        "PropertiesChanged" => {
            let Ok((interface, changed, _invalidated)) =
                message
                    .body()
                    .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
            else {
                return Change::Ignore;
            };
            let Some(path) = header.path().map(|path| path.as_str().to_owned()) else {
                return Change::Ignore;
            };
            merge(snapshot, &path, &interface, &changed)
        }
        _ => Change::Ignore,
    }
}

/// Fold one interface's properties into the tree, creating the object when it
/// is new, and report how far the fold reached. Missing keys keep their
/// previous value, which is exactly what `PropertiesChanged` means.
fn merge(
    snapshot: &mut Snapshot,
    path: &str,
    interface: &str,
    props: &HashMap<String, OwnedValue>,
) -> Change {
    match interface {
        IF_ADAPTER => {
            // One bar, one adapter: the first one BlueZ reports.
            if snapshot
                .adapter
                .as_ref()
                .is_some_and(|adapter| adapter.path != path)
            {
                return Change::Ignore;
            }
            // An adapter appearing unhides the module, whichever way it is
            // powered.
            let created = snapshot.adapter.is_none();
            let adapter = snapshot.adapter.get_or_insert_with(|| Adapter {
                path: path.to_owned(),
                ..Adapter::default()
            });
            let mut change = if created {
                Change::Patch
            } else {
                Change::Ignore
            };
            if let Some(powered) = bool_of(props, "Powered") {
                if adapter.powered != powered {
                    change = Change::Patch;
                }
                adapter.powered = powered;
            }
            // Discovery drives the popup's nearby section and nothing on the bar,
            // so a scan starting behind a shut popup costs no frame.
            if let Some(discovering) = bool_of(props, "Discovering") {
                if adapter.discovering != discovering {
                    change = change.max(Change::Detail);
                }
                adapter.discovering = discovering;
            }
            // The alias and the address name the adapter in the popup's
            // footer; the cell never prints either.
            if let Some(alias) = string_of(props, "Alias").or_else(|| string_of(props, "Name")) {
                if adapter.alias != alias {
                    change = change.max(Change::Detail);
                }
                adapter.alias = alias;
            }
            if let Some(address) = string_of(props, "Address") {
                if adapter.address != address {
                    change = change.max(Change::Detail);
                }
                adapter.address = address;
            }
            change
        }
        IF_DEVICE => {
            let is_new = snapshot.device_mut(path).is_none();
            if is_new {
                snapshot.devices.push(Device {
                    path: path.to_owned(),
                    ..Device::default()
                });
            }
            let Some(device) = snapshot.device_mut(path) else {
                return Change::Ignore;
            };
            // A device the bar has not seen before is a popup row until it is
            // connected, which the `Connected` fold below catches.
            let mut change = if is_new {
                Change::Detail
            } else {
                Change::Ignore
            };
            if let Some(connected) = bool_of(props, "Connected") {
                if device.connected != connected {
                    // The glyph, the count, the name and the battery all follow
                    // from which devices are connected.
                    change = Change::Patch;
                }
                device.connected = connected;
            }
            // Pairing state only decides which popup section a row sits in.
            if let Some(paired) = bool_of(props, "Paired") {
                if device.paired != paired {
                    change = change.max(Change::Detail);
                }
                device.paired = paired;
            }
            let mut readdressed = false;
            if let Some(address) = string_of(props, "Address") {
                readdressed = device.address != address;
                // A name derived from the old address by the fallback below has
                // to follow the new one, or the device keeps being drawn by a
                // MAC it no longer answers to.
                if readdressed && device.name == device.address {
                    device.name.clear();
                }
                device.address = address;
            }
            // `Alias` is what the user renamed the device to; `Name` is what it
            // advertises. Neither is guaranteed to be present.
            if let Some(name) = string_of(props, "Alias").or_else(|| string_of(props, "Name")) {
                if device.name != name {
                    change = change.max(device_change(device.connected));
                }
                device.name = name;
            }
            // The icon picks a popup row's glyph, which the cell has no room
            // for. RSSI, by far the loudest property on this bus, is not read
            // at all: nothing draws it, so every readvertisement folds to
            // `Ignore` and costs no frame.
            if let Some(icon) = string_of(props, "Icon") {
                if device.icon.as_deref() != Some(icon.as_str()) {
                    change = change.max(Change::Detail);
                }
                device.icon = Some(icon);
            }
            if device.name.is_empty() {
                device.name = device.address.clone();
            }
            // A device that advertises no name is drawn by its address, in the
            // cell as much as in the popup, so for those the address is cell
            // state and not detail.
            if readdressed {
                change = change.max(if device.name == device.address {
                    device_change(device.connected)
                } else {
                    Change::Detail
                });
            }
            change
        }
        IF_BATTERY => {
            let Some(percentage) = u8_of(props, "Percentage") else {
                return Change::Ignore;
            };
            match snapshot.device_mut(path) {
                Some(device) => {
                    let change = if device.battery == Some(percentage) {
                        Change::Ignore
                    } else {
                        device_change(device.connected)
                    };
                    device.battery = Some(percentage);
                    change
                }
                None => Change::Ignore,
            }
        }
        _ => Change::Ignore,
    }
}

/// Fold order within one object: an adapter owns devices, a device owns its
/// battery, so each has to exist before the next is applied.
fn merge_order(interface: &str) -> u8 {
    match interface {
        IF_ADAPTER => 0,
        IF_DEVICE => 1,
        _ => 2,
    }
}

/// The whole BlueZ tree in one round trip.
async fn read_tree(conn: &Connection) -> anyhow::Result<Snapshot> {
    let proxy = zbus::fdo::ObjectManagerProxy::builder(conn)
        .destination(BLUEZ)?
        .path("/")?
        .build()
        .await?;
    let objects = proxy
        .get_managed_objects()
        .await
        .context("reading the BlueZ object tree")?;

    // `Battery1` lives on the same object path as the `Device1` it belongs to,
    // and a map hands the two over in arbitrary order, so the interfaces are
    // folded in dependency order: adapter, then device, then the rest.
    let mut entries: Vec<_> = objects
        .iter()
        .flat_map(|(path, interfaces)| {
            interfaces
                .iter()
                .map(move |(interface, props)| (path.as_str(), interface.as_str(), props))
        })
        .collect();
    entries.sort_by_key(|(path, interface, _)| (merge_order(interface), path.len()));

    let mut snapshot = Snapshot::default();
    for (path, interface, props) in entries {
        merge(&mut snapshot, path, interface, props);
    }
    Ok(snapshot)
}

/// Whether `path` is the object `root` or one below it.
fn within(path: &str, root: &str) -> bool {
    path.strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// What a match rule narrows signals to, beyond their sender.
#[derive(Default)]
struct Rule<'a> {
    interface: Option<&'a str>,
    member: Option<&'a str>,
    arg0: Option<&'a str>,
    /// One object, exactly.
    path: Option<&'a str>,
}

/// A signal stream for one match rule, filtered by the bus.
async fn signals(conn: &Connection, sender: &str, filter: Rule<'_>) -> anyhow::Result<MessageStream> {
    let mut rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(sender.to_owned())?;
    if let Some(interface) = filter.interface {
        rule = rule.interface(interface.to_owned())?;
    }
    if let Some(member) = filter.member {
        rule = rule.member(member.to_owned())?;
    }
    if let Some(arg0) = filter.arg0 {
        rule = rule.add_arg(arg0.to_owned())?;
    }
    if let Some(path) = filter.path {
        rule = rule.path(path.to_owned())?;
    }
    Ok(MessageStream::for_match_rule(rule.build(), conn, Some(SIGNAL_QUEUE)).await?)
}

/// BlueZ's `PropertiesChanged`, of one object or of all of them.
async fn properties_changed(conn: &Connection, path: Option<&str>) -> anyhow::Result<MessageStream> {
    signals(
        conn,
        BLUEZ,
        Rule {
            interface: Some(IF_PROPERTIES),
            member: Some("PropertiesChanged"),
            path,
            ..Rule::default()
        },
    )
    .await
}

/// What a session with the popup shut hears `PropertiesChanged` from.
///
/// While no client is discovering the tree is quiet, so the whole of it is
/// heard: a device that connects is noticed whatever it is, paired or not.
/// While one is, every device in range readvertises its RSSI and manufacturer
/// data several times a second, so only the objects the cell can draw are
/// heard: the adapter, and devices that are paired or connected. A paired
/// device that is off is followed too, since its `Connected` is the change
/// that matters most. Each of those objects has its own rule, so the bus drops
/// the rest of the tree's traffic before it reaches the bar.
#[derive(Default)]
struct Scope {
    /// The rule for the whole tree, while nobody discovers.
    everything: Option<AbortHandle>,
    /// One rule per followed object, while somebody does.
    rules: HashMap<String, AbortHandle>,
}

impl Scope {
    /// Bring the rules in line with `snapshot`. Returns whether anything is
    /// newly heard: what it did before its rule existed was not, so the caller
    /// reads the tree again. Leaving a scan is such a case: whatever paired
    /// or connected during it, unfollowed, shows up in that read.
    ///
    /// New rules are in place before old ones go, so no change falls between.
    async fn follow(
        &mut self,
        conn: &Connection,
        snapshot: &Snapshot,
        signals: &mut SelectAll<Abortable<MessageStream>>,
    ) -> anyhow::Result<bool> {
        let discovering = snapshot
            .adapter
            .as_ref()
            .is_some_and(|adapter| adapter.discovering);
        if !discovering {
            let grew = self.everything.is_none();
            if grew {
                let (stream, rule) = abortable(properties_changed(conn, None).await?);
                signals.push(stream);
                self.everything = Some(rule);
            }
            // An aborted stream ends, `SelectAll` drops it, and dropping it
            // removes its match rule from the bus.
            for (_, rule) in self.rules.drain() {
                rule.abort();
            }
            return Ok(grew);
        }

        let wanted: std::collections::HashSet<&str> = snapshot
            .adapter
            .iter()
            .map(|adapter| adapter.path.as_str())
            .chain(
                snapshot
                    .devices
                    .iter()
                    .filter(|device| device.paired || device.connected)
                    .map(|device| device.path.as_str()),
            )
            .collect();
        let mut grew = false;
        for &path in &wanted {
            if self.rules.contains_key(path) {
                continue;
            }
            let (stream, rule) = abortable(properties_changed(conn, Some(path)).await?);
            signals.push(stream);
            self.rules.insert(path.to_owned(), rule);
            grew = true;
        }
        self.rules.retain(|path, rule| {
            let keep = wanted.contains(path.as_str());
            if !keep {
                rule.abort();
            }
            keep
        });
        if let Some(everything) = self.everything.take() {
            everything.abort();
        }
        Ok(grew)
    }
}

/// Third field of `NameOwnerChanged(name, old_owner, new_owner)`.
fn new_owner(message: &BusMessage) -> Option<String> {
    message
        .body()
        .deserialize::<(String, String, String)>()
        .ok()
        .map(|(_, _, new_owner)| new_owner)
}

// ------------------------------------------------------------------ D-Bus I/O

/// One system-bus connection for the whole module. BlueZ ends a discovery
/// session when the client that started it disconnects, so the connection that
/// calls `StartDiscovery` has to outlive the click.
async fn connection() -> anyhow::Result<Connection> {
    let mut slot = CONNECTION.lock().await;
    reuse_or_connect(&mut slot, Connection::system()).await
}

static CONNECTION: tokio::sync::Mutex<Option<Connection>> = tokio::sync::Mutex::const_new(None);

/// Whether the connection the bar's calls go out on is gone, and every
/// discovery session BlueZ held for it with it.
async fn connection_lost() -> bool {
    CONNECTION
        .lock()
        .await
        .as_ref()
        .is_none_or(Connection::is_closed)
}

async fn reuse_or_connect(
    slot: &mut Option<Connection>,
    connect: impl std::future::Future<Output = zbus::Result<Connection>>,
) -> anyhow::Result<Connection> {
    if slot.as_ref().is_none_or(Connection::is_closed) {
        *slot = Some(connect.await.context("connecting to the system bus")?);
    }
    Ok(slot.as_ref().expect("connection initialized").clone())
}

async fn has_owner(conn: &Connection, name: &str) -> anyhow::Result<bool> {
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    Ok(dbus.name_has_owner(name.try_into()?).await?)
}

async fn call(path: &str, interface: &'static str, method: &str) -> anyhow::Result<()> {
    let conn = connection().await?;
    let proxy = Proxy::new(&conn, BLUEZ, path.to_owned(), interface).await?;
    proxy
        .call::<_, _, ()>(method, &())
        .await
        .with_context(|| format!("{method} on {path}"))?;
    Ok(())
}

async fn set_property(
    path: &str,
    interface: &'static str,
    property: &str,
    value: Value<'_>,
) -> anyhow::Result<()> {
    let conn = connection().await?;
    let proxy = Proxy::new(&conn, BLUEZ, path.to_owned(), IF_PROPERTIES).await?;
    proxy
        .call::<_, _, ()>("Set", &(interface, property, value))
        .await
        .with_context(|| format!("setting {property} on {path}"))?;
    Ok(())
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

fn field<'a>(props: &'a HashMap<String, OwnedValue>, key: &str) -> Option<&'a Value<'a>> {
    props.get(key).map(|value| peel(value))
}

fn bool_of(props: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    match field(props, key)? {
        Value::Bool(value) => Some(*value),
        _ => None,
    }
}

fn string_of(props: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    match field(props, key)? {
        Value::Str(value) => Some(value.as_str().to_owned()),
        Value::ObjectPath(value) => Some(value.as_str().to_owned()),
        _ => None,
    }
}

fn u8_of(props: &HashMap<String, OwnedValue>, key: &str) -> Option<u8> {
    match field(props, key)? {
        Value::U8(value) => Some(*value),
        Value::U32(value) => u8::try_from(*value).ok(),
        Value::I32(value) => u8::try_from(*value).ok(),
        _ => None,
    }
}


#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn the_cell_shows_a_battery_only_once_it_is_low() {
        let snapshot = |battery| Snapshot {
            adapter: Some(Adapter {
                powered: true,
                ..Adapter::default()
            }),
            devices: vec![Device {
                connected: true,
                battery: Some(battery),
                ..Device::default()
            }],
        };
        assert_eq!(snapshot(80).low_battery(), None);
        assert_eq!(snapshot(35).low_battery(), Some(35));
        // A battery draining from 80% to 60% is not a frame.
        assert!(snapshot(80).bar_key() == snapshot(60).bar_key());
        assert!(snapshot(30).bar_key() != snapshot(29).bar_key());
    }

    fn device(name: &str, connected: bool, paired: bool) -> Device {
        Device {
            path: format!("/org/bluez/hci0/{name}"),
            address: "AA:BB:CC:DD:EE:FF".into(),
            name: name.into(),
            connected,
            paired,
            ..Device::default()
        }
    }

    fn names<'a>(devices: &[&'a Device]) -> Vec<&'a str> {
        devices.iter().map(|device| device.name.as_str()).collect()
    }

    #[test]
    fn known_devices_list_connected_first_then_by_name() {
        let mut snapshot = Snapshot {
            adapter: None,
            devices: vec![
                device("keyboard", false, true),
                device("Headset", true, true),
                device("mouse", false, true),
                device("Arc", false, true),
                device("stranger", false, false),
            ],
        };
        snapshot.sort();
        assert_eq!(names(&snapshot.known()), ["Headset", "Arc", "keyboard", "mouse"]);
    }

    #[test]
    fn nearby_hides_devices_without_a_name_and_sorts_the_rest_by_name() {
        let snapshot = Snapshot {
            adapter: None,
            devices: vec![
                device("speaker", false, false),
                // BlueZ's alias for a device that never said its name.
                device("AA-BB-CC-DD-EE-FF", false, false),
                // The tree's own fallback, and nothing at all.
                device("aa:bb:cc:dd:ee:ff", false, false),
                device("", false, false),
                device("Beamer", false, false),
                device("paired", false, true),
            ],
        };
        let (named, unnamed) = snapshot.nearby();
        assert_eq!(names(&named), ["Beamer", "speaker"]);
        assert_eq!(unnamed, 3);
    }

    #[test]
    fn device_glyphs_follow_the_bluez_icon() {
        assert_eq!(device_glyph(Some("audio-headphones")), ICON_HEADPHONES);
        assert_eq!(device_glyph(Some("audio-headset")), ICON_HEADSET);
        assert_eq!(device_glyph(Some("audio-card")), ICON_SPEAKER);
        assert_eq!(device_glyph(Some("input-keyboard")), ICON_KEYBOARD);
        assert_eq!(device_glyph(Some("input-mouse")), ICON_MOUSE);
        assert_eq!(device_glyph(Some("input-gaming")), ICON_GAMEPAD);
        assert_eq!(device_glyph(Some("phone")), ICON_PHONE);
        assert_eq!(device_glyph(Some("computer")), ICON_COMPUTER);
        assert_eq!(device_glyph(Some("something-new")), ICON_BLUETOOTH);
        assert_eq!(device_glyph(None), ICON_BLUETOOTH);
    }

    #[test]
    fn refusals_are_explained_in_words_a_row_can_hold() {
        assert_eq!(
            explain("Connect on /org/bluez/hci0/dev_X: org.bluez.Error.Failed: br-connection-page-timeout"),
            "no answer · is it on and in range?"
        );
        assert_eq!(
            explain("Pair on /org/bluez/hci0/dev_X: org.bluez.Error.AuthenticationFailed: Authentication Failed"),
            "needs a PIN · pair it in bluetoothctl"
        );
        assert_eq!(
            explain("Connect on /org/bluez/hci0/dev_X: org.bluez.Error.Failed: le-connection-abort-by-local"),
            "no answer · is it on and in range?"
        );
        assert_eq!(
            explain("Pair on /org/bluez/hci0/dev_X: org.bluez.Error.AuthenticationRejected: Authentication Rejected"),
            "it declined to pair"
        );
        // Anything else keeps its reason, without the path and error name.
        assert_eq!(
            explain("Connect on /org/bluez/hci0/dev_X: org.bluez.Error.Failed: some-new-reason"),
            "some-new-reason"
        );
    }

    fn state_with(devices: Vec<Device>) -> State {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(Arc::new(Snapshot {
            adapter: Some(Adapter {
                path: ADAPTER.into(),
                powered: true,
                ..Adapter::default()
            }),
            devices,
        })));
        state
    }

    #[test]
    fn opening_the_popup_scans_unless_a_device_is_connected() {
        let mut state = state_with(Vec::new());
        assert_eq!(state.update(Event::Opened).units(), 1);
        assert_ne!(state.scan, Scan::Off);
        let _ = state.update(Event::Started(Ok(())));
        // Already scanning: a second session would be the same one.
        assert_eq!(state.update(Event::Opened).units(), 0);
        assert_eq!(state.update(Event::Closed).units(), 1);

        let mut state = state_with(vec![device("headset", true, true)]);
        assert_eq!(state.update(Event::Opened).units(), 0);
        assert_eq!(state.scan, Scan::Off);
    }

    #[test]
    fn a_device_call_answers_in_its_own_row() {
        let mut state = state_with(vec![
            device("headset", false, true),
            device("speaker", false, true),
        ]);
        let headset = "/org/bluez/hci0/headset".to_string();
        let speaker = "/org/bluez/hci0/speaker".to_string();
        let _ = state.update(Event::Connect(headset.clone()));
        assert!(state.attempt.as_ref().unwrap().outcome.is_pending());
        // A second row pressed takes over; the first one's answer is stale.
        let _ = state.update(Event::Connect(speaker.clone()));
        let _ = state.update(Event::Settled {
            device: headset,
            result: Err("org.bluez.Error.Failed: br-connection-page-timeout".into()),
        });
        assert!(state.attempt.as_ref().unwrap().outcome.is_pending());
        let _ = state.update(Event::Settled {
            device: speaker.clone(),
            result: Err("org.bluez.Error.Failed: br-connection-page-timeout".into()),
        });
        assert!(matches!(state.attempt.as_ref().unwrap().outcome, Outcome::Failed(_)));
        // A refusal is not an adapter error, and it goes once it was seen.
        assert!(state.error.is_none());
        let _ = state.update(Event::Closed);
        assert!(state.attempt.is_none());

        // One still out when the popup closes keeps its row; success clears it.
        let _ = state.update(Event::Connect(speaker.clone()));
        let _ = state.update(Event::Closed);
        assert!(state.attempt.is_some());
        let _ = state.update(Event::Settled {
            device: speaker,
            result: Ok(()),
        });
        assert!(state.attempt.is_none());
    }

    #[test]
    fn reopening_while_the_scan_is_starting_keeps_one_session() {
        // Opened, closed and opened again before `StartDiscovery` answered:
        // one start goes out, and its answer keeps the session.
        let mut state = state_with(Vec::new());
        assert_eq!(state.update(Event::Opened).units(), 1);
        assert_eq!(state.update(Event::Closed).units(), 0);
        assert_eq!(state.update(Event::Opened).units(), 0);
        assert_eq!(state.update(Event::Started(Ok(()))).units(), 0);
        assert_eq!(state.scan, Scan::On);
        assert_eq!(state.update(Event::Closed).units(), 1);
        assert_eq!(state.scan, Scan::Off);

        // A start BlueZ calls in progress is a session all the same.
        let mut state = state_with(Vec::new());
        let _ = state.update(Event::Opened);
        let error = "StartDiscovery on /org/bluez/hci0: org.bluez.Error.InProgress: Operation already in progress";
        assert_eq!(state.update(Event::Started(Err(error.into()))).units(), 0);
        assert_eq!(state.scan, Scan::On);
        assert!(state.error.is_none());
    }

    #[test]
    fn a_device_connecting_ends_the_scan_that_found_it() {
        let mut state = state_with(vec![device("headset", false, true)]);
        let _ = state.update(Event::Opened);
        let _ = state.update(Event::Started(Ok(())));
        let connected = Snapshot {
            adapter: Some(Adapter {
                path: ADAPTER.into(),
                powered: true,
                ..Adapter::default()
            }),
            devices: vec![device("headset", true, true)],
        };
        assert_eq!(state.update(Event::Snapshot(Arc::new(connected.clone()))).units(), 1);
        assert_eq!(state.scan, Scan::Off);

        // A scan asked for with the device already connected is left alone.
        let _ = state.update(Event::SetDiscovering(true));
        let _ = state.update(Event::Started(Ok(())));
        assert_eq!(state.update(Event::Snapshot(Arc::new(connected))).units(), 0);
        assert_eq!(state.scan, Scan::On);
    }

    #[test]
    fn switching_the_adapter_on_under_the_open_popup_scans() {
        let off = Snapshot {
            adapter: Some(Adapter {
                path: ADAPTER.into(),
                powered: false,
                ..Adapter::default()
            }),
            devices: Vec::new(),
        };
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(Arc::new(off)));
        assert_eq!(state.update(Event::Opened).units(), 0);
        let on = state_with(Vec::new()).snapshot.unwrap();
        assert_eq!(state.update(Event::Snapshot(on.clone())).units(), 1);
        assert_ne!(state.scan, Scan::Off);

        // Shut, it does not.
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(Arc::new(Snapshot {
            adapter: Some(Adapter {
                path: ADAPTER.into(),
                ..Adapter::default()
            }),
            devices: Vec::new(),
        })));
        assert_eq!(state.update(Event::Snapshot(on)).units(), 0);
    }

    #[test]
    fn a_second_press_on_a_pending_row_is_dropped() {
        let mut state = state_with(vec![device("headset", false, true)]);
        let headset = "/org/bluez/hci0/headset".to_string();
        assert_eq!(state.update(Event::Connect(headset.clone())).units(), 1);
        assert_eq!(state.update(Event::Connect(headset.clone())).units(), 0);
        // Once it has answered, the row is the device's verb again.
        let _ = state.update(Event::Settled {
            device: headset.clone(),
            result: Err("br-connection-page-timeout".into()),
        });
        assert_eq!(state.update(Event::Connect(headset)).units(), 1);
    }

    #[test]
    fn a_call_with_nothing_left_to_do_succeeded() {
        let refused = |reason: &str| -> anyhow::Result<()> {
            Err(anyhow::anyhow!("org.bluez.Error.{reason}").context("Connect on /dev"))
        };
        assert!(settled(refused("AlreadyConnected"), "AlreadyConnected").is_ok());
        assert!(settled(refused("Failed"), "AlreadyConnected").is_err());
        assert!(settled(Ok(()), "AlreadyConnected").is_ok());
    }

    #[test]
    fn row_state_follows_its_device_through_a_reorder() {
        use cosmic::iced::advanced::widget::Tree as WidgetTree;
        let state = |key: u64| WidgetTree {
            state: tree::State::new(key),
            ..WidgetTree::empty()
        };
        let held = |tree: &WidgetTree| match &tree.state {
            tree::State::Some(_) => Some(*tree.state.downcast_ref::<u64>()),
            tree::State::None => None,
        };
        // [label, a, b, c]: c connects and moves to the top, b leaves, d
        // arrives. Each keeps its own state, d starts without one, and
        // nothing inherits b's.
        let old = [0, 1, 2, 3];
        let new = [0, 3, 1, 4];
        let states = rekey(old.iter().map(|&key| state(key)).collect(), &old, &new);
        let held: Vec<Option<u64>> = states.iter().map(held).collect();
        assert_eq!(held, [Some(0), Some(3), Some(1), None]);
    }

    #[test]
    fn a_failed_session_that_kept_the_bus_leaves_the_scan_to_stop() {
        let mut state = state_with(Vec::new());
        let _ = state.update(Event::Opened);
        let _ = state.update(Event::Started(Ok(())));
        // A tree read failed, but the connection the scan runs on is fine:
        // BlueZ is still scanning for the bar, and closing has to stop it.
        let _ = state.update(Event::Unavailable { scan_ended: false });
        assert_eq!(state.update(Event::Closed).units(), 1);

        let mut state = state_with(Vec::new());
        let _ = state.update(Event::Opened);
        let _ = state.update(Event::Started(Ok(())));
        // BlueZ restarted: the session went with it.
        let _ = state.update(Event::Unavailable { scan_ended: true });
        assert_eq!(state.update(Event::Closed).units(), 0);
    }

    #[tokio::test]
    async fn an_always_ready_signal_backlog_cannot_overrun_the_deadline() {
        let mut signals = futures::stream::repeat(());
        let expired = tokio::time::Instant::now() - Duration::from_millis(1);
        assert!(next_before_deadline(&mut signals, expired).await.is_err());
    }

    type Tree = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

    /// An `ObjectManager` serving a tree the test can edit, as BlueZ's root
    /// object does.
    struct BluezTree(Arc<std::sync::Mutex<Tree>>);

    #[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
    impl BluezTree {
        fn get_managed_objects(&self) -> Tree {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(path, interfaces)| {
                    let interfaces = interfaces
                        .iter()
                        .map(|(name, props)| {
                            let props = props
                                .iter()
                                .map(|(key, value)| (key.clone(), value.try_clone().unwrap()))
                                .collect();
                            (name.clone(), props)
                        })
                        .collect();
                    (path.clone(), interfaces)
                })
                .collect()
        }
    }

    const ADAPTER: &str = "/org/bluez/hci0";
    const HEADSET: &str = "/org/bluez/hci0/dev_00_00_00_00_00_01";
    const STRANGER: &str = "/org/bluez/hci0/dev_00_00_00_00_00_02";

    fn object(interface: &str, props: &[(&str, OwnedValue)]) -> HashMap<String, HashMap<String, OwnedValue>> {
        HashMap::from([(
            interface.to_owned(),
            props
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.try_clone().unwrap()))
                .collect(),
        )])
    }

    /// A powered adapter alone.
    fn adapter_only() -> Tree {
        HashMap::from([(
            OwnedObjectPath::try_from(ADAPTER).unwrap(),
            object(IF_ADAPTER, &[("Powered", OwnedValue::from(true))]),
        )])
    }

    /// A powered adapter alone, that some client is discovering with.
    fn scanning_adapter() -> Tree {
        HashMap::from([(
            OwnedObjectPath::try_from(ADAPTER).unwrap(),
            object(
                IF_ADAPTER,
                &[("Powered", OwnedValue::from(true)), ("Discovering", OwnedValue::from(true))],
            ),
        )])
    }

    /// A private bus with `tree` served as BlueZ, and a client connection on it.
    async fn bluez(
        tree: Arc<std::sync::Mutex<Tree>>,
    ) -> (tokio::process::Child, Connection, Connection) {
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
        let service = zbus::connection::Builder::address(address.trim())
            .unwrap()
            .name(BLUEZ)
            .unwrap()
            .serve_at("/", BluezTree(tree))
            .unwrap()
            .build()
            .await
            .unwrap();
        let client = zbus::connection::Builder::address(address.trim())
            .unwrap()
            .build()
            .await
            .unwrap();
        (daemon, service, client)
    }

    async fn changed(service: &Connection, path: &str, interface: &str, key: &str, value: OwnedValue) {
        service
            .emit_signal(
                None::<&str>,
                path,
                IF_PROPERTIES,
                "PropertiesChanged",
                &(interface, HashMap::from([(key.to_owned(), value)]), Vec::<String>::new()),
            )
            .await
            .unwrap();
    }

    /// The next snapshot the session sends, if one comes within `wait`.
    async fn next_snapshot(
        receiver: &mut cosmic::iced::futures::channel::mpsc::Receiver<Message>,
        wait: Duration,
    ) -> Option<Arc<Snapshot>> {
        match tokio::time::timeout(wait, receiver.next()).await {
            Ok(Some(Message::Module(ModuleEvent::Bluetooth(Event::Snapshot(snapshot))))) => {
                Some(snapshot)
            }
            _ => None,
        }
    }

    #[tokio::test]
    async fn a_shut_popup_hears_only_the_objects_the_cell_draws_during_a_scan() {
        let mut tree = scanning_adapter();
        tree.insert(
            OwnedObjectPath::try_from(HEADSET).unwrap(),
            object(IF_DEVICE, &[("Paired", OwnedValue::from(true)), ("Connected", OwnedValue::from(false))]),
        );
        tree.insert(
            OwnedObjectPath::try_from(STRANGER).unwrap(),
            object(IF_DEVICE, &[("Paired", OwnedValue::from(false)), ("Connected", OwnedValue::from(false))]),
        );
        let (mut daemon, service, client) = bluez(Arc::new(tree.into())).await;
        let (mut sender, mut receiver) = cosmic::iced::futures::channel::mpsc::channel(8);
        let worker = tokio::spawn(async move { session_on(&mut sender, false, client).await });
        let first = next_snapshot(&mut receiver, Duration::from_secs(5)).await.unwrap();
        assert_eq!(first.bar_key(), BarKey::On { connected: 0, battery: None });

        // A device the cell cannot count is not followed: even a change the
        // cell would draw never reaches the bar.
        changed(&service, STRANGER, IF_DEVICE, "Connected", OwnedValue::from(true)).await;
        assert!(next_snapshot(&mut receiver, Duration::from_millis(500)).await.is_none());

        // The paired headset is followed, battery and all.
        changed(&service, HEADSET, IF_DEVICE, "Connected", OwnedValue::from(true)).await;
        let snapshot = next_snapshot(&mut receiver, Duration::from_secs(2)).await.unwrap();
        assert_eq!(snapshot.bar_key(), BarKey::On { connected: 1, battery: None });
        service
            .emit_signal(
                None::<&str>,
                "/",
                IF_OBJECT_MANAGER,
                "InterfacesAdded",
                &(
                    OwnedObjectPath::try_from(HEADSET).unwrap(),
                    object(IF_BATTERY, &[("Percentage", OwnedValue::from(80u8))]),
                ),
            )
            .await
            .unwrap();
        // A battery at 80% is not drawn, so it is not a frame either.
        assert!(next_snapshot(&mut receiver, Duration::from_millis(500)).await.is_none());
        changed(&service, HEADSET, IF_BATTERY, "Percentage", OwnedValue::from(30u8)).await;
        let snapshot = next_snapshot(&mut receiver, Duration::from_secs(2)).await.unwrap();
        assert_eq!(snapshot.bar_key(), BarKey::On { connected: 1, battery: Some((30, 1)) });

        changed(&service, ADAPTER, IF_ADAPTER, "Powered", OwnedValue::from(false)).await;
        let snapshot = next_snapshot(&mut receiver, Duration::from_secs(2)).await.unwrap();
        assert_eq!(snapshot.bar_key(), BarKey::Off);

        worker.abort();
        daemon.kill().await.unwrap();
        daemon.wait().await.unwrap();
    }

    #[tokio::test]
    async fn an_object_growing_under_an_unfollowed_device_rereads_the_tree() {
        let tree = Arc::new(std::sync::Mutex::new(scanning_adapter()));
        let (mut daemon, service, client) = bluez(tree.clone()).await;
        let (mut sender, mut receiver) = cosmic::iced::futures::channel::mpsc::channel(8);
        let worker = tokio::spawn(async move { session_on(&mut sender, false, client).await });
        next_snapshot(&mut receiver, Duration::from_secs(5)).await.unwrap();
        let stranger = |connected: bool| {
            object(
                IF_DEVICE,
                &[
                    ("Paired", OwnedValue::from(false)),
                    ("Connected", OwnedValue::from(connected)),
                ],
            )
        };
        // Found by someone else's scan: a stranger, so not followed.
        service
            .emit_signal(
                None::<&str>,
                "/",
                IF_OBJECT_MANAGER,
                "InterfacesAdded",
                &(OwnedObjectPath::try_from(STRANGER).unwrap(), stranger(false)),
            )
            .await
            .unwrap();
        assert!(next_snapshot(&mut receiver, Duration::from_millis(500)).await.is_none());
        // It connects: `Connected` goes unheard, but the transport that
        // appears under it is heard, and the session reads the tree again.
        tree.lock().unwrap().insert(
            OwnedObjectPath::try_from(STRANGER).unwrap(),
            stranger(true),
        );
        changed(&service, STRANGER, IF_DEVICE, "Connected", OwnedValue::from(true)).await;
        service
            .emit_signal(
                None::<&str>,
                "/",
                IF_OBJECT_MANAGER,
                "InterfacesAdded",
                &(
                    OwnedObjectPath::try_from(format!("{STRANGER}/fd0")).unwrap(),
                    object("org.bluez.MediaTransport1", &[]),
                ),
            )
            .await
            .unwrap();
        let snapshot = next_snapshot(&mut receiver, Duration::from_secs(2)).await.unwrap();
        assert_eq!(snapshot.bar_key(), BarKey::On { connected: 1, battery: None });
        // Connected, it is followed now, so its disconnect is heard directly.
        tree.lock().unwrap().insert(
            OwnedObjectPath::try_from(STRANGER).unwrap(),
            stranger(false),
        );
        changed(&service, STRANGER, IF_DEVICE, "Connected", OwnedValue::from(false)).await;
        let snapshot = next_snapshot(&mut receiver, Duration::from_secs(2)).await.unwrap();
        assert_eq!(snapshot.bar_key(), BarKey::On { connected: 0, battery: None });
        worker.abort();
        daemon.kill().await.unwrap();
        daemon.wait().await.unwrap();
    }

    #[tokio::test]
    async fn without_a_scan_any_device_that_connects_is_heard() {
        let mut tree = adapter_only();
        tree.insert(
            OwnedObjectPath::try_from(STRANGER).unwrap(),
            object(IF_DEVICE, &[("Paired", OwnedValue::from(false)), ("Connected", OwnedValue::from(false))]),
        );
        let (mut daemon, service, client) = bluez(Arc::new(tree.into())).await;
        let (mut sender, mut receiver) = cosmic::iced::futures::channel::mpsc::channel(8);
        let worker = tokio::spawn(async move { session_on(&mut sender, false, client).await });
        next_snapshot(&mut receiver, Duration::from_secs(5)).await.unwrap();
        // Trusted but never paired, and nothing new appears under it: only
        // its own `Connected` says it is there.
        changed(&service, STRANGER, IF_DEVICE, "Connected", OwnedValue::from(true)).await;
        let snapshot = next_snapshot(&mut receiver, Duration::from_secs(2)).await.unwrap();
        assert_eq!(snapshot.bar_key(), BarKey::On { connected: 1, battery: None });
        worker.abort();
        daemon.kill().await.unwrap();
        daemon.wait().await.unwrap();
    }

    #[tokio::test]
    async fn a_scan_ending_rereads_what_happened_unheard_during_it() {
        let mut tree = scanning_adapter();
        tree.insert(
            OwnedObjectPath::try_from(STRANGER).unwrap(),
            object(IF_DEVICE, &[("Paired", OwnedValue::from(false)), ("Connected", OwnedValue::from(false))]),
        );
        let tree = Arc::new(std::sync::Mutex::new(tree));
        let (mut daemon, service, client) = bluez(tree.clone()).await;
        let (mut sender, mut receiver) = cosmic::iced::futures::channel::mpsc::channel(8);
        let worker = tokio::spawn(async move { session_on(&mut sender, false, client).await });
        next_snapshot(&mut receiver, Duration::from_secs(5)).await.unwrap();
        // The stranger connects during the scan, unheard.
        {
            let mut tree = tree.lock().unwrap();
            tree.insert(
                OwnedObjectPath::try_from(STRANGER).unwrap(),
                object(IF_DEVICE, &[("Paired", OwnedValue::from(false)), ("Connected", OwnedValue::from(true))]),
            );
            tree.insert(OwnedObjectPath::try_from(ADAPTER).unwrap(), adapter_only().into_values().next().unwrap());
        }
        changed(&service, STRANGER, IF_DEVICE, "Connected", OwnedValue::from(true)).await;
        assert!(next_snapshot(&mut receiver, Duration::from_millis(500)).await.is_none());
        // The scan ends: the whole tree is heard again, and read again.
        changed(&service, ADAPTER, IF_ADAPTER, "Discovering", OwnedValue::from(false)).await;
        let snapshot = next_snapshot(&mut receiver, Duration::from_secs(2)).await.unwrap();
        assert_eq!(snapshot.bar_key(), BarKey::On { connected: 1, battery: None });
        // And from then on, the stranger's own changes are heard.
        changed(&service, STRANGER, IF_DEVICE, "Connected", OwnedValue::from(false)).await;
        let snapshot = next_snapshot(&mut receiver, Duration::from_secs(2)).await.unwrap();
        assert_eq!(snapshot.bar_key(), BarKey::On { connected: 0, battery: None });
        worker.abort();
        daemon.kill().await.unwrap();
        daemon.wait().await.unwrap();
    }

    fn powered_state() -> State {
        let mut state = State::default();
        let _ = state.update(Event::Snapshot(Arc::new(Snapshot {
            adapter: Some(Adapter {
                path: ADAPTER.into(),
                powered: true,
                ..Adapter::default()
            }),
            devices: Vec::new(),
        })));
        state
    }

    #[test]
    fn closing_the_popup_stops_only_the_bars_own_scan() {
        let mut state = powered_state();
        // Someone else's scan: nothing of the bar's to stop.
        assert_eq!(state.update(Event::Closed).units(), 0);

        let _ = state.update(Event::SetDiscovering(true));
        assert_ne!(state.scan, Scan::Off);
        let _ = state.update(Event::Started(Ok(())));
        assert_eq!(state.update(Event::Closed).units(), 1);
        assert_eq!(state.scan, Scan::Off);
        assert_eq!(state.update(Event::Closed).units(), 0);
    }

    #[test]
    fn powering_the_adapter_off_ends_the_bars_scan() {
        let mut state = powered_state();
        let _ = state.update(Event::SetDiscovering(true));
        let _ = state.update(Event::Started(Ok(())));
        let _ = state.update(Event::Snapshot(Arc::new(Snapshot {
            adapter: Some(Adapter {
                path: ADAPTER.into(),
                powered: false,
                ..Adapter::default()
            }),
            devices: Vec::new(),
        })));
        assert_eq!(state.scan, Scan::Off);
        assert_eq!(state.update(Event::Closed).units(), 0);
    }

    #[test]
    fn a_scan_that_starts_after_the_popup_closed_is_stopped() {
        let mut state = powered_state();
        let _ = state.update(Event::SetDiscovering(true));
        // Closed while `StartDiscovery` was in flight: that stop can overtake
        // the start, so the start's answer stops it again.
        let _ = state.update(Event::Closed);
        assert_eq!(state.update(Event::Started(Ok(()))).units(), 1);
        // A scan the popup is still showing is left alone.
        let _ = state.update(Event::SetDiscovering(true));
        assert_eq!(state.update(Event::Started(Ok(()))).units(), 0);
        assert_ne!(state.scan, Scan::Off);
    }

    #[tokio::test]
    async fn continuous_discovery_signals_do_not_starve_popup_updates() {
        let (mut daemon, service, client) = bluez(Arc::new(adapter_only().into())).await;
        let (mut sender, mut receiver) = cosmic::iced::futures::channel::mpsc::channel(8);
        let worker = tokio::spawn(async move { session_on(&mut sender, true, client).await });
        assert!(matches!(
            receiver.next().await,
            Some(Message::Module(ModuleEvent::Bluetooth(Event::Snapshot(_))))
        ));
        let flood = tokio::spawn(async move {
            for count in 0..60 {
                let changed =
                    HashMap::from([("Powered".to_string(), OwnedValue::from(count % 2 == 0))]);
                service
                    .emit_signal(
                        None::<&str>,
                        "/org/bluez/hci0",
                        IF_PROPERTIES,
                        "PropertiesChanged",
                        &(IF_ADAPTER, changed, Vec::<String>::new()),
                    )
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let update = tokio::time::timeout(Duration::from_millis(400), receiver.next()).await;
        flood.abort();
        worker.abort();
        assert!(matches!(
            update,
            Ok(Some(Message::Module(ModuleEvent::Bluetooth(
                Event::Snapshot(_)
            ))))
        ));
        daemon.kill().await.unwrap();
        daemon.wait().await.unwrap();
    }

    #[tokio::test]
    async fn a_closed_cached_bus_connection_is_replaced() {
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
        let open = || async {
            zbus::connection::Builder::address(address.trim())?
                .build()
                .await
        };
        let original = open().await.unwrap();
        let mut slot = Some(original.clone());
        original.close().await.unwrap();
        let replacement = reuse_or_connect(&mut slot, open()).await.unwrap();
        assert!(!replacement.is_closed());
        let proxy = zbus::fdo::DBusProxy::new(&replacement).await.unwrap();
        assert!(!proxy.list_names().await.unwrap().is_empty());
        replacement.close().await.unwrap();
        daemon.kill().await.unwrap();
        daemon.wait().await.unwrap();
    }
}
