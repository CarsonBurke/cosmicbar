//! Volume: the default sink and the default source, straight from libpulse.
//!
//! A dedicated thread owns a threaded mainloop and one context subscribed to
//! sink, source, server and sink-input events, so every change — a media key,
//! pwvucontrol, a bluetooth headset connecting, an app opening a stream —
//! reaches the bar as a push. Nothing here shells out to `pactl`, and volume is
//! written through `Introspector::set_*_volume_by_index`.
//!
//! Waybar parity: `modules/pulseaudio.jsonc` (`{icon} {volume}%` for the sink,
//! `󰍬 {volume}%` for the source, its `format-icons` glyphs, dimmed when muted,
//! scroll to change, right-click to mute, click for a mixer) and
//! `scripts/volume.sh` (steps clamped to 0..=100). The tooltip that only named
//! the device becomes a real mixer: sliders, mute toggles, device switching and
//! per-application streams.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use cosmic::{Apply, Element};
use cosmic::app::Task;
use cosmic::iced::futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use cosmic::iced::futures::{SinkExt, Stream, StreamExt};
use cosmic::iced::{Alignment, Length, Subscription};
use cosmic::widget;

use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::introspect::{Introspector, SinkInfo, SinkInputInfo, SourceInfo};
use libpulse_binding::context::subscribe::{Facility, InterestMaskSet};
use libpulse_binding::context::{Context, FlagSet, State as ContextState};
use libpulse_binding::def::PortAvailable;
use libpulse_binding::mainloop::threaded::Mainloop;
use libpulse_binding::proplist::{Proplist, properties};
use libpulse_binding::volume::{ChannelVolumes, Volume};

use crate::bar::Message;
use crate::modules::niri::{self, AppIcon};
use crate::modules::pointer::Pointer;
use crate::modules::{Ctx, ModuleEvent};
use crate::popup::{self, Card, Chip};
use crate::theme::Island;

/// waybar painted `#pulseaudio` with `@volume`, which mocha maps to mantle.
pub const ISLAND: Island = Island::Start;

/// nf-md-volume_low / _medium / _high: `format-icons.default` in
/// `pulseaudio.jsonc`, picked by level exactly as waybar did.
const SPEAKER: [&str; 3] = ["\u{f057f}", "\u{f0580}", "\u{f057e}"];
/// nf-md-volume_off: `format-icons.default-muted`.
const SPEAKER_MUTED: &str = "\u{f075f}";
/// nf-md-headphones / _off: `format-icons.headphone{,-muted}`.
const HEADPHONE: &str = "\u{f02cb}";
const HEADPHONE_MUTED: &str = "\u{f07ce}";
/// nf-md-headset / _off: `format-icons.headset{,-muted}`.
const HEADSET: &str = "\u{f02ce}";
const HEADSET_MUTED: &str = "\u{f02d0}";
/// nf-md-microphone / _off: `format-source{,-muted}`.
const MIC: &str = "\u{f036c}";
const MIC_MUTED: &str = "\u{f036d}";
/// A device's name on its chip in the quick settings, in characters.
const DEVICE_CHIP: usize = 14;
/// A device's name on its row in the sound menu, in characters.
const DEVICE_ROW: usize = 34;
/// An application's name and its stream's title on a mixer row, in characters.
const STREAM_ROW: usize = 40;

/// What a device row leads with, so a list of outputs reads as headphones, a
/// monitor and a receiver before a single name is read. nf-md-speaker;
/// monitor; audio_input_rca, for S/PDIF out to an amplifier;
/// tune_vertical, for a software sink such as an equalizer; webcam.
/// Headphones, headsets and microphones use the bar cell's own glyphs. The
/// font's bluetooth variants are drawn at half the size of the rest, so
/// bluetooth is said in words beside the name instead.
const DEVICE_SPEAKER: &str = "\u{f04c3}";
const DEVICE_DISPLAY: &str = "\u{f0379}";
const DEVICE_DIGITAL: &str = "\u{f186b}";
const DEVICE_VIRTUAL: &str = "\u{f066a}";
const DEVICE_WEBCAM: &str = "\u{f05a0}";
/// nf-md-chevron_down / _up: the unplugged devices folded under a list, and
/// unfolded.
const FOLDED: &str = "\u{f0140}";
const UNFOLDED: &str = "\u{f0143}";
/// The column the mute toggles lead with, and an application's icon above its
/// toggle: every slider in the popup starts at the same x, and every name
/// starts over its slider.
const LEAD: f32 = 30.0;
/// An application's icon in the mixer: as tall as its name and title together.
const APP_ICON: u16 = 22;
/// The column a device row's glyph is centred in. A row is inset by its own
/// highlight's padding, so this is [`LEAD`] less that inset on both sides:
/// the glyph then sits on the same centre line as the mute toggle above it.
const GLYPH_BOX: f32 = LEAD - 2.0 * popup::ROW_INSET_X;
/// Between a device row's glyph and its name: the inset taken off the glyph's
/// column given back, so the names start where the sliders above them do.
const ROW_NAME_GAP: f32 = popup::ROW_GAP + popup::ROW_INSET_X;
/// `media.name`s that only say a stream exists. Browsers name every tab's
/// stream `Playback`, and SDL and ALSA clients their library: printed under
/// the app's name they are noise, not a title.
const GENERIC_TITLES: &[&str] = &[
    "playback",
    "audio stream",
    "audiostream",
    "audio",
    "output",
    "alsa playback",
    "simple directmedia layer",
    "sdl audio",
    "pulseaudio stream",
];

/// Step per wheel notch. `volume.sh` defaulted to 1, but its keybinds pass 5.
const STEP: u32 = 5;
/// Ceiling, matching `volume.sh`'s `MAX=100`: no software over-amplification.
const MAX_PCT: u32 = 100;
/// The widest level the cell shows, so it holds its width while the level
/// moves under the wheel.
const WIDEST: &str = "100%";
/// How many daemon snapshots an unreached target survives before the bar goes
/// back to telling the truth. Guards against a device that clamps or ignores
/// the value we asked for.
const TARGET_PATIENCE: u8 = 6;
const TARGET_TIMEOUT: Duration = Duration::from_secs(2);

/// Reconnect ladder for a daemon that is down or restarting, as in `mlqd.rs`.
const RECONNECT_BACKOFF_SECS: [u64; 5] = [1, 2, 5, 10, 30];
/// A session that lasted this long was healthy: the next failure starts the
/// ladder over instead of inheriting an old outage's delay.
const STABLE_SESSION: Duration = Duration::from_secs(60);
/// A context that has not reached `Ready` by then is not going to.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Which mixer object a command or a target refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Sink,
    Source,
    /// One application's stream into a sink.
    Stream,
}

/// What a device's hardware is: the bar cell picks waybar's headphone and
/// headset glyphs from it instead of always drawing a speaker, and the sound
/// menu leads each device's row with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Form {
    #[default]
    Speaker,
    Headphone,
    Headset,
    /// Audio carried to a monitor or a TV over its video cable.
    Display,
    /// S/PDIF, optical or coaxial: a receiver or an amplifier on the far end.
    Digital,
    Microphone,
    Webcam,
}

impl Form {
    /// The bar cell's glyph. Only headphones and headsets have their own in
    /// waybar's `format-icons`; everything else that plays is a speaker.
    fn glyph(self, muted: bool, pct: u32) -> &'static str {
        match (self, muted) {
            (Self::Headphone, false) => HEADPHONE,
            (Self::Headphone, true) => HEADPHONE_MUTED,
            (Self::Headset, false) => HEADSET,
            (Self::Headset, true) => HEADSET_MUTED,
            (Self::Microphone | Self::Webcam, false) => MIC,
            (Self::Microphone | Self::Webcam, true) => MIC_MUTED,
            (_, true) => SPEAKER_MUTED,
            // waybar split `default` into thirds by level.
            (_, false) => SPEAKER[level(pct)],
        }
    }

    /// Which form `hint` names, if any. Port names (`analog-output-headphones`,
    /// `hdmi-output-0`, `[In] Mic2`), port descriptions, icon names
    /// (`audio-headset-bluetooth`) and descriptions all spell it in passing,
    /// so this looks for the word rather than matching the whole.
    fn named_in(hint: &str) -> Option<Self> {
        let hint = hint.to_ascii_lowercase();
        let has = |words: &[&str]| words.iter().any(|word| hint.contains(word));
        // Before `headphone`: a headset's port is often `headphone` and
        // `headset` both, and the headset is the more specific.
        if has(&["headset", "hands-free", "handsfree", "handset"]) {
            Some(Self::Headset)
        } else if has(&["headphone", "earpiece", "earbud"]) {
            Some(Self::Headphone)
        } else if has(&["hdmi", "displayport", "video-display", "television"]) || hint == "tv" {
            Some(Self::Display)
        } else if has(&["iec958", "spdif", "s/pdif", "optical", "toslink"]) {
            Some(Self::Digital)
        } else if has(&["webcam", "camera"]) {
            Some(Self::Webcam)
        } else if has(&["microphone"]) || says_mic(&hint) {
            Some(Self::Microphone)
        } else if has(&["speaker", "lineout", "line-out", "line out"]) {
            Some(Self::Speaker)
        } else {
            None
        }
    }

    /// Whether a device of `kind` can be this: a sink is never a microphone,
    /// and a source is never a speaker, whatever its card's icon says.
    fn fits(self, kind: Kind) -> bool {
        match self {
            Self::Speaker | Self::Headphone | Self::Display => kind == Kind::Sink,
            Self::Microphone | Self::Webcam => kind == Kind::Source,
            Self::Headset | Self::Digital => true,
        }
    }
}

/// Whether `hint` has `mic` as a word of its own, or numbered: `mic`, `mic1`,
/// `front-mic`, but not `dynamic` or `micro-usb`.
fn says_mic(hint: &str) -> bool {
    hint.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| {
        word.strip_prefix("mic")
            .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// How a device is attached, which is what tells two outputs of the same form
/// apart: the speakers on the desk and the ones in the monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    Bluetooth,
    Usb,
    Hdmi,
    DisplayPort,
    /// A display link the driver could not tell apart: `HDMI / DisplayPort`.
    HdmiOrDp,
    Spdif,
    /// On the PCI bus: the motherboard's codec or a sound card.
    Builtin,
    /// No hardware at all: a null sink, an equalizer's virtual device.
    Virtual,
}

impl Transport {
    fn label(self) -> &'static str {
        match self {
            Self::Bluetooth => "bluetooth",
            Self::Usb => "USB",
            Self::Hdmi => "HDMI",
            Self::DisplayPort => "DisplayPort",
            Self::HdmiOrDp => "HDMI/DP",
            Self::Spdif => "S/PDIF",
            Self::Builtin => "built-in",
            Self::Virtual => "virtual",
        }
    }
}

/// What the server says about a device that hints at its form and transport.
#[derive(Debug, Default, Clone)]
struct Hints<'a> {
    /// `device.form_factor`: what the driver says outright, when it does.
    form_factor: Option<String>,
    /// `device.icon_name`, which pulseaudio derives from the same facts.
    icon: Option<String>,
    /// `device.bus`: `usb`, `pci`, `bluetooth`.
    bus: Option<String>,
    /// `device.api`: `alsa`, `bluez5`; absent on a software device.
    api: Option<String>,
    /// `device.class`: `sound`, or `filter`/`abstract` for a software one.
    class: Option<String>,
    /// The active port's name and description, which carry the jack.
    port: Option<&'a str>,
    port_description: Option<&'a str>,
    description: &'a str,
}

impl<'a> Hints<'a> {
    fn read(
        proplist: &Proplist,
        port: Option<&'a str>,
        port_description: Option<&'a str>,
        description: &'a str,
    ) -> Self {
        Self {
            form_factor: proplist.get_str(properties::DEVICE_FORM_FACTOR),
            icon: proplist.get_str(properties::DEVICE_ICON_NAME),
            bus: proplist.get_str(properties::DEVICE_BUS),
            api: proplist.get_str(properties::DEVICE_API),
            class: proplist.get_str(properties::DEVICE_CLASS),
            port,
            port_description,
            description,
        }
    }

    /// The form, from the most deliberate hint to the least: the driver's own
    /// form factor, then the jack the device plays through (the card's icon
    /// is one per card, so every output of a USB interface would otherwise be
    /// its speakers), then the icon, then the free-text description.
    fn form(&self, kind: Kind) -> Form {
        // A webcam's microphone sits on a port named `mic` like any other, so
        // the camera is looked for in every hint before the port gets a say.
        let webcam = [
            self.form_factor.as_deref(),
            self.icon.as_deref(),
            Some(self.description),
        ]
        .into_iter()
        .flatten()
        .any(|hint| Form::named_in(hint) == Some(Form::Webcam));
        if kind == Kind::Source && webcam {
            return Form::Webcam;
        }
        [
            self.form_factor.as_deref(),
            self.port,
            self.port_description,
            self.icon.as_deref(),
            Some(self.description),
        ]
        .into_iter()
        .flatten()
        .filter_map(Form::named_in)
        .find(|form| form.fits(kind))
        .unwrap_or(match kind {
            Kind::Source => Form::Microphone,
            _ => Form::Speaker,
        })
    }

    fn transport(&self, form: Form) -> Option<Transport> {
        let bluetooth =
            self.api.as_deref() == Some("bluez5") || self.bus.as_deref() == Some("bluetooth");
        // A filter-chain or an equalizer declares itself; failing that, a
        // device with neither an API nor a bus has no hardware behind it.
        let software = matches!(self.class.as_deref(), Some("filter" | "abstract"))
            || (self.api.is_none() && self.bus.is_none());
        Some(match (bluetooth, form, self.bus.as_deref()) {
            (true, _, _) => Transport::Bluetooth,
            (_, Form::Display, _) => self.display_link(),
            (_, Form::Digital, _) => Transport::Spdif,
            _ if software => Transport::Virtual,
            (_, _, Some("usb")) => Transport::Usb,
            // Another bus (`isa`, `platform`, `firewire`) is real hardware,
            // but nothing a label would make clearer.
            (_, _, Some("pci")) => Transport::Builtin,
            _ => return None,
        })
    }

    /// Which cable a display's sound goes down. The description is asked
    /// first: it names the connector the driver found (`Digital Stereo
    /// (HDMI)`), where the port of a GPU that drives both is often
    /// `HDMI / DisplayPort` whichever is plugged in.
    fn display_link(&self) -> Transport {
        [Some(self.description), self.port_description, self.port]
            .into_iter()
            .flatten()
            .map(str::to_ascii_lowercase)
            .find_map(|hint| {
                let hdmi = hint.contains("hdmi");
                let dp = hint.contains("displayport") || hint.starts_with("dp-");
                match (hdmi, dp) {
                    (true, true) => Some(Transport::HdmiOrDp),
                    (true, false) => Some(Transport::Hdmi),
                    (false, true) => Some(Transport::DisplayPort),
                    (false, false) => None,
                }
            })
            .unwrap_or(Transport::Hdmi)
    }

    /// The name a row shows. A display's sink is described after the GPU's
    /// audio function, `Radeon High Definition Audio Controller Digital
    /// Stereo (HDMI) [U32R59x]`, and the monitor is the bracketed tail: that
    /// is the name the user knows it by, and the one the display popup uses.
    fn label(&self, form: Form) -> String {
        let monitor = (form == Form::Display)
            .then(|| self.description.strip_suffix(']')?.rsplit_once('['))
            .flatten()
            .map(|(_, monitor)| monitor.trim())
            .filter(|monitor| !monitor.is_empty());
        monitor.unwrap_or(self.description).to_owned()
    }
}

/// waybar's `format-icons.default` is a three-element array indexed by level.
fn level(pct: u32) -> usize {
    match pct {
        0..33 => 0,
        33..66 => 1,
        _ => 2,
    }
}

/// A sink or source as the bar needs it: enough to render and to write back.
#[derive(Debug, Clone)]
pub struct Device {
    index: u32,
    name: String,
    /// What the device is called on screen: its description, or the part of
    /// it the user knows the device by (see `Hints::label`).
    label: String,
    pct: u32,
    /// Channel count, so a volume write keeps the device's channel layout.
    channels: u8,
    mute: bool,
    form: Form,
    transport: Option<Transport>,
    /// False when the jack of the device's active port reports nothing
    /// plugged in: a card's headphone output with no headphones in it, which
    /// can be picked and then plays to nothing.
    plugged: bool,
}

impl Device {
    /// The glyph its row leads with: what it is.
    fn icon(&self) -> &'static str {
        match self.form {
            Form::Headphone => HEADPHONE,
            Form::Headset => HEADSET,
            Form::Display => DEVICE_DISPLAY,
            Form::Digital => DEVICE_DIGITAL,
            Form::Microphone => MIC,
            Form::Webcam => DEVICE_WEBCAM,
            Form::Speaker if self.transport == Some(Transport::Virtual) => DEVICE_VIRTUAL,
            Form::Speaker => DEVICE_SPEAKER,
        }
    }
}

/// One application's stream into a sink.
#[derive(Debug, Clone)]
pub struct AppStream {
    index: u32,
    /// `application.name`, falling back to the process binary.
    app: String,
    /// `media.name`: the track or tab title, when the app sets one that says
    /// more than that it is playing (see `GENERIC_TITLES`).
    title: Option<String>,
    /// The sink it plays into, which is not always the default one.
    sink: u32,
    /// Names its icon may go by, most specific first: `application.icon_name`,
    /// the sandbox's app id, `application.id`, the binary.
    icon_names: Vec<String>,
    pct: u32,
    channels: u8,
    mute: bool,
    /// False for streams whose volume the server will not let us set.
    writable: bool,
    corked: bool,
}

impl AppStream {
    /// What its icon is cached under: its most specific icon name. A stream
    /// with none has nothing to look up, and draws no icon.
    fn icon_key(&self) -> Option<&str> {
        self.icon_names.first().map(String::as_str)
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    /// Which sink and source are the defaults right now.
    Server {
        sink: Option<String>,
        source: Option<String>,
    },
    Sinks(Arc<Vec<Device>>),
    Sources(Arc<Vec<Device>>),
    Streams(Arc<Vec<AppStream>>),
    /// The context is gone; the module hides until it comes back.
    Gone,
    /// Wheel over the bar cell, in notches (positive raises).
    Scroll(f32),
    SetVolume(Kind, u32, u32),
    ToggleMute(Kind, u32),
    /// Mute the default sink, whatever it is right now: the bar cell speaks for
    /// the default, so a right-click on it cannot name an index.
    MuteDefault,
    SetDefault(Kind, String),
    /// Show or hide the unplugged devices of one kind.
    Unplugged(Kind),
    /// An application's icon, resolved off the render path, by app name.
    Icon(String, AppIcon),
    /// The lookup for this key never finished.
    IconLost(String),
    /// A command reached the pulse thread; the daemon's own event carries the
    /// resulting state, so there is nothing to apply here.
    Sent,
    Expire(Kind, u32, Instant),
    Rejected(Kind, u32, Instant),
    MuteRejected,
    /// A command could not be handed over at all.
    Failed(String),
}

#[derive(Debug, Default)]
pub struct State {
    connected: bool,
    default_sink: Option<String>,
    default_source: Option<String>,
    sinks: Arc<Vec<Device>>,
    sources: Arc<Vec<Device>>,
    streams: Arc<Vec<AppStream>>,
    /// Volume the user just asked for, per (kind, index), with the number of
    /// snapshots it may still wait for. Scrolling three notches inside one
    /// frame has to add 15%, not 5% three times, so the next step is computed
    /// from the target rather than from the last snapshot.
    targets: HashMap<(Kind, u32), (u32, u8, Instant)>,
    /// Fractional wheel travel not yet worth a step.
    wheel: f32,
    error: Option<String>,
    /// The kinds whose unplugged devices are unfolded. Kept across openings:
    /// whoever unfolds them wants to see them, and a list that folded itself
    /// again every time would have to be asked again every time.
    unfolded: HashSet<Kind>,
    /// Application icons by `AppStream::icon_key`; `None` while the lookup
    /// runs. Keyed by icon name rather than app name: every Electron app
    /// calls itself `Chromium`.
    icons: HashMap<String, Option<AppIcon>>,
    /// The popup is on screen: the only place app icons are drawn, so the
    /// only time they are looked up.
    open: bool,
}

impl State {
    /// One pulse connection, popup or not: the bar's own text needs sink and
    /// source state, and the same subscription already carries the sink-input
    /// detail the popup mixes, so there is nothing left to gate on `open`.
    pub fn subscription(&self, _open: bool) -> Subscription<Message> {
        Subscription::run(events).map(event_message)
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Server { sink, source } => {
                if self.default_sink != sink {
                    self.targets.retain(|&(kind, _), _| kind != Kind::Sink);
                }
                if self.default_source != source {
                    self.targets.retain(|&(kind, _), _| kind != Kind::Source);
                }
                self.default_sink = sink;
                self.default_source = source;
                self.connected = true;
                Task::none()
            }
            Event::Sinks(sinks) => {
                self.sinks = sinks;
                self.connected = true;
                self.settle(Kind::Sink);
                Task::none()
            }
            Event::Sources(sources) => {
                self.sources = sources;
                self.connected = true;
                self.settle(Kind::Source);
                Task::none()
            }
            Event::Streams(streams) => {
                self.streams = streams;
                self.connected = true;
                self.settle(Kind::Stream);
                match self.open {
                    true => self.find_icons(),
                    false => Task::none(),
                }
            }
            Event::Unplugged(kind) => {
                if !self.unfolded.remove(&kind) {
                    self.unfolded.insert(kind);
                }
                Task::none()
            }
            Event::Icon(key, icon) => {
                self.icons.insert(key, Some(icon));
                Task::none()
            }
            Event::IconLost(key) => {
                self.icons.remove(&key);
                Task::none()
            }
            Event::Gone => {
                self.connected = false;
                self.targets.clear();
                Task::none()
            }
            Event::Scroll(notches) => {
                self.wheel += notches;
                let steps = self.wheel.trunc();
                if steps == 0.0 {
                    return Task::none();
                }
                self.wheel -= steps;
                let Some(sink) = self.sink() else {
                    return Task::none();
                };
                let (index, channels) = (sink.index, sink.channels);
                let current = self.target(Kind::Sink, index).unwrap_or(sink.pct);
                let wanted =
                    (current as f32 + steps * STEP as f32).clamp(0.0, MAX_PCT as f32) as u32;
                if wanted == current {
                    return Task::none();
                }
                let (expiry, deadline) = self.aim(Kind::Sink, index, wanted);
                Task::batch([
                    expiry,
                    send(Command::Volume {
                        kind: Kind::Sink,
                        index,
                        channels,
                        pct: wanted,
                        deadline,
                    }),
                ])
            }
            Event::SetVolume(kind, index, pct) => {
                let pct = pct.min(MAX_PCT);
                let Some(channels) = self.channels(kind, index) else {
                    return Task::none();
                };
                let (expiry, deadline) = self.aim(kind, index, pct);
                Task::batch([
                    expiry,
                    send(Command::Volume {
                        kind,
                        index,
                        channels,
                        pct,
                        deadline,
                    }),
                ])
            }
            Event::ToggleMute(kind, index) => {
                let Some(mute) = self.muted(kind, index) else {
                    return Task::none();
                };
                send(Command::Mute {
                    kind,
                    index,
                    mute: !mute,
                })
            }
            Event::MuteDefault => match self.sink() {
                Some(sink) => send(Command::Mute {
                    kind: Kind::Sink,
                    index: sink.index,
                    mute: !sink.mute,
                }),
                None => Task::none(),
            },
            Event::SetDefault(kind, name) => send(Command::Default { kind, name }),
            Event::Sent => {
                self.error = None;
                Task::none()
            }
            Event::Expire(kind, index, deadline) => {
                if self
                    .targets
                    .get(&(kind, index))
                    .is_some_and(|target| target.2 == deadline)
                {
                    self.targets.remove(&(kind, index));
                    return send(Command::Resync);
                }
                Task::none()
            }
            Event::Rejected(kind, index, deadline) => {
                if self
                    .targets
                    .get(&(kind, index))
                    .is_some_and(|target| target.2 == deadline)
                {
                    self.targets.remove(&(kind, index));
                    self.error = Some("Audio server refused the volume change".into());
                }
                Task::none()
            }
            Event::Failed(error) => {
                self.targets.clear();
                self.error = Some(error);
                Task::none()
            }
            Event::MuteRejected => {
                self.error = Some("Audio server refused the mute change".into());
                Task::none()
            }
        }
    }

    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        if !self.connected {
            return None;
        }
        let sink = self.sink()?;
        let palette = ctx.palette;
        let mut row = widget::Row::new().spacing(8).align_y(Alignment::Center);

        // waybar's `group/pulseaudio` drew the microphone first.
        if let Some(source) = self.source() {
            let pct = self.shown(Kind::Source, source.index, source.pct);
            row = row.push(crate::theme::label_fixed(
                if source.mute { MIC_MUTED } else { MIC },
                format!("{pct}%"),
                WIDEST,
                ctx.font_size,
                // `.source-muted` dimmed the mic to `@hover-fg`.
                cosmic::theme::Text::Color(if source.mute {
                    palette.overlay0
                } else {
                    palette.fg()
                }),
            ));
        }

        let pct = self.shown(Kind::Sink, sink.index, sink.pct);
        row = row.push(crate::theme::label_fixed(
            sink.form.glyph(sink.mute, pct),
            format!("{pct}%"),
            WIDEST,
            ctx.font_size,
            // A muted output is the state worth noticing, so it goes red
            // rather than taking waybar's flat dimming.
            cosmic::theme::Text::Color(if sink.mute { palette.red } else { palette.fg() }),
        ));

        // Right-click (mute) is the bar's own, from `Modules::right_click`, so
        // every cell answers the same button the same way.
        Some(Pointer::new(row.into()).on_wheel(wheel).wrap())
    }

    /// Nothing here changes on its own between events.
    pub fn fast_tick(&self, _open: bool) -> bool {
        false
    }

    /// Mirrors `popup`'s own test, so the bar can ask which cells are
    /// clickable without building any popup's contents.
    pub fn has_popup(&self) -> bool {
        self.connected
    }

    /// The sound popover. The header says where sound is going and how loud,
    /// as the control center's tile would; under it each direction is one
    /// block, its level first and then every device it could be, the one in
    /// use marked and each a row that makes it the default. Whatever is
    /// playing closes the card, each application with its own level.
    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        if !self.connected {
            return None;
        }
        // The bar cell's own glyph: the header says what the cell that
        // opened it says, muted included.
        let (glyph, state, on) = match self.sink() {
            Some(sink) => {
                let pct = self.shown(Kind::Sink, sink.index, sink.pct);
                let level = match sink.mute {
                    true => "muted".to_owned(),
                    false => format!("{pct}%"),
                };
                (
                    sink.form.glyph(sink.mute, pct),
                    format!("{} · {level}", sink.label),
                    !sink.mute,
                )
            }
            None => (SPEAKER_MUTED, "no output".to_owned(), false),
        };
        let card = Card::new()
            .block(popup::status_header(glyph, "Sound", state, on, [], ctx))
            .maybe(self.device_list(ctx, Kind::Sink, true))
            .maybe(self.device_list(ctx, Kind::Source, true));
        Some(self.playing(card, ctx).build())
    }

    /// Output and input as the quick settings show them: one slider each with
    /// its mute toggle and level, and the device's name. With more than one
    /// device of either kind the name is a chip that opens `devices`, the
    /// sound menu beside the quick settings, its chevron saying whether it is
    /// the one open. What is playing stays in the volume's own popup; quick
    /// settings are the system's levels, not its media.
    pub fn levels(&self, ctx: &Ctx, devices: Message, open: bool) -> Vec<Element<'_, Message>> {
        if !self.connected {
            return Vec::new();
        }
        let switchable = self.switchable();
        let mut levels: Vec<Element<'_, Message>> = [
            (Kind::Sink, self.sink()),
            (Kind::Source, self.source()),
        ]
        .into_iter()
        .filter_map(|(kind, device)| {
            let device = device?;
            let pct = self.shown(kind, device.index, device.pct);
            let name = popup::elide(&device.label, DEVICE_CHIP);
            let name: Element<'_, Message> = match switchable {
                true => popup::disclosure(name, open, ctx, devices.clone()),
                // Nothing to switch to: a name, not a control.
                false => popup::detail(name, ctx).into(),
            };
            Some(
                widget::Row::new()
                    .push(self.slider_row(ctx, kind, device.index, pct, device.mute, true))
                    .push(crate::theme::text_fixed(
                        pct.to_string(),
                        "100",
                        ctx.small(),
                        cosmic::theme::Text::Color(ctx.palette.muted()),
                    ))
                    .push(name)
                    .spacing(popup::GAP)
                    .align_y(Alignment::Center)
                    .into(),
            )
        })
        .collect();
        levels.extend(self.error_line(ctx));
        levels
    }

    /// Whether there is another output or input to switch to, which is what
    /// the sound menu is for.
    pub fn switchable(&self) -> bool {
        self.sinks.len() > 1 || self.sources.len() > 1
    }

    /// The sound menu beside the quick settings: every output and input, the
    /// one in use marked, each a row that makes it the default. The levels
    /// stay in the quick settings beside it, so this is the devices alone.
    pub fn devices(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        if !self.connected {
            return None;
        }
        let card = Card::new()
            .block(popup::title("Sound", ctx))
            .maybe(self.device_list(ctx, Kind::Sink, false))
            .maybe(self.device_list(ctx, Kind::Source, false))
            .maybe(self.error_line(ctx));
        Some(card.build())
    }

    /// One kind's devices under its heading, as a [`popup::choice`] list:
    /// the one in use first and lit, every row pressable. With `level`, the device in use's level
    /// leads the block, so the slider sits with the list it belongs to; the
    /// quick settings carry their own. `None` when the server reports none.
    fn device_list(&self, ctx: &Ctx, kind: Kind, level: bool) -> Option<Element<'_, Message>> {
        let (heading, all, current) = match kind {
            Kind::Sink => ("output", &self.sinks, self.sink()),
            Kind::Source => ("input", &self.sources, self.source()),
            Kind::Stream => return None,
        };
        if all.is_empty() {
            return None;
        }
        let mut block = popup::column().push(popup::section(heading, ctx));
        if level && let Some(device) = current {
            let pct = self.shown(kind, device.index, device.pct);
            block = block.push(Self::level_row(
                ctx,
                kind,
                device.index,
                pct,
                device.mute,
                true,
                device.form.glyph(device.mute, pct),
            ));
        }
        let unfolded = self.unfolded.contains(&kind);
        let (shown, unplugged) = fold(all, current.map(|device| device.index), unfolded);
        // Keyed by device: picking one lifts it to the top, and the keyboard
        // focus that picked it has to go along rather than stay on the row
        // that slid into its old place.
        let rows = crate::keyed::spaced(
            ROW_SPACING,
            shown.into_iter().map(|device| {
                let used = current.is_some_and(|current| current.index == device.index);
                (device.name.as_str(), device_row(ctx, kind, device, used))
            }),
        );
        // Beside the rows rather than among them: a widget's state follows
        // its index in its column, and a fold row whose index moved with
        // every row it unfolded would hand its keyboard focus to a device.
        let list = widget::Column::new()
            .spacing(ROW_SPACING)
            .push(rows)
            .push_maybe((unplugged > 0).then(|| fold_row(ctx, kind, unplugged, unfolded)));
        Some(block.push(list).into())
    }

    /// The streams that are playing, each with its own level, and the last
    /// error, closing the volume popup's `card`. Paused streams are left out:
    /// a browser keeps one open per tab that ever made a sound.
    fn playing<'a>(&'a self, mut card: Card<'a>, ctx: &Ctx) -> Card<'a> {
        let live: Vec<&AppStream> = self.streams.iter().filter(|s| !s.corked).collect();
        if !live.is_empty() {
            let list = popup::column().push(popup::section("playing", ctx));
            let mut streams = widget::Column::new().spacing(popup::GAP * 2.0);
            for stream in live {
                streams = streams.push(self.stream_entry(ctx, stream));
            }
            // How many applications are playing is the session's business, not
            // the bar's, so this is the block that scrolls.
            card = card.list(list.push(streams));
        }
        card.maybe(self.error_line(ctx))
    }

    /// One application in the mixer: its icon and name, what it is playing
    /// and where when that is not the default output, and its level.
    fn stream_entry<'a>(&'a self, ctx: &Ctx, stream: &'a AppStream) -> Element<'a, Message> {
        // A stream on another output is the one the user would not expect
        // to hear where they are listening, so it says where it is.
        let route = (self.sink().map(|sink| sink.index) != Some(stream.sink))
            .then(|| at(&self.sinks, stream.sink))
            .flatten()
            .map(|sink| format!("on {}", sink.label));
        let about = [stream.title.clone(), route]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let about = (!about.is_empty()).then(|| popup::elide(&about, STREAM_ROW).into_owned());
        let identity = widget::Row::new()
            .push(
                self.app_icon(stream)
                    .apply(widget::container)
                    .width(Length::Fixed(LEAD))
                    .align_x(Alignment::Center),
            )
            .push(
                popup::lines()
                    .push(popup::one_line(
                        popup::item(popup::elide(&stream.app, STREAM_ROW), ctx)
                            .class(cosmic::theme::Text::Color(ctx.palette.fg())),
                    ))
                    .push_maybe(about.map(|about| popup::one_line(popup::detail(about, ctx)))),
            )
            .spacing(popup::ROW_GAP)
            .align_y(Alignment::Center);
        let pct = self.shown(Kind::Stream, stream.index, stream.pct);
        popup::lines()
            .spacing(popup::GAP)
            .push(identity)
            .push(Self::level_row(
                ctx,
                Kind::Stream,
                stream.index,
                pct,
                stream.mute,
                stream.writable,
                Form::Speaker.glyph(stream.mute, pct),
            ))
            .into()
    }

    /// The icon an application's stream leads with: its themed icon, the
    /// letter tile the taskbar would draw for it, or the same space empty
    /// while the lookup runs, so nothing moves when it lands.
    fn app_icon<'a>(&'a self, stream: &AppStream) -> Element<'a, Message> {
        match stream.icon_key().and_then(|key| self.icons.get(key)) {
            Some(Some(AppIcon::File(handle))) => {
                widget::icon::icon(handle.clone()).size(APP_ICON).into()
            }
            Some(Some(AppIcon::Letter(letter))) => niri::letter_tile(letter, APP_ICON),
            _ => widget::space::horizontal()
                .width(Length::Fixed(f32::from(APP_ICON)))
                .height(Length::Fixed(f32::from(APP_ICON)))
                .into(),
        }
    }

    /// The popup came on screen or left it. Opening looks up the icons of
    /// whatever started playing while it was shut.
    /// Told after every message, so only a change does anything.
    pub fn set_open(&mut self, open: bool) -> Task<Message> {
        let was = std::mem::replace(&mut self.open, open);
        match open && !was {
            true => self.find_icons(),
            false => Task::none(),
        }
    }

    /// Look up the icon of every application that started playing since the
    /// last snapshot, on a blocking thread: the lookup reads icon themes and
    /// desktop entries, which is no work for the frame that draws it.
    ///
    /// Paused streams are skipped, as the mixer skips them: a browser keeps
    /// one per tab that ever made a sound, and their icons are looked up
    /// when they play.
    fn find_icons(&mut self) -> Task<Message> {
        let mut lookups = Vec::new();
        for stream in self.streams.iter().filter(|stream| !stream.corked) {
            let Some(key) = stream.icon_key() else {
                continue;
            };
            if self.icons.contains_key(key) {
                continue;
            }
            self.icons.insert(key.to_owned(), None);
            let key = key.to_owned();
            let (app, names) = (stream.app.clone(), stream.icon_names.clone());
            lookups.push(Task::future(async move {
                let icon = tokio::task::spawn_blocking(move || app_icon(&app, &names)).await;
                cosmic::Action::App(event_message(match icon {
                    Ok(icon) => Event::Icon(key, icon),
                    // The lookup panicked: forget it was asked, so the next
                    // snapshot asks again instead of leaving the row blank.
                    Err(_) => Event::IconLost(key),
                }))
            }));
        }
        Task::batch(lookups)
    }

    /// The last command the audio server refused, if it still stands.
    fn error_line(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        self.error.as_ref().map(|error| {
            popup::detail(error.as_str(), ctx)
                .class(cosmic::theme::Text::Color(ctx.palette.red))
                .into()
        })
    }

    /// A level in the sound popover: the mute toggle leading, wearing the
    /// glyph the bar cell would, then the slider and the level it is at. The
    /// toggle leads because it is what a glance at a silent popover looks
    /// for, and because it puts every slider in the card on one left edge.
    fn level_row<'a>(
        ctx: &Ctx,
        kind: Kind,
        index: u32,
        pct: u32,
        mute: bool,
        writable: bool,
        glyph: &'static str,
    ) -> Element<'a, Message> {
        let palette = ctx.palette;
        let meter: Element<'a, Message> = match writable {
            true => popup::slider(
                0..=MAX_PCT,
                pct,
                move |pct| event_message(Event::SetVolume(kind, index, pct)),
                ctx,
            )
            // A muted device keeps its level; the slider says it is not live.
            .muted(mute)
            .into(),
            false => popup::detail("fixed volume", ctx).width(Length::Fill).into(),
        };
        let glyph = crate::theme::glyph_text(glyph, ctx.body())
            .width(Length::Fill)
            .align_x(Alignment::Center);
        // Muted is the state worth seeing from across the card, so the glyph
        // goes red as the bar cell's does; live, it takes the chip's ink.
        let glyph = match mute {
            true => glyph.class(cosmic::theme::Text::Color(palette.red)),
            false => glyph,
        };
        let toggle = widget::button::custom(glyph)
            .width(Length::Fixed(LEAD))
            .padding([popup::CHIP_PAD, 0.0])
            .class(crate::theme::chip(palette))
            .on_press(event_message(Event::ToggleMute(kind, index)));
        widget::Row::new()
            .push(toggle)
            .push(meter)
            .push(crate::theme::text_fixed(
                format!("{pct}%"),
                "100%",
                ctx.small(),
                cosmic::theme::Text::Color(match mute {
                    true => palette.muted(),
                    false => palette.accent(),
                }),
            ))
            .spacing(popup::ROW_GAP)
            .align_y(Alignment::Center)
            .into()
    }

    /// The quick settings' slider: the level with its mute toggle after it.
    fn slider_row<'a>(
        &self,
        ctx: &Ctx,
        kind: Kind,
        index: u32,
        pct: u32,
        mute: bool,
        writable: bool,
    ) -> Element<'a, Message> {
        let meter: Element<'a, Message> = if writable {
            popup::slider(
                0..=MAX_PCT,
                pct,
                move |pct| event_message(Event::SetVolume(kind, index, pct)),
                ctx,
            )
            // A muted device keeps its level; the slider says it is not live.
            .muted(mute)
            .into()
        } else {
            popup::detail("fixed volume", ctx).into()
        };
        popup::split(
            meter,
            [popup::icon_chip(
                match (kind, mute) {
                    (Kind::Source, true) => MIC_MUTED,
                    (Kind::Source, false) => MIC,
                    (_, true) => SPEAKER_MUTED,
                    (_, false) => SPEAKER[2],
                },
                Chip::Plain,
                ctx,
                Some(event_message(Event::ToggleMute(kind, index))),
            )],
        )
        .into()
    }

    fn sink(&self) -> Option<&Device> {
        find(&self.sinks, self.default_sink.as_deref())
    }

    fn source(&self) -> Option<&Device> {
        find(&self.sources, self.default_source.as_deref())
    }

    /// The percentage to render: the pending target while one is outstanding,
    /// so scrolling and dragging feel immediate.
    fn shown(&self, kind: Kind, index: u32, actual: u32) -> u32 {
        self.target(kind, index).unwrap_or(actual)
    }

    fn target(&self, kind: Kind, index: u32) -> Option<u32> {
        self.targets.get(&(kind, index)).map(|&(pct, _, _)| pct)
    }

    fn aim(&mut self, kind: Kind, index: u32, pct: u32) -> (Task<Message>, Instant) {
        let deadline = Instant::now() + TARGET_TIMEOUT;
        self.targets
            .insert((kind, index), (pct, TARGET_PATIENCE, deadline));
        (
            Task::future(async move {
                tokio::time::sleep_until(deadline.into()).await;
                cosmic::Action::App(event_message(Event::Expire(kind, index, deadline)))
            }),
            deadline,
        )
    }

    /// Drop targets the daemon has caught up with, and give up on the ones it
    /// keeps refusing rather than lying in the bar forever.
    fn settle(&mut self, kind: Kind) {
        let State {
            targets,
            sinks,
            sources,
            streams,
            ..
        } = self;
        targets.retain(|&(target_kind, index), (pct, patience, _)| {
            if target_kind != kind {
                return true;
            }
            let actual = match target_kind {
                Kind::Sink => at(sinks, index).map(|device| device.pct),
                Kind::Source => at(sources, index).map(|device| device.pct),
                Kind::Stream => stream_at(streams, index).map(|stream| stream.pct),
            };
            let Some(actual) = actual else {
                // The object is gone; so is any target for it.
                return false;
            };
            if actual.abs_diff(*pct) <= 1 {
                return false;
            }
            *patience = patience.saturating_sub(1);
            *patience > 0
        });
    }

    fn channels(&self, kind: Kind, index: u32) -> Option<u8> {
        match kind {
            Kind::Sink => at(&self.sinks, index).map(|device| device.channels),
            Kind::Source => at(&self.sources, index).map(|device| device.channels),
            Kind::Stream => stream_at(&self.streams, index).map(|stream| stream.channels),
        }
    }

    fn muted(&self, kind: Kind, index: u32) -> Option<bool> {
        match kind {
            Kind::Sink => at(&self.sinks, index).map(|device| device.mute),
            Kind::Source => at(&self.sources, index).map(|device| device.mute),
            Kind::Stream => stream_at(&self.streams, index).map(|stream| stream.mute),
        }
    }
}

/// Wrap a module event for the bar's message type.
fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Volume(event))
}

/// Wheel handler, as a plain `fn` so [`Pointer`] never has to box a closure.
fn wheel(notches: f32) -> Message {
    event_message(Event::Scroll(notches))
}

fn find<'a>(devices: &'a [Device], name: Option<&str>) -> Option<&'a Device> {
    let name = name?;
    devices.iter().find(|device| device.name == name)
}

fn at(devices: &[Device], index: u32) -> Option<&Device> {
    devices.iter().find(|device| device.index == index)
}

fn stream_at(streams: &[AppStream], index: u32) -> Option<&AppStream> {
    streams.iter().find(|stream| stream.index == index)
}

/// Between the rows of a device list: tighter than [`popup::GAP`], since a
/// row's own inset already parts one highlight from the next.
const ROW_SPACING: f32 = 2.0;

/// One device in a list: what it is, its name, how it is attached and
/// anything that would make choosing it a surprise. The one in use heads the
/// list on a row that stays lit, in the accent and checked; an unplugged one
/// is faint, since choosing it plays to nothing.
fn device_row<'a>(ctx: &Ctx, kind: Kind, device: &'a Device, used: bool) -> Element<'a, Message> {
    let palette = ctx.palette;
    let ink = match (used, device.plugged) {
        (true, _) => palette.accent(),
        (false, true) => palette.fg(),
        (false, false) => palette.faint(),
    };
    let state = match (device.plugged, device.mute) {
        (false, _) => Some("unplugged"),
        (true, true) => Some("muted"),
        (true, false) => None,
    };
    let about = [device.transport.map(Transport::label), state]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    let name = widget::Row::new()
        .push(
            popup::lead_glyph(device.icon(), ctx.body())
                .class(cosmic::theme::Text::Color(ink))
                .width(Length::Fixed(GLYPH_BOX)),
        )
        .push(popup::one_line(
            popup::item(popup::elide(&device.label, DEVICE_ROW), ctx)
                .class(cosmic::theme::Text::Color(ink)),
        ))
        .spacing(ROW_NAME_GAP)
        .align_y(Alignment::Center);
    let about = popup::detail(about, ctx).class(cosmic::theme::Text::Color(match used {
        true => palette.muted(),
        false => palette.faint(),
    }));
    popup::choice(
        popup::split(name, [about.into()]),
        used,
        ctx,
        // The default too, though choosing it again changes nothing: a row
        // that turned inert as the pick landed would take the keyboard focus
        // that picked it down with it.
        Some(event_message(Event::SetDefault(kind, device.name.clone()))),
    )
}

/// The row that folds a list's unplugged devices away and back.
fn fold_row<'a>(ctx: &Ctx, kind: Kind, unplugged: usize, unfolded: bool) -> Element<'a, Message> {
    let faint = cosmic::theme::Text::Color(ctx.palette.faint());
    let (chevron, label) = match unfolded {
        true => (UNFOLDED, "hide unplugged".to_owned()),
        false => (FOLDED, format!("{unplugged} unplugged")),
    };
    popup::row(
        widget::Row::new()
            .push(
                popup::lead_glyph(chevron, ctx.small())
                    .class(faint)
                    .width(Length::Fixed(GLYPH_BOX)),
            )
            .push(popup::detail(label, ctx).class(faint))
            .spacing(ROW_NAME_GAP)
            .align_y(Alignment::Center),
        ctx.palette,
        Some(event_message(Event::Unplugged(kind))),
    )
}

/// A device list's rows and how many unplugged devices it can fold away.
///
/// The one in use leads: it is what the level above the list is the level
/// of, and the first thing anyone opening the list is checking. The rest keep
/// the server's order, plugged before unplugged, so picking another lifts it
/// to the top and puts the one it replaced back where the server lists it,
/// and nothing else moves relative to anything else. Unplugged ones are shown only while
/// `unfolded`, except the one in use: whatever its jack says, it is where
/// sound is going, and it is the answer to why nothing can be heard.
fn fold(all: &[Device], current: Option<u32>, unfolded: bool) -> (Vec<&Device>, usize) {
    let used = |device: &Device| Some(device.index) == current;
    let foldable = |device: &Device| !device.plugged && !used(device);
    let unplugged = all.iter().filter(|device| foldable(device)).count();
    let mut shown: Vec<&Device> = all
        .iter()
        .filter(|device| unfolded || !foldable(device))
        .collect();
    // Stable, so each tier keeps the server's order.
    shown.sort_by_key(|device| (!used(device), !device.plugged));
    (shown, unplugged)
}

/// An application's icon: the first of its names a theme or a desktop entry
/// knows, else the letter tile its name draws as. Each lookup is cached for
/// the process, beside the taskbar's.
fn app_icon(app: &str, names: &[String]) -> AppIcon {
    names
        .iter()
        .map(String::as_str)
        .chain([app])
        .map(niri::resolve)
        .find(|icon| matches!(icon, AppIcon::File(_)))
        .unwrap_or_else(|| niri::resolve(app))
}

/*----------------------------------------------------------------------------
    the pulse thread
----------------------------------------------------------------------------*/

/// What the bar asks the pulse thread to do.
#[derive(Debug)]
enum Command {
    /// Failed subscription or snapshot: reconnect rather than keep stale state.
    SessionFailed(&'static str),
    /// A subscription event: re-read this facility.
    Dirty(Option<Facility>),
    /// Re-read everything, for a fresh listener.
    Resync,
    /// The context changed state; the worker re-checks it.
    State,
    Volume {
        kind: Kind,
        index: u32,
        channels: u8,
        pct: u32,
        deadline: Instant,
    },
    Mute {
        kind: Kind,
        index: u32,
        mute: bool,
    },
    Default {
        kind: Kind,
        name: String,
    },
}

impl Command {
    /// Commands with the same key supersede each other: a flick of the wheel
    /// must reach the daemon as one volume write, not one per notch.
    fn key(&self) -> Option<(u8, Kind, u32)> {
        match self {
            Self::Volume { kind, index, .. } => Some((0, *kind, *index)),
            Self::Mute { kind, index, .. } => Some((1, *kind, *index)),
            Self::Default { kind, .. } => Some((2, *kind, 0)),
            // Refresh requests fold into a facility set instead.
            Self::Dirty(_) | Self::Resync | Self::State | Self::SessionFailed(_) => None,
        }
    }
}

/// The pulse thread, started on first use and kept for the life of the process.
static PULSE: LazyLock<Pulse> = LazyLock::new(Pulse::start);

struct Pulse {
    /// `Sender` is not `Sync`, so the shared handle sits behind a mutex that is
    /// only ever held for the duration of one send.
    commands: Mutex<Sender<Command>>,
    /// Where snapshots go. Replaced whenever the bar restarts the subscription,
    /// which is why the thread outlives any single stream.
    listener: Mutex<Option<UnboundedSender<Event>>>,
}

impl Pulse {
    fn start() -> Self {
        let (commands, requests) = mpsc::channel();
        let waker = commands.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("cosmicbar-pulse".into())
            .spawn(move || worker(&requests, &waker))
        {
            log::error!("pulse thread: {error}");
        }
        Self {
            commands: Mutex::new(commands),
            listener: Mutex::new(None),
        }
    }

    fn send(&self, command: Command) -> Result<(), String> {
        self.commands
            .lock()
            .map_err(|_| "pulse thread poisoned".to_owned())?
            .send(command)
            .map_err(|_| "pulse thread gone".to_owned())
    }

    /// Called from the pulse thread and from its introspection callbacks.
    fn emit(&self, event: Event) {
        if let Ok(listener) = self.listener.lock()
            && let Some(sender) = listener.as_ref()
        {
            let _ = sender.unbounded_send(event);
        }
    }

    /// Point the thread at a fresh receiver and ask for a full snapshot.
    fn listen(&self) -> UnboundedReceiver<Event> {
        let (sender, receiver) = unbounded();
        if let Ok(mut listener) = self.listener.lock() {
            *listener = Some(sender);
        }
        let _ = self.send(Command::Resync);
        receiver
    }
}

/// Hand a command to the pulse thread from `update`, off the render path.
fn send(command: Command) -> Task<Message> {
    Task::future(async move {
        cosmic::Action::App(event_message(match PULSE.send(command) {
            Ok(()) => Event::Sent,
            Err(error) => Event::Failed(error),
        }))
    })
}

fn events() -> impl Stream<Item = Event> {
    cosmic::iced::stream::channel(8, async move |mut sender| {
        let mut events = PULSE.listen();
        while let Some(event) = events.next().await {
            if sender.send(event).await.is_err() {
                return;
            }
        }
    })
}

/// Owns the mainloop and context for the life of the process, reconnecting on
/// its own so a `systemctl --user restart pipewire` needs no bar restart.
fn worker(commands: &Receiver<Command>, waker: &Sender<Command>) {
    let mut attempt = 0usize;
    loop {
        let started = Instant::now();
        if let Err(error) = session(commands, waker) {
            log::debug!("pulse session ended: {error}");
        }
        PULSE.emit(Event::Gone);
        if started.elapsed() >= STABLE_SESSION {
            attempt = 0;
        }
        let delay = Duration::from_secs(RECONNECT_BACKOFF_SECS[attempt.min(4)]);
        attempt = attempt.saturating_add(1);
        // Blocking drain: commands issued against a dead context are dropped.
        let deadline = Instant::now() + delay;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match commands.recv_timeout(left) {
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// One connection's worth of events. Returns when the context is lost.
fn session(commands: &Receiver<Command>, waker: &Sender<Command>) -> Result<(), String> {
    let mut mainloop = Mainloop::new().ok_or("no pulse mainloop")?;
    let mut proplist = Proplist::new().ok_or("no pulse proplist")?;
    let _ = proplist.set_str(properties::APPLICATION_NAME, "cosmicbar");
    let _ = proplist.set_str(properties::APPLICATION_ID, "dev.cosmicbar.Bar");
    let mut context =
        Context::new_with_proplist(&mainloop, "cosmicbar", &proplist).ok_or("no pulse context")?;

    // Every state change wakes this thread through the command channel, so
    // there is no need for `Mainloop::wait`/`signal`, which would mean sharing
    // the mainloop with a callback running on the mainloop's own thread.
    let state_waker = waker.clone();
    context.set_state_callback(Some(Box::new(move || {
        let _ = state_waker.send(Command::State);
    })));
    context
        .connect(None, FlagSet::NOFLAGS, None)
        .map_err(|error| format!("connect: {error}"))?;
    mainloop
        .start()
        .map_err(|error| format!("mainloop: {error}"))?;

    let outcome = run(&mut mainloop, &mut context, commands, waker);

    mainloop.lock();
    context.set_state_callback(None);
    context.set_subscribe_callback(None);
    context.disconnect();
    mainloop.unlock();
    mainloop.stop();
    outcome
}

fn run(
    mainloop: &mut Mainloop,
    context: &mut Context,
    commands: &Receiver<Command>,
    waker: &Sender<Command>,
) -> Result<(), String> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        mainloop.lock();
        let state = context.get_state();
        mainloop.unlock();
        match state {
            ContextState::Ready => break,
            ContextState::Failed | ContextState::Terminated => return Err("context failed".into()),
            _ => {}
        }
        let left = deadline
            .checked_duration_since(Instant::now())
            .ok_or("context never became ready")?;
        match commands.recv_timeout(left) {
            Ok(_) => continue,
            Err(RecvTimeoutError::Timeout) => return Err("context never became ready".into()),
            Err(RecvTimeoutError::Disconnected) => return Err("bar gone".into()),
        }
    }

    let dirty_waker = waker.clone();
    mainloop.lock();
    context.set_subscribe_callback(Some(Box::new(move |facility, _operation, _index| {
        let _ = dirty_waker.send(Command::Dirty(facility));
    })));
    // SERVER carries default-device changes; SINK_INPUT the per-application
    // streams the popup mixes.
    let subscription_waker = waker.clone();
    let _ = context.subscribe(
        InterestMaskSet::SINK
            | InterestMaskSet::SOURCE
            | InterestMaskSet::SERVER
            | InterestMaskSet::SINK_INPUT,
        move |success| {
            if !success {
                let _ = subscription_waker.send(Command::SessionFailed("subscription refused"));
            }
        },
    );
    refresh(&context.introspect(), Refresh::ALL, waker);
    mainloop.unlock();

    let mut batch: Vec<Command> = Vec::new();
    loop {
        match commands.recv() {
            Ok(command) => batch.push(command),
            Err(_) => return Err("bar gone".into()),
        }
        while let Ok(command) = commands.try_recv() {
            batch.push(command);
        }
        coalesce(&mut batch);

        if let Some(error) = batch.iter().find_map(|command| match command {
            Command::SessionFailed(error) => Some(*error),
            _ => None,
        }) {
            return Err(error.into());
        }

        mainloop.lock();
        if context.get_state() != ContextState::Ready {
            mainloop.unlock();
            return Err("context lost".into());
        }
        let mut wanted = Refresh::NONE;
        for command in batch.drain(..) {
            match command {
                Command::State => {}
                Command::SessionFailed(_) => unreachable!("handled before locking the mainloop"),
                Command::Dirty(facility) => wanted |= Refresh::of(facility),
                Command::Resync => wanted |= Refresh::ALL,
                Command::Volume {
                    kind,
                    index,
                    channels,
                    pct,
                    deadline,
                } => {
                    let mut volumes = ChannelVolumes::default();
                    volumes.set(channels.max(1), from_pct(pct));
                    let mut introspect = context.introspect();
                    match kind {
                        Kind::Sink => {
                            introspect.set_sink_volume_by_index(
                                index,
                                &volumes,
                                Some(volume_result(kind, index, deadline)),
                            );
                        }
                        Kind::Source => {
                            introspect.set_source_volume_by_index(
                                index,
                                &volumes,
                                Some(volume_result(kind, index, deadline)),
                            );
                        }
                        Kind::Stream => {
                            introspect.set_sink_input_volume(
                                index,
                                &volumes,
                                Some(volume_result(kind, index, deadline)),
                            );
                        }
                    }
                }
                Command::Mute { kind, index, mute } => {
                    let mut introspect = context.introspect();
                    match kind {
                        Kind::Sink => {
                            introspect.set_sink_mute_by_index(
                                index,
                                mute,
                                Some(mute_result(kind, waker)),
                            );
                        }
                        Kind::Source => {
                            introspect.set_source_mute_by_index(
                                index,
                                mute,
                                Some(mute_result(kind, waker)),
                            );
                        }
                        Kind::Stream => {
                            introspect.set_sink_input_mute(
                                index,
                                mute,
                                Some(mute_result(kind, waker)),
                            );
                        }
                    }
                }
                Command::Default { kind, name } => match kind {
                    Kind::Source => {
                        context.set_default_source(&name, |_ok| {});
                    }
                    _ => {
                        context.set_default_sink(&name, |_ok| {});
                    }
                },
            }
        }
        if wanted != Refresh::NONE {
            refresh(&context.introspect(), wanted, waker);
        }
        mainloop.unlock();
    }
}

/// Read back an acknowledged mute write even if no subscription event arrives.
fn mute_result(kind: Kind, waker: &Sender<Command>) -> Box<dyn FnMut(bool)> {
    let waker = waker.clone();
    Box::new(move |success| {
        if success {
            let facility = match kind {
                Kind::Sink => Facility::Sink,
                Kind::Source => Facility::Source,
                Kind::Stream => Facility::SinkInput,
            };
            let _ = waker.send(Command::Dirty(Some(facility)));
        } else {
            PULSE.emit(Event::MuteRejected);
        }
    })
}

/// Report a refused write even when it produces no subscription event.
fn volume_result(kind: Kind, index: u32, deadline: Instant) -> Box<dyn FnMut(bool)> {
    Box::new(move |success| {
        if !success {
            PULSE.emit(Event::Rejected(kind, index, deadline));
        }
    })
}

/// Keep only the last command per key, in place, preserving order.
fn coalesce(batch: &mut Vec<Command>) {
    if batch.len() < 2 {
        return;
    }
    let mut seen: Vec<(u8, Kind, u32)> = Vec::new();
    let mut keep = vec![true; batch.len()];
    for (position, command) in batch.iter().enumerate().rev() {
        if let Some(key) = command.key() {
            if seen.contains(&key) {
                keep[position] = false;
            } else {
                seen.push(key);
            }
        }
    }
    let mut position = 0;
    batch.retain(|_| {
        let kept = keep[position];
        position += 1;
        kept
    });
}

/// Which facilities a refresh should re-read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Refresh(u8);

impl Refresh {
    const NONE: Self = Self(0);
    const SERVER: Self = Self(1);
    const SINKS: Self = Self(2);
    const SOURCES: Self = Self(4);
    const STREAMS: Self = Self(8);
    const ALL: Self = Self(15);

    /// A server change can move the default device, so it also re-reads both
    /// device lists; that is one extra round trip on a rare event.
    fn of(facility: Option<Facility>) -> Self {
        match facility {
            Some(Facility::Sink) => Self::SINKS,
            Some(Facility::Source) => Self::SOURCES,
            Some(Facility::SinkInput) => Self::STREAMS,
            Some(Facility::Server) => Self(Self::SERVER.0 | Self::SINKS.0 | Self::SOURCES.0),
            _ => Self::NONE,
        }
    }

    fn has(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl std::ops::BitOrAssign for Refresh {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// Issue the introspection queries for `wanted`. Each result callback owns its
/// own accumulator and emits one snapshot when the list ends.
fn refresh(introspect: &Introspector, wanted: Refresh, waker: &Sender<Command>) {
    if wanted.has(Refresh::SERVER) {
        let _ = introspect.get_server_info(|info| {
            PULSE.emit(Event::Server {
                sink: info.default_sink_name.as_deref().map(str::to_owned),
                source: info.default_source_name.as_deref().map(str::to_owned),
            });
        });
    }
    if wanted.has(Refresh::SINKS) {
        let mut devices = Vec::new();
        let waker = waker.clone();
        let _ = introspect.get_sink_info_list(move |result| match result {
            ListResult::Item(info) => devices.push(sink_device(info)),
            ListResult::End => PULSE.emit(Event::Sinks(Arc::new(std::mem::take(&mut devices)))),
            ListResult::Error => {
                let _ = waker.send(Command::SessionFailed("sink snapshot failed"));
            }
        });
    }
    if wanted.has(Refresh::SOURCES) {
        let mut devices = Vec::new();
        let waker = waker.clone();
        let _ = introspect.get_source_info_list(move |result| match result {
            // A monitor source is a sink's loopback, never something you would
            // pick as a microphone.
            ListResult::Item(info) if info.monitor_of_sink.is_none() => {
                devices.push(source_device(info));
            }
            ListResult::Item(_) => {}
            ListResult::End => PULSE.emit(Event::Sources(Arc::new(std::mem::take(&mut devices)))),
            ListResult::Error => {
                let _ = waker.send(Command::SessionFailed("source snapshot failed"));
            }
        });
    }
    if wanted.has(Refresh::STREAMS) {
        let mut streams = Vec::new();
        let waker = waker.clone();
        let _ = introspect.get_sink_input_info_list(move |result| match result {
            ListResult::Item(info) => streams.push(app_stream(info)),
            ListResult::End => PULSE.emit(Event::Streams(Arc::new(std::mem::take(&mut streams)))),
            ListResult::Error => {
                let _ = waker.send(Command::SessionFailed("stream snapshot failed"));
            }
        });
    }
}

fn sink_device(info: &SinkInfo) -> Device {
    let port = info.active_port.as_deref();
    device(
        Kind::Sink,
        info.index,
        info.name.as_deref(),
        info.description.as_deref(),
        &info.proplist,
        port.map(|port| (port.name.as_deref(), port.description.as_deref(), port.available)),
        &info.volume,
        info.mute,
    )
}

fn source_device(info: &SourceInfo) -> Device {
    let port = info.active_port.as_deref();
    device(
        Kind::Source,
        info.index,
        info.name.as_deref(),
        info.description.as_deref(),
        &info.proplist,
        port.map(|port| (port.name.as_deref(), port.description.as_deref(), port.available)),
        &info.volume,
        info.mute,
    )
}

/// The active port as `(name, description, availability)`: sinks and sources
/// carry the same three fields in two different types.
type Port<'a> = (Option<&'a str>, Option<&'a str>, PortAvailable);

#[allow(clippy::too_many_arguments)]
fn device(
    kind: Kind,
    index: u32,
    name: Option<&str>,
    description: Option<&str>,
    proplist: &Proplist,
    port: Option<Port<'_>>,
    volume: &ChannelVolumes,
    mute: bool,
) -> Device {
    let name = name.unwrap_or_default().to_owned();
    let description = describe(description, &name);
    let hints = Hints::read(
        proplist,
        port.and_then(|(name, _, _)| name),
        port.and_then(|(_, description, _)| description),
        &description,
    );
    let form = hints.form(kind);
    Device {
        index,
        label: hints.label(form),
        transport: hints.transport(form),
        form,
        // `Unknown` is most ports: only a jack that can sense a plug says no.
        plugged: !matches!(port, Some((_, _, PortAvailable::No))),
        name,
        pct: to_pct(volume.avg()),
        channels: volume.len(),
        mute,
    }
}

fn app_stream(info: &SinkInputInfo) -> AppStream {
    let app = info
        .proplist
        .get_str(properties::APPLICATION_NAME)
        .or_else(|| {
            info.proplist
                .get_str(properties::APPLICATION_PROCESS_BINARY)
        })
        .or_else(|| info.name.as_deref().map(str::to_owned))
        .unwrap_or_else(|| format!("stream {}", info.index));
    let title = info
        .proplist
        .get_str(properties::MEDIA_NAME)
        .filter(|title| telling(title, &app));
    let mut icon_names: Vec<String> = [
        properties::APPLICATION_ICON_NAME,
        // Flatpak and snap streams carry the sandbox's app id, which is the
        // name their desktop entry and icon are installed under.
        "pipewire.access.portal.app_id",
        properties::APPLICATION_ID,
        properties::APPLICATION_PROCESS_BINARY,
    ]
    .into_iter()
    .filter_map(|key| info.proplist.get_str(key))
    .filter(|name| !name.is_empty())
    .collect();
    // Unique, keeping the first: the order is the preference.
    let mut seen = HashSet::new();
    icon_names.retain(|name| seen.insert(name.clone()));
    AppStream {
        index: info.index,
        app,
        title,
        sink: info.sink,
        icon_names,
        pct: to_pct(info.volume.avg()),
        channels: info.volume.len(),
        mute: info.mute,
        writable: info.has_volume && info.volume_writable,
        corked: info.corked,
    }
}

/// Whether a stream's `media.name` says anything its app's name does not.
fn telling(title: &str, app: &str) -> bool {
    let title = title.trim();
    !title.is_empty()
        && !title.eq_ignore_ascii_case(app)
        && !GENERIC_TITLES
            .iter()
            .any(|generic| title.eq_ignore_ascii_case(generic))
}

fn describe(description: Option<&str>, name: &str) -> String {
    description
        .filter(|description| !description.is_empty())
        .unwrap_or(name)
        .to_owned()
}

/// Pulse volumes are a linear scale where `NORMAL` is 100%. Both conversions
/// round, so a percentage written through the bar reads back unchanged.
fn to_pct(volume: Volume) -> u32 {
    let normal = Volume::NORMAL.0 as u64;
    ((volume.0 as u64 * 100 + normal / 2) / normal) as u32
}

fn from_pct(pct: u32) -> Volume {
    let normal = Volume::NORMAL.0 as u64;
    Volume(((pct.min(MAX_PCT) as u64 * normal + 50) / 100) as u32)
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    #[test]
    fn acknowledged_mute_writes_refresh_the_affected_facility() {
        let (waker, commands) = mpsc::channel();
        for (kind, expected) in [
            (Kind::Sink, Facility::Sink),
            (Kind::Source, Facility::Source),
            (Kind::Stream, Facility::SinkInput),
        ] {
            mute_result(kind, &waker)(true);
            assert!(matches!(
                commands.try_recv(),
                Ok(Command::Dirty(Some(facility))) if facility == expected
            ));
        }
    }

    #[test]
    fn a_refused_mute_write_does_not_discard_pending_volume_changes() {
        let mut state = State::default();
        state
            .targets
            .insert((Kind::Source, 1), (60, TARGET_PATIENCE, Instant::now()));
        let _ = state.update(Event::MuteRejected);
        assert_eq!(state.target(Kind::Source, 1), Some(60));
        assert_eq!(
            state.error.as_deref(),
            Some("Audio server refused the mute change")
        );
    }

    #[test]
    fn coalescing_writes_preserves_session_failures() {
        let mut batch = vec![
            Command::SessionFailed("source snapshot failed"),
            Command::Mute {
                kind: Kind::Source,
                index: 1,
                mute: false,
            },
            Command::Mute {
                kind: Kind::Source,
                index: 1,
                mute: true,
            },
        ];
        coalesce(&mut batch);
        assert_eq!(batch.len(), 2);
        assert!(matches!(
            batch[0],
            Command::SessionFailed("source snapshot failed")
        ));
        assert!(matches!(batch[1], Command::Mute { mute: true, .. }));
    }

    #[test]
    fn an_old_timeout_cannot_discard_a_newer_volume_target() {
        let mut state = State::default();
        let old = Instant::now();
        let new = old + Duration::from_millis(1);
        state
            .targets
            .insert((Kind::Sink, 1), (60, TARGET_PATIENCE, new));
        let _ = state.update(Event::Expire(Kind::Sink, 1, old));
        assert_eq!(state.target(Kind::Sink, 1), Some(60));
    }

    #[test]
    fn an_earlier_rejection_does_not_discard_a_newer_target() {
        let mut state = State::default();
        let old = Instant::now() - Duration::from_millis(1);
        state
            .targets
            .insert((Kind::Sink, 1), (70, TARGET_PATIENCE, Instant::now()));
        let _ = state.update(Event::Rejected(Kind::Sink, 1, old));
        assert_eq!(state.target(Kind::Sink, 1), Some(70));
        assert!(state.error.is_none());
    }

    #[test]
    fn a_delayed_rejection_cannot_discard_a_repeated_target_value() {
        let mut state = State::default();
        let old = Instant::now();
        let new = old + Duration::from_millis(1);
        state
            .targets
            .insert((Kind::Sink, 1), (60, TARGET_PATIENCE, new));
        state
            .targets
            .insert((Kind::Source, 2), (40, TARGET_PATIENCE, new));
        let _ = state.update(Event::Rejected(Kind::Sink, 1, old));
        assert_eq!(state.target(Kind::Sink, 1), Some(60));
        assert_eq!(state.target(Kind::Source, 2), Some(40));
    }

    #[test]
    fn a_target_expires_even_without_further_daemon_snapshots() {
        let mut state = State::default();
        let deadline = Instant::now();
        state
            .targets
            .insert((Kind::Sink, 1), (60, TARGET_PATIENCE, deadline));
        let _ = state.update(Event::Expire(Kind::Sink, 1, deadline));
        assert_eq!(state.shown(Kind::Sink, 1, 30), 30);
    }

    #[test]
    fn volume_failure_restores_the_reported_value_without_waiting_for_snapshots() {
        let mut state = State::default();
        state
            .targets
            .insert((Kind::Sink, 1), (60, TARGET_PATIENCE, Instant::now()));
        let deadline = state.targets[&(Kind::Sink, 1)].2;
        let _ = state.update(Event::Rejected(Kind::Sink, 1, deadline));
        assert_eq!(state.shown(Kind::Sink, 1, 30), 30);
        assert_eq!(
            state.error.as_deref(),
            Some("Audio server refused the volume change")
        );
    }
}

#[cfg(test)]
mod device_tests {
    use super::*;

    /// Hints as `pactl list` prints them, with what a test leaves out absent.
    #[derive(Default)]
    struct Pactl {
        form_factor: Option<&'static str>,
        icon: Option<&'static str>,
        bus: Option<&'static str>,
        api: Option<&'static str>,
        class: Option<&'static str>,
        port: Option<&'static str>,
        port_description: Option<&'static str>,
        description: &'static str,
    }

    impl Pactl {
        fn hints(&self) -> Hints<'static> {
            Hints {
                form_factor: self.form_factor.map(str::to_owned),
                icon: self.icon.map(str::to_owned),
                bus: self.bus.map(str::to_owned),
                api: self.api.map(str::to_owned),
                class: self.class.map(str::to_owned),
                port: self.port,
                port_description: self.port_description,
                description: self.description,
            }
        }

        fn classify(&self, kind: Kind) -> (Form, Option<Transport>, String) {
            let hints = self.hints();
            let form = hints.form(kind);
            (form, hints.transport(form), hints.label(form))
        }
    }

    fn device(index: u32, plugged: bool) -> Device {
        Device {
            index,
            name: format!("sink{index}"),
            label: format!("sink {index}"),
            pct: 50,
            channels: 2,
            mute: false,
            form: Form::Speaker,
            transport: None,
            plugged,
        }
    }

    fn indices(devices: &[&Device]) -> Vec<u32> {
        devices.iter().map(|device| device.index).collect()
    }

    #[test]
    fn a_bluetooth_headset_is_a_headset_over_bluetooth() {
        let headset = Pactl {
            form_factor: Some("headset"),
            icon: Some("audio-headset-bluetooth"),
            bus: Some("bluetooth"),
            api: Some("bluez5"),
            port: Some("headset-output"),
            description: "soundcore Space One",
            ..Pactl::default()
        };
        assert_eq!(
            headset.classify(Kind::Sink),
            (
                Form::Headset,
                Some(Transport::Bluetooth),
                "soundcore Space One".into()
            )
        );
        // Its microphone is the same headset, not a generic microphone.
        assert_eq!(headset.classify(Kind::Source).0, Form::Headset);
    }

    #[test]
    fn a_display_sink_is_named_after_its_monitor() {
        let hdmi = Pactl {
            icon: Some("audio-card-analog"),
            bus: Some("pci"),
            api: Some("alsa"),
            port: Some("hdmi-output-0"),
            port_description: Some("HDMI / DisplayPort"),
            description: "Radeon High Definition Audio Controller Digital Stereo (HDMI) [U32R59x]",
            ..Pactl::default()
        };
        assert_eq!(
            hdmi.classify(Kind::Sink),
            (Form::Display, Some(Transport::Hdmi), "U32R59x".into())
        );
        let displayport = Pactl {
            port: Some("dp-output-1"),
            port_description: Some("DisplayPort 1"),
            description: "Built-in Audio Digital Stereo (DisplayPort)",
            ..hdmi
        };
        // No monitor in brackets: the description stands.
        assert_eq!(
            displayport.classify(Kind::Sink),
            (
                Form::Display,
                Some(Transport::DisplayPort),
                "Built-in Audio Digital Stereo (DisplayPort)".into()
            )
        );
    }

    #[test]
    fn the_jack_outranks_the_cards_icon() {
        // One USB interface, one icon for all its outputs: the port is what
        // says which of them is the headphone jack.
        let usb = |port, description| Pactl {
            icon: Some("audio-speakers"),
            bus: Some("usb"),
            api: Some("alsa"),
            port: Some(port),
            description,
            ..Pactl::default()
        };
        assert_eq!(
            usb("[Out] Headphones", "USB Audio Front Headphones").classify(Kind::Sink),
            (
                Form::Headphone,
                Some(Transport::Usb),
                "USB Audio Front Headphones".into()
            )
        );
        assert_eq!(
            usb("[Out] SPDIF", "USB Audio S/PDIF Output").classify(Kind::Sink),
            (
                Form::Digital,
                Some(Transport::Spdif),
                "USB Audio S/PDIF Output".into()
            )
        );
        assert_eq!(
            usb("[Out] Speaker", "USB Audio Speakers").classify(Kind::Sink).0,
            Form::Speaker
        );
    }

    #[test]
    fn a_source_is_never_a_speaker() {
        // The card's icon says speakers; the port says microphone.
        let mic = Pactl {
            icon: Some("audio-card-analog"),
            bus: Some("usb"),
            api: Some("alsa"),
            port: Some("analog-input-mic"),
            description: "Razer Seiren Mini Mono",
            ..Pactl::default()
        };
        assert_eq!(
            mic.classify(Kind::Source),
            (
                Form::Microphone,
                Some(Transport::Usb),
                "Razer Seiren Mini Mono".into()
            )
        );
        let line_in = Pactl {
            icon: Some("audio-speakers"),
            port: Some("analog-input-linein"),
            description: "Line In",
            ..mic
        };
        assert_eq!(line_in.classify(Kind::Source).0, Form::Microphone);
        let webcam = Pactl {
            form_factor: Some("webcam"),
            description: "C920 HD Pro Webcam",
            ..Pactl::default()
        };
        assert_eq!(webcam.classify(Kind::Source).0, Form::Webcam);
    }

    #[test]
    fn a_webcams_mic_port_does_not_hide_the_camera() {
        let webcam = Pactl {
            bus: Some("usb"),
            api: Some("alsa"),
            port: Some("analog-input-mic"),
            description: "HD Pro Webcam C920 Analog Stereo",
            ..Pactl::default()
        };
        assert_eq!(webcam.classify(Kind::Source).0, Form::Webcam);
    }

    #[test]
    fn a_display_link_the_driver_cannot_name_says_so() {
        let either = Pactl {
            bus: Some("pci"),
            api: Some("alsa"),
            port: Some("hdmi-output-1"),
            port_description: Some("HDMI / DisplayPort 2"),
            description: "Navi 31 HDMI/DP Audio Digital Stereo (HDMI / DisplayPort 2)",
            ..Pactl::default()
        };
        assert_eq!(either.classify(Kind::Sink).1, Some(Transport::HdmiOrDp));
    }

    #[test]
    fn only_pci_hardware_is_built_in_and_filters_are_virtual() {
        let filter = Pactl {
            class: Some("filter"),
            bus: Some("pci"),
            api: Some("alsa"),
            description: "Loudness Equalizer",
            ..Pactl::default()
        };
        assert_eq!(filter.classify(Kind::Sink).1, Some(Transport::Virtual));
        let codec = Pactl {
            bus: Some("pci"),
            api: Some("alsa"),
            port: Some("analog-output-speaker"),
            description: "Built-in Audio Analog Stereo",
            ..Pactl::default()
        };
        assert_eq!(
            codec.classify(Kind::Sink),
            (
                Form::Speaker,
                Some(Transport::Builtin),
                "Built-in Audio Analog Stereo".into()
            )
        );
        let soc = Pactl {
            bus: Some("platform"),
            ..codec
        };
        assert_eq!(soc.classify(Kind::Sink).1, None);
    }

    #[test]
    fn mic_is_a_word_not_a_substring() {
        assert_eq!(Form::named_in("[In] Mic2"), Some(Form::Microphone));
        assert_eq!(Form::named_in("Front Mic"), Some(Form::Microphone));
        assert_eq!(Form::named_in("Dynamic Range Speakers"), Some(Form::Speaker));
        assert_eq!(Form::named_in("micro-usb dock"), None);
    }

    #[test]
    fn a_device_without_hardware_is_virtual() {
        let equalizer = Pactl {
            description: "Easy Effects Sink",
            ..Pactl::default()
        };
        assert_eq!(
            equalizer.classify(Kind::Sink),
            (
                Form::Speaker,
                Some(Transport::Virtual),
                "Easy Effects Sink".into()
            )
        );
        // An API but no bus: real hardware the bar cannot place.
        let unplaced = Pactl {
            api: Some("alsa"),
            description: "Something",
            ..Pactl::default()
        };
        assert_eq!(unplaced.classify(Kind::Sink).1, None);
    }

    #[test]
    fn the_bar_cell_keeps_waybars_glyphs() {
        assert_eq!(Form::Headphone.glyph(false, 50), HEADPHONE);
        assert_eq!(Form::Headset.glyph(true, 50), HEADSET_MUTED);
        // A monitor's speakers and a receiver are speakers to the bar cell.
        assert_eq!(Form::Display.glyph(false, 10), SPEAKER[0]);
        assert_eq!(Form::Digital.glyph(true, 90), SPEAKER_MUTED);
    }

    #[test]
    fn unplugged_devices_fold_away_but_the_one_in_use_never_does() {
        let all = [device(1, true), device(2, false), device(3, false)];
        let (shown, unplugged) = fold(&all, Some(3), false);
        assert_eq!(indices(&shown), [3, 1]);
        assert_eq!(unplugged, 1);
        // Unfolded: the one in use, then the plugged, then the unplugged.
        let (shown, unplugged) = fold(&all, Some(3), true);
        assert_eq!(indices(&shown), [3, 1, 2]);
        assert_eq!(unplugged, 1);
        let mixed = [device(1, false), device(2, true), device(3, true)];
        let (shown, _) = fold(&mixed, Some(3), true);
        assert_eq!(indices(&shown), [3, 2, 1]);
        // Nothing unplugged: nothing to fold, and no row to fold it with.
        let (shown, unplugged) = fold(&all[..1], Some(1), false);
        assert_eq!(indices(&shown), [1]);
        assert_eq!(unplugged, 0);
    }

    #[test]
    fn a_title_that_only_says_audio_is_not_a_title() {
        assert!(!telling("Playback", "Helium"));
        assert!(!telling("audio stream", "mpv"));
        assert!(!telling("Firefox", "firefox"));
        assert!(!telling("  ", "mpv"));
        assert!(telling("Lo-fi beats to relax to", "Helium"));
    }

    #[test]
    fn unfolding_one_list_leaves_the_other_folded() {
        let mut state = State::default();
        let _ = state.update(Event::Unplugged(Kind::Sink));
        assert!(state.unfolded.contains(&Kind::Sink));
        assert!(!state.unfolded.contains(&Kind::Source));
        let _ = state.update(Event::Unplugged(Kind::Sink));
        assert!(state.unfolded.is_empty());
    }
}

#[cfg(test)]
mod icon_tests {
    use super::*;

    fn playing(app: &str) -> AppStream {
        AppStream {
            index: 1,
            app: app.into(),
            title: None,
            sink: 0,
            icon_names: vec![app.to_lowercase()],
            pct: 50,
            channels: 2,
            mute: false,
            writable: true,
            corked: false,
        }
    }

    #[test]
    fn app_icons_are_looked_up_only_for_the_open_mixer() {
        let mut state = State::default();
        let streams = Arc::new(vec![playing("Firefox")]);
        // Shut, a stream that starts playing costs no lookup.
        assert_eq!(state.update(Event::Streams(Arc::clone(&streams))).units(), 0);
        // Opening looks up what played meanwhile, once.
        assert_eq!(state.set_open(true).units(), 1);
        assert_eq!(state.set_open(true).units(), 0);
        assert_eq!(state.update(Event::Streams(streams)).units(), 0);
        let _ = state.set_open(false);
        let more = Arc::new(vec![playing("Firefox"), playing("mpv")]);
        assert_eq!(state.update(Event::Streams(Arc::clone(&more))).units(), 0);
        assert_eq!(state.set_open(true).units(), 1);
    }
}
