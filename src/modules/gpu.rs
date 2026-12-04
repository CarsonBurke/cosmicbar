//! GPU: temperature and utilization, with a full telemetry popup.
//!
//! Replaces waybar's `group/gpu` (`custom/gpu_temp` + `custom/gpu_usage`), which
//! shelled out to `scripts/gpu.sh` — an `nvidia-smi` fork per 5s interval, its
//! output cached through a file in `$XDG_RUNTIME_DIR` because two modules needed
//! the same two numbers. This reads the driver in-process instead, through one
//! of two backends: NVML for an NVIDIA card, and amdgpu's sysfs, hwmon and DRM
//! fdinfo files for an AMD one. An NVIDIA card wins when one is present, so a
//! laptop with an AMD APU and an NVIDIA dGPU reports the dGPU, and a failing
//! NVML is retried on the backoff ladder rather than swapped for the APU.
//! Among AMD devices a discrete card beats an APU.
//!
//! Neither driver has an event for utilization or temperature (NVML's event
//! set covers Xid errors and clock-change reasons, and amdgpu's sysfs files do
//! not support poll), so this polls on a 2s timer — faster than waybar's 5s
//! because there is no longer a fork behind it. Reads can block for
//! milliseconds, so they run on a blocking thread.
//!
//! The cell leads with VRAM, a meter and the GiB in use, because running out
//! of it is what kills a job; utilization is pinned at 100% for the length of
//! a training run and says nothing then, so it only appears once it drops
//! below 90%. The temperature is always there, the one the popup charts:
//! the hotter of the junction (hotspot) and memory sensors where the driver
//! publishes them, since those are what throttle, else the GPU's main
//! reading. It turns yellow once any sensor is within ten degrees of the
//! limit the device publishes for it (NVML's slowdown point, amdgpu's
//! `_crit`) and red at it.
//! The popup charts utilization, VRAM and temperature over three minutes.
//!
//! A backend holds handles and resolved paths, so it is created inside the
//! subscription task and never touches `State`: the module's state is only the
//! last reading it was sent. A machine with no supported GPU therefore produces
//! no reading, and `view` hides the module entirely rather than showing zeroes.

mod amdgpu;
mod nvml;
/// Held-open kernel files; the cpu and memory samplers poll through them too.
pub(crate) mod sysfs;

use std::sync::Arc;
use std::time::Duration;

use cosmic::Element;
use cosmic::app::Task;
use cosmic::iced::futures::{SinkExt, Stream};
use cosmic::iced::{Color, Subscription};

use crate::bar::Message;
use crate::history::{History, Step, Ticks};
use crate::modules::{Ctx, ModuleEvent};
use crate::plot::{self, Plot};
use crate::popup::{self, Card};
use crate::theme::{Island, Palette};

/// waybar: `#custom-gpu_temp`/`#custom-gpu_usage` sit on `@memory` = base.
pub const ISLAND: Island = Island::Start;

/// Sampling interval. waybar used 5s because every tick forked `nvidia-smi`.
const POLL: Duration = Duration::from_secs(2);
/// Ladder for a driver that is absent, unloaded or still initialising. It ends
/// at five minutes: a machine with no supported GPU must not be probed
/// forever, but a driver loaded later still gets picked up.
const RETRY_BACKOFF_SECS: [u64; 5] = [2, 5, 15, 60, 300];
/// A session this long was healthy, so the next failure starts the ladder over.
const STABLE_SESSION: Duration = Duration::from_secs(60);

/// md-expansion_card: waybar's glyph for both gpu modules.
const ICON: &str = "\u{f08ae}";
/// md-alert: the temperature critical glyph, as waybar's `temperature` uses.
const ICON_ALERT: &str = "\u{f0026}";
/// md-database, for the VRAM row.
const ICON_VRAM: &str = "\u{f01bc}";
/// md-flash, for the power row.
const ICON_POWER: &str = "\u{f0241}";
/// md-speedometer, for the clock rows.
const ICON_CLOCK: &str = "\u{f04c5}";
/// md-fan, for the fan row.
const ICON_FAN: &str = "\u{f0210}";
/// md-memory, for the memory-bus utilization row.
const ICON_BUS: &str = "\u{f035b}";
/// md-thermometer, for the secondary temperature rows.
const ICON_TEMP: &str = "\u{f050f}";
/// md-sleep, for a runtime-suspended device.
const ICON_SLEEP: &str = "\u{f04b2}";

const METER_HEIGHT: f32 = 7.0;
/// Processes listed in the popup, largest VRAM first.
const MAX_PROCESSES: usize = 6;
/// Fallbacks for a device that will not report its own thresholds.
const TEMP_CRITICAL: u32 = 90;
const TEMP_WARNING_MARGIN: u32 = 10;
const BYTES_PER_GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const BYTES_PER_MIB: f64 = 1024.0 * 1024.0;
/// VRAM use, in percent, from which the cell turns yellow and then red.
const VRAM_NOTICE: f32 = 85.0;
const VRAM_ALERT: f32 = 95.0;
/// Utilization appears in the cell below this.
const BUSY: f32 = 90.0;
/// Polls utilization stays in the cell after the reading that called for it,
/// so a value hovering at its threshold does not make the cell grow and
/// shrink every two seconds.
const HOLD: usize = 5;
/// GTT use below this is driver bookkeeping, not memory anything is using.
const GTT_SHOWN: u64 = 256 * 1024 * 1024;
/// The device name is elided rather than allowed to grow, because the
/// temperature sits beside it in the header and a name long enough to push that
/// reading off the card would hide what the popup is really reporting.
const NAME_LIMIT: usize = 26;

#[derive(Debug, Clone)]
pub enum Event {
    Sample(Arc<Sample>),
    /// The device is runtime-suspended and was deliberately not read.
    Asleep(DeviceInfo),
    Unavailable,
}

/// One poll's outcome from a backend.
enum Reading {
    Active(Sample),
    Asleep,
    /// The backend chose not to read: the last reading still stands.
    Unchanged,
}

/// The device's driver, opened once per session. Both are boxed: NVML's
/// function table is kilobytes, amdgpu's resolved paths hundreds of bytes, and
/// the backend can move to a blocking thread and back every poll.
enum Backend {
    Nvml(Box<nvml::Session>),
    Amdgpu(Box<amdgpu::Device>),
}

/// Holds a backend for a session and lets go of it off the runtime: dropping
/// an NVML session runs `nvmlShutdown` and unloads the library, which takes
/// milliseconds, and the session ends every time the popup opens or closes.
struct Held(Option<Backend>);

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(backend @ Backend::Nvml(_)) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            drop(runtime.spawn_blocking(move || drop(backend)));
        }
    }
}

impl Backend {
    /// Whether a poll can block: every NVML call goes through the driver, and
    /// an amdgpu poll scans `/proc/*/fd` for the popup's process list. A shut
    /// popup's amdgpu poll is a handful of `pread`s on held sysfs files,
    /// cheaper than the trip to a blocking thread.
    fn blocks(&self, depth: Depth) -> bool {
        match self {
            Self::Nvml(_) => true,
            Self::Amdgpu(_) => depth != Depth::Cell,
        }
    }

    fn open() -> Option<Self> {
        let nvml = match nvml::Session::open() {
            Ok(session) => return Some(Self::Nvml(Box::new(session))),
            Err(error) => error,
        };
        // An NVIDIA card whose driver is still loading, or failed one call,
        // must not be traded for the APU for the rest of the session.
        if nvidia_present() {
            log::debug!("nvml unavailable: {nvml:#}");
            return None;
        }
        match amdgpu::Device::discover() {
            Ok(device) => Some(Self::Amdgpu(Box::new(device))),
            Err(error) => {
                log::debug!("no gpu: nvml: {nvml:#}; amdgpu: {error:#}");
                None
            }
        }
    }

    fn info(&self) -> &DeviceInfo {
        match self {
            Self::Nvml(session) => session.info(),
            Self::Amdgpu(device) => device.info(),
        }
    }

    fn sample(&mut self, depth: Depth) -> anyhow::Result<Reading> {
        let mut reading = match self {
            Self::Nvml(session) => session.sample(depth),
            Self::Amdgpu(device) => device.sample(depth),
        }?;
        if let Reading::Active(Sample {
            detail: Some(detail),
            ..
        }) = &mut reading
        {
            let processes = &mut detail.processes;
            processes.sort_unstable_by_key(|process| std::cmp::Reverse(process.vram_bytes));
            // A busy desktop can hold a dozen contexts; the popup shows the
            // ones that matter and stays inside its height budget.
            processes.truncate(MAX_PROCESSES);
        }
        Ok(reading)
    }
}

/// What the bar needs every tick. Every field here comes from a read that a
/// working device always answers.
#[derive(Debug)]
pub struct Sample {
    device: DeviceInfo,
    /// The main reading (amdgpu's edge sensor, NVML's GPU temperature), whose
    /// limit is [`DeviceInfo::slowdown_c`].
    temp_c: u32,
    /// The hottest point on the die, where the driver publishes it (amdgpu's
    /// junction sensor). It runs well above `temp_c` and has its own limit, so
    /// it can be the reading that is close to throttling.
    hotspot: Option<Temp>,
    /// The memory chips, where the driver publishes them. Under a long
    /// compute load they can be what throttles first.
    mem_temp: Option<Temp>,
    /// Percent of the sample period the GPU was busy.
    gpu_percent: u32,
    vram_used: u64,
    vram_total: u64,
    /// Only sampled while the popup is on screen.
    detail: Option<Detail>,
}

/// Immutable device identity.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    name: Arc<str>,
    /// Temperature at which the hardware starts throttling itself, when the
    /// device reports it; that is the critical threshold.
    slowdown_c: Option<u32>,
}

/// A temperature and the limit the device publishes for that sensor.
#[derive(Debug, Clone, Copy)]
struct Temp {
    temp_c: u32,
    limit_c: Option<u32>,
}

/// Popup-only telemetry that nothing in the bar shows.
#[derive(Debug, Default)]
struct Detail {
    /// Percent of the period the memory bus was being read or written.
    memory_percent: Option<u32>,
    /// GPU-mapped system memory, used and total. On an APU this is where
    /// most of the GPU's memory lives.
    gtt: Option<(u64, u64)>,
    power_w: Option<f32>,
    power_limit_w: Option<f32>,
    core_mhz: Option<u32>,
    core_max_mhz: Option<u32>,
    mem_mhz: Option<u32>,
    mem_max_mhz: Option<u32>,
    fan_percent: Option<u32>,
    fan_rpm: Option<u32>,
    processes: Vec<GpuProcess>,
}

#[derive(Debug)]
struct GpuProcess {
    pid: u32,
    name: String,
    /// `None` when the driver will not attribute memory to the process.
    vram_bytes: Option<u64>,
}

#[derive(Debug)]
enum Shown {
    Active(Arc<Sample>),
    Asleep(DeviceInfo),
}

#[derive(Debug, Default)]
pub struct State {
    shown: Option<Shown>,
    ticks: Ticks,
    /// Utilization and VRAM in percent, and the main temperature in °C, one
    /// slot per poll. A slot the device slept through, or was gone for, is
    /// empty.
    util: History,
    vram: History,
    temp: History,
    chart: Plot,
    /// The widest VRAM reading this device can show, its own total; formatted
    /// when the total changes, not on every view.
    widest: String,
    /// A group's process table is on screen; see [`State::set_table`].
    table: bool,
}

/// How close to throttling a reading is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Normal,
    Warning,
    Critical,
}

impl Sample {
    /// The temperature the bar shows, charts and titles the popup with: the
    /// hotter of the hotspot and the memory, with that sensor's limit, or the
    /// main reading on a device that publishes neither. The hotspot wins a
    /// tie.
    fn headline(&self) -> Temp {
        [self.mem_temp, self.hotspot]
            .into_iter()
            .flatten()
            .max_by_key(|temp| temp.temp_c)
            .unwrap_or_else(|| self.main())
    }

    /// The top of the temperature chart: 100°C, or the highest limit the
    /// device publishes if that is above it, so a junction running past 100
    /// is not drawn flat against the top.
    fn chart_top(&self) -> f32 {
        [self.device.slowdown_c, self.hotspot.and_then(|t| t.limit_c), self.mem_temp.and_then(|t| t.limit_c)]
            .into_iter()
            .flatten()
            .fold(100, u32::max) as f32
    }

    /// The main reading against the device's slowdown point.
    fn main(&self) -> Temp {
        Temp {
            temp_c: self.temp_c,
            limit_c: self.device.slowdown_c,
        }
    }

    /// The worst of the reported temperature, the hotspot and the memory,
    /// each against its own limit.
    fn level(&self) -> Level {
        let (temp, limit) = self.hottest();
        level(temp, limit)
    }

    /// The reading closest to its own limit, and that limit. A secondary
    /// sensor with no published limit is left out: junction temperatures sit
    /// far above the generic fallback in normal use.
    fn hottest(&self) -> (u32, u32) {
        let main = (
            self.temp_c,
            self.device.slowdown_c.unwrap_or(TEMP_CRITICAL),
        );
        [self.hotspot, self.mem_temp]
            .into_iter()
            .flatten()
            .filter_map(|temp| Some((temp.temp_c, temp.limit_c?)))
            .fold(main, |worst, candidate| {
                let headroom = |(temp, limit): (u32, u32)| i64::from(limit) - i64::from(temp);
                match headroom(candidate) < headroom(worst) {
                    true => candidate,
                    false => worst,
                }
            })
    }

    fn vram_percent(&self) -> f32 {
        fraction(self.vram_used, self.vram_total) * 100.0
    }
}

/// What the cell and the history keep of a reading: temperature, utilization,
/// VRAM to a tenth of a GiB and the level. A reading that agrees with the last
/// one sent is kept back, and the history repeats the last one over its slot.
#[derive(PartialEq, Eq)]
enum Drawn {
    Active(u32, u32, u64, Level),
    Asleep,
}

/// How much a poll reads beyond the cell's numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Depth {
    Cell,
    /// Only who holds VRAM: a group's process table has a column for it
    /// while the gpu's own popup is not on screen.
    Processes,
    /// Everything the popup shows.
    Popup,
}

/// The depth is part of the subscription's identity, so opening the popup
/// restarts this stream with the extra telemetry switched on.
fn stream(depth: &Depth) -> impl Stream<Item = Message> + use<> {
    let depth = *depth;
    cosmic::iced::stream::channel(4, async move |mut sender| {
        let mut attempt = 0usize;
        loop {
            let started = std::time::Instant::now();
            match tokio::task::spawn_blocking(Backend::open).await {
                Ok(Some(backend)) => {
                    if session(&mut sender, backend, depth).await.is_none() {
                        // The bar dropped the subscription.
                        return;
                    }
                }
                Ok(None) => {}
                // The blocking pool is gone; so is the app.
                Err(_) => return,
            }
            if sender
                .send(event_message(Event::Unavailable))
                .await
                .is_err()
            {
                return;
            }
            if started.elapsed() >= STABLE_SESSION {
                attempt = 0;
            }
            let delay = RETRY_BACKOFF_SECS[attempt.min(RETRY_BACKOFF_SECS.len() - 1)];
            attempt = attempt.saturating_add(1);
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    })
}

/// Polls one backend until the device stops answering. `None` means the bar
/// dropped the subscription and the stream must end; `Some(())` means
/// re-open after the caller's backoff.
async fn session(
    sender: &mut cosmic::iced::futures::channel::mpsc::Sender<Message>,
    backend: Backend,
    depth: Depth,
) -> Option<()> {
    let mut held = Held(Some(backend));
    // What the last reading sent to the bar drew, while the popup is shut.
    let mut drawn = None;
    loop {
        let mut backend = held.0.take()?;
        let sampled = match backend.blocks(depth) {
            true => {
                tokio::task::spawn_blocking(move || {
                    let sampled = backend.sample(depth);
                    (backend, sampled)
                })
                .await
            }
            false => {
                let sampled = backend.sample(depth);
                Ok((backend, sampled))
            }
        };
        let Ok((returned, sampled)) = sampled else {
            // The backend went down with the blocking task; the ladder retries
            // instead of leaving the module dead for the session.
            return Some(());
        };
        let backend = held.0.insert(returned);

        let (key, event) = match sampled {
            Ok(Reading::Active(sample)) => (
                Drawn::Active(
                    sample.headline().temp_c,
                    sample.gpu_percent,
                    sample.vram_used / (BYTES_PER_GIB as u64 / 10),
                    sample.level(),
                ),
                Event::Sample(Arc::new(sample)),
            ),
            Ok(Reading::Asleep) => (Drawn::Asleep, Event::Asleep(backend.info().clone())),
            Ok(Reading::Unchanged) => {
                tokio::time::sleep_until(crate::bar::beat(POLL)).await;
                continue;
            }
            Err(error) => {
                // Driver unloaded or the device fell off the bus: drop the
                // backend and let the caller's backoff re-open it.
                log::debug!("gpu sample failed: {error:#}");
                return Some(());
            }
        };
        // An idle GPU reports the same temperature and 0% for minutes: that is
        // a frame the bar does not need.
        if depth != Depth::Cell || drawn.as_ref() != Some(&key) {
            drawn = Some(key);
            // Only here does `None` mean the bar is gone.
            sender.send(event_message(event)).await.ok()?;
        }
        tokio::time::sleep_until(crate::bar::beat(POLL)).await;
    }
}

impl State {
    /// `open` selects the sampling depth: clocks, power, fan and the process
    /// list are a dozen extra reads that only the popup shows.
    pub fn subscription(&self, open: bool) -> Subscription<Message> {
        let depth = match (open, self.table) {
            (true, _) => Depth::Popup,
            (false, true) => Depth::Processes,
            (false, false) => Depth::Cell,
        };
        Subscription::run_with(depth, stream)
    }

    /// Whether a group's process table is on screen, with a VRAM column
    /// this module fills and a process list of its own it then leaves out.
    pub fn set_table(&mut self, table: bool) {
        self.table = table;
    }

    /// Who holds VRAM, as of the last poll that asked: pid, name and bytes,
    /// most first.
    pub fn processes(&self) -> impl Iterator<Item = (u32, &str, Option<u64>)> {
        let detail = match &self.shown {
            Some(Shown::Active(sample)) => sample.detail.as_ref(),
            _ => None,
        };
        detail
            .into_iter()
            .flat_map(|detail| &detail.processes)
            .map(|process| (process.pid, process.name.as_str(), process.vram_bytes))
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        let step = self.ticks.advance(std::time::Instant::now());
        match &event {
            Event::Sample(sample) => {
                self.record(
                    step,
                    [
                        sample.gpu_percent as f32,
                        sample.vram_percent(),
                        sample.headline().temp_c as f32,
                    ],
                );
                let total = sample.vram_total as f64 / BYTES_PER_GIB;
                if !matches!(&self.shown, Some(Shown::Active(last)) if last.vram_total == sample.vram_total)
                {
                    self.widest = format!("{total:.1}G");
                }
            }
            // Nothing was read: a gap, not a zero.
            Event::Asleep(_) | Event::Unavailable => self.record(step, [f32::NAN; 3]),
        }
        self.shown = match event {
            Event::Sample(sample) => Some(Shown::Active(sample)),
            Event::Asleep(device) => Some(Shown::Asleep(device)),
            Event::Unavailable => None,
        };
        Task::none()
    }

    fn record(&mut self, step: Step, [util, vram, temp]: [f32; 3]) {
        self.util.record(step, util);
        self.vram.record(step, vram);
        self.temp.record(step, temp);
        self.chart.invalidate();
    }

    /// `None` hides the module: with no driver there is no GPU to report, and
    /// an empty island would be worse than no island.
    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let palette = &ctx.palette;
        let sample = match self.shown.as_ref()? {
            Shown::Active(sample) => sample,
            Shown::Asleep(_) => {
                return Some(crate::theme::lead(
                    ICON_SLEEP,
                    ctx.font_size,
                    palette.muted(),
                    [crate::theme::text_fixed(
                        "off",
                        // A device asleep since startup has not said its size.
                        match self.widest.is_empty() {
                            true => "00.0G",
                            false => self.widest.as_str(),
                        },
                        ctx.font_size,
                        cosmic::theme::Text::Color(palette.muted()),
                    )],
                ));
            }
        };
        let vram = sample.vram_percent();
        let (meter_color, text_color) = match vram {
            vram if vram >= VRAM_ALERT => (palette.red, palette.red),
            vram if vram >= VRAM_NOTICE => (palette.yellow, palette.yellow),
            _ => (palette.mauve, palette.fg()),
        };
        let vram = [
            plot::cell_meter(vram / 100.0, meter_color, palette, ctx.font_size),
            crate::theme::text_fixed(
                format!("{:.1}G", sample.vram_used as f64 / BYTES_PER_GIB),
                self.widest.as_str(),
                ctx.font_size,
                cosmic::theme::Text::Color(text_color),
            ),
        ];
        let util = self.util.any_recent(HOLD, |util| util < BUSY).then(|| {
            crate::theme::text_fixed(
                format!("{}%", sample.gpu_percent),
                "100%",
                ctx.font_size,
                cosmic::theme::Text::Color(palette.muted()),
            )
        });
        // Always there: a reading that comes and goes moves every cell after
        // it, and its absence says nothing a glance can trust. The number is
        // the one the popup titles and charts, and its colour the sensor
        // nearest its own limit, which need not be the hotter one.
        let temp = {
            let (hottest, limit) = sample.hottest();
            let temp = sample.headline().temp_c;
            let color = match level(hottest, limit) {
                Level::Normal => palette.fg(),
                Level::Warning => palette.yellow,
                Level::Critical => palette.red,
            };
            crate::theme::text_fixed(
                format!("{temp}°"),
                "100°",
                ctx.font_size,
                cosmic::theme::Text::Color(color),
            )
        };
        Some(crate::theme::lead(
            ICON,
            ctx.font_size,
            palette.muted(),
            vram.into_iter().chain(util).chain(Some(temp)),
        ))
    }

    /// Data arrives on this module's own timer; the bar clock stays slow.
    pub fn fast_tick(&self, _open: bool) -> bool {
        false
    }

    /// Mirrors `popup`'s own test, so the bar can ask which cells are
    /// clickable without building any popup's contents.
    pub fn has_popup(&self) -> bool {
        self.shown.is_some()
    }

    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        self.popup_with(ctx, Vec::new(), None)
    }

    /// The popup with `marks` on its chart and `table` right under it, as a
    /// group's tab shows it. Its
    /// process list is left to the group's table while that is on screen.
    pub fn popup_with<'a>(
        &'a self,
        ctx: &Ctx,
        marks: Vec<plot::Mark>,
        table: Option<Element<'a, Message>>,
    ) -> Option<Element<'a, Message>> {
        let sample = match self.shown.as_ref()? {
            Shown::Active(sample) => sample,
            Shown::Asleep(device) => return Some(asleep_popup(device, ctx)),
        };
        let palette = &ctx.palette;
        // The bar's colour, so the header never looks calm while the cell is
        // red; the cooling rows show which sensor is to blame.
        let (_, temp_color) = level_style(sample.level(), palette);
        // Present from the first detailed poll, two seconds after the popup
        // opens at worst.
        let detail = sample.detail.as_ref();

        let mut usage = popup::column()
            .push(popup::section("usage", ctx))
            .push(
                popup::detail_row("utilization", format!("{}%", sample.gpu_percent), ctx)
                    .glyph(ICON)
                    .color(palette.green),
            )
            .push(popup::meter(
                sample.gpu_percent as f32 / 100.0,
                palette.green,
                palette,
                METER_HEIGHT,
            ))
            .push(
                popup::detail_row("vram", gibibytes(sample.vram_used, sample.vram_total), ctx)
                    .glyph(ICON_VRAM)
                    .color(palette.mauve),
            )
            .push(popup::meter(
                fraction(sample.vram_used, sample.vram_total),
                palette.mauve,
                palette,
                METER_HEIGHT,
            ));
        if let Some(detail) = detail {
            // Only worth a row once something lives there: a discrete card
            // keeps a few MiB of GTT at idle.
            if let Some((used, total)) = detail.gtt.filter(|(used, _)| *used >= GTT_SHOWN) {
                usage = usage
                    .push(
                        popup::detail_row("gtt", gibibytes(used, total), ctx)
                            .glyph(ICON_VRAM)
                            .color(palette.lavender),
                    )
                    .push(popup::meter(
                        fraction(used, total),
                        palette.lavender,
                        palette,
                        METER_HEIGHT,
                    ));
            }
            if let (Some(power), Some(limit)) = (detail.power_w, detail.power_limit_w) {
                usage = usage
                    .push(
                        popup::detail_row("power", format!("{power:.0} / {limit:.0} W"), ctx)
                            .glyph(ICON_POWER)
                            .color(palette.peach),
                    )
                    .push(popup::meter(
                        power / limit,
                        palette.peach,
                        palette,
                        METER_HEIGHT,
                    ));
            } else if let Some(power) = detail.power_w {
                usage = usage.push(
                    popup::detail_row("power", format!("{power:.0} W"), ctx)
                        .glyph(ICON_POWER)
                        .color(palette.peach),
                );
            }
            // How busy the memory interface was is another share of the card
            // being used up, so it belongs with the gauges rather than with the
            // clocks it used to sit under.
            if let Some(busy) = detail.memory_percent {
                usage = usage.push(
                    popup::detail_row("memory bus", format!("{busy}%"), ctx)
                        .glyph(ICON_BUS)
                        .color(palette.teal),
                );
            }
        }

        let mut card = Card::new()
            .block(popup::split(
                popup::title(popup::elide(&sample.device.name, NAME_LIMIT), ctx),
                [
                    popup::title(
                        {
                            let headline = sample.headline();
                            temperature(headline.temp_c, headline.limit_c)
                        },
                        ctx,
                    )
                        .class(cosmic::theme::Text::Color(temp_color))
                        .into(),
                ],
            ))
            .block(plot::history(
                &self.chart,
                [
                    (
                        plot::Line::percent(self.util.all(), palette.green, plot::Style::Area),
                        "utilization %",
                    ),
                    (
                        plot::Line::percent(self.vram.all(), palette.mauve, plot::Style::Solid),
                        "vram %",
                    ),
                    (
                        plot::Line {
                            max: Some(sample.chart_top()),
                            ..plot::Line::percent(
                                self.temp.all(),
                                palette.peach,
                                plot::Style::Dashed,
                            )
                        },
                        "temperature °C",
                    ),
                ],
                marks,
                ctx,
            ))
            .maybe(table)
            .block(usage);

        if let Some(detail) = detail {
            if detail.core_mhz.is_some() || detail.mem_mhz.is_some() {
                let mut clocks = popup::column().push(popup::section("clocks", ctx));
                if let Some(mhz) = detail.core_mhz {
                    clocks = clocks.push(
                        popup::detail_row("core clock", clock(mhz, detail.core_max_mhz), ctx)
                            .glyph(ICON_CLOCK)
                            .color(palette.blue),
                    );
                }
                if let Some(mhz) = detail.mem_mhz {
                    clocks = clocks.push(
                        popup::detail_row("mem clock", clock(mhz, detail.mem_max_mhz), ctx)
                            .glyph(ICON_CLOCK)
                            .color(palette.blue),
                    );
                }
                card = card.block(clocks);
            }

            // The title shows the main reading only on a device without
            // these, so it gets a row whenever they are there.
            let secondary = sample.hotspot.is_some() || sample.mem_temp.is_some();
            // The main reading is graded as the bar grades it, against the
            // generic limit when the device publishes none.
            let temps = [
                ("edge", secondary.then(|| sample.main()), Some(TEMP_CRITICAL)),
                ("hotspot", sample.hotspot, None),
                ("mem temp", sample.mem_temp, None),
            ];
            if secondary || detail.fan_percent.is_some() {
                let mut thermals = popup::column().push(popup::section("cooling", ctx));
                for (label, temp, fallback) in temps {
                    let Some(temp) = temp else { continue };
                    // A secondary sensor without a published limit has nothing
                    // to be judged against, so it is shown plain rather than
                    // graded against a fallback meant for the main reading.
                    let color = match temp.limit_c.or(fallback) {
                        Some(limit) => level_style(level(temp.temp_c, limit), palette).1,
                        None => palette.fg(),
                    };
                    thermals = thermals.push(
                        popup::detail_row(label, temperature(temp.temp_c, temp.limit_c), ctx)
                            .glyph(ICON_TEMP)
                            .color(color),
                    );
                }
                if let Some(fan) = detail.fan_percent {
                    let speed = match detail.fan_rpm {
                        Some(rpm) => format!("{fan}% · {rpm} rpm"),
                        None => format!("{fan}%"),
                    };
                    let color = if fan == 0 {
                        palette.muted()
                    } else {
                        palette.teal
                    };
                    thermals = thermals.push(
                        popup::detail_row("fan", speed, ctx)
                            .glyph(ICON_FAN)
                            .color(color),
                    );
                }
                card = card.block(thermals);
            }

            if self.table {
                return Some(card.build());
            }
            let mut processes = popup::column().push(popup::section("processes", ctx));
            if detail.processes.is_empty() {
                processes = processes.push(
                    popup::detail("no processes holding vram", ctx)
                        .class(cosmic::theme::Text::Color(palette.overlay0)),
                );
            }
            for process in &detail.processes {
                processes = processes.push(popup::split(
                    popup::item(process.name.as_str(), ctx),
                    [
                        popup::detail(format!("{}", process.pid), ctx)
                            .class(cosmic::theme::Text::Color(palette.overlay0))
                            .into(),
                        popup::detail(
                            match process.vram_bytes {
                                Some(bytes) => {
                                    format!("{:>5.0} MiB", bytes as f64 / BYTES_PER_MIB)
                                }
                                None => "—".to_string(),
                            },
                            ctx,
                        )
                        .class(cosmic::theme::Text::Color(palette.mauve))
                        .into(),
                    ],
                ));
            }
            card = card.block(processes);
        }

        Some(card.build())
    }
}

/// A suspended device has nothing to report, and the popup says why rather
/// than showing stale numbers.
fn asleep_popup<'a>(device: &'a DeviceInfo, ctx: &Ctx) -> Element<'a, Message> {
    Card::new()
        .block(popup::split(
            popup::title(popup::elide(&device.name, NAME_LIMIT), ctx),
            [popup::title("off", ctx)
                .class(cosmic::theme::Text::Color(ctx.palette.muted()))
                .into()],
        ))
        .block(
            popup::column().push(
                popup::detail("runtime-suspended; not read, so it stays asleep", ctx)
                    .class(cosmic::theme::Text::Color(ctx.palette.overlay0)),
            ),
        )
        .build()
}

/// Whether an NVIDIA display controller is on the PCI bus, driver or not.
fn nvidia_present() -> bool {
    let Ok(devices) = std::fs::read_dir("/sys/bus/pci/devices") else {
        return false;
    };
    devices.flatten().any(|device| {
        let read = |name: &str| std::fs::read_to_string(device.path().join(name));
        read("vendor").is_ok_and(|vendor| vendor.trim() == "0x10de")
            && read("class").is_ok_and(|class| class.trim().starts_with("0x03"))
    })
}

fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Gpu(event))
}

/// waybar's gpu modules had no states at all. The device knows its own
/// throttling point, so use that as critical rather than a guessed number, and
/// warn ten degrees below it.
fn level(temp_c: u32, critical: u32) -> Level {
    if temp_c >= critical {
        Level::Critical
    } else if temp_c + TEMP_WARNING_MARGIN >= critical {
        Level::Warning
    } else {
        Level::Normal
    }
}

fn level_style(level: Level, palette: &Palette) -> (&'static str, Color) {
    match level {
        Level::Critical => (ICON_ALERT, palette.red),
        Level::Warning => (ICON, palette.yellow),
        Level::Normal => (ICON, palette.fg()),
    }
}

fn temperature(temp_c: u32, limit_c: Option<u32>) -> String {
    match limit_c {
        Some(limit) => format!("{temp_c}°C / {limit}°C"),
        None => format!("{temp_c}°C"),
    }
}

fn gibibytes(used: u64, total: u64) -> String {
    format!(
        "{:.1} / {:.1} GiB",
        used as f64 / BYTES_PER_GIB,
        total as f64 / BYTES_PER_GIB
    )
}

fn clock(mhz: u32, max: Option<u32>) -> String {
    match max {
        Some(max) => format!("{mhz} / {max} MHz"),
        None => format!("{mhz} MHz"),
    }
}

fn fraction(used: u64, total: u64) -> f32 {
    if total == 0 {
        return 0.0;
    }
    used as f32 / total as f32
}

#[cfg(test)]
mod regression_tests {
    use super::*;

    fn sample(temp_c: u32, slowdown_c: Option<u32>, hotspot: Option<Temp>) -> Sample {
        with_mem(temp_c, slowdown_c, hotspot, None)
    }

    fn with_mem(
        temp_c: u32,
        slowdown_c: Option<u32>,
        hotspot: Option<Temp>,
        mem_temp: Option<Temp>,
    ) -> Sample {
        Sample {
            device: DeviceInfo {
                name: "GPU".into(),
                slowdown_c,
            },
            temp_c,
            hotspot,
            mem_temp,
            gpu_percent: 90,
            vram_used: 1,
            vram_total: 2,
            detail: None,
        }
    }

    #[test]
    fn the_hottest_reading_is_the_one_closest_to_its_own_limit() {
        let hotspot = |temp_c| Temp {
            temp_c,
            limit_c: Some(110),
        };
        assert_eq!(sample(70, Some(100), Some(hotspot(80))).hottest(), (70, 100));
        assert_eq!(sample(70, Some(100), Some(hotspot(104))).hottest(), (104, 110));
        // A sensor without a limit is never the one shown.
        let unlimited = Temp {
            temp_c: 120,
            limit_c: None,
        };
        assert_eq!(sample(50, None, Some(unlimited)).hottest(), (50, TEMP_CRITICAL));
    }

    #[test]
    fn the_headline_is_the_hotter_of_hotspot_and_memory() {
        let temp = |temp_c, limit_c| Temp { temp_c, limit_c };
        let headline = |sample: Sample| {
            let temp = sample.headline();
            (temp.temp_c, temp.limit_c)
        };
        // Memory hotter than the hotspot: memory, with its own limit.
        assert_eq!(
            headline(with_mem(60, Some(100), Some(temp(75, Some(110))), Some(temp(80, Some(105))))),
            (80, Some(105))
        );
        assert_eq!(
            headline(with_mem(60, Some(100), Some(temp(85, Some(110))), Some(temp(80, Some(105))))),
            (85, Some(110))
        );
        // A tie goes to the hotspot.
        assert_eq!(
            headline(with_mem(60, Some(100), Some(temp(80, Some(110))), Some(temp(80, Some(105))))),
            (80, Some(110))
        );
        // Only one secondary sensor: that one, even below the main reading.
        assert_eq!(
            headline(with_mem(60, Some(100), None, Some(temp(55, None)))),
            (55, None)
        );
        // Neither (NVML, an APU): the main reading and the slowdown point.
        assert_eq!(headline(sample(60, Some(100), None)), (60, Some(100)));
    }

    #[test]
    fn the_cell_and_chart_follow_the_headline() {
        let mut state = State::default();
        let hot_mem = with_mem(
            60,
            Some(100),
            Some(Temp {
                temp_c: 75,
                limit_c: Some(110),
            }),
            Some(Temp {
                temp_c: 82,
                limit_c: Some(105),
            }),
        );
        let _ = state.update(Event::Sample(Arc::new(hot_mem)));
        assert_eq!(state.temp.latest(), Some(82.0));
    }

    #[test]
    fn the_temperature_chart_reaches_the_highest_published_limit() {
        let hot = |limit_c| Temp {
            temp_c: 90,
            limit_c,
        };
        assert_eq!(sample(60, Some(95), None).chart_top(), 100.0);
        assert_eq!(sample(60, Some(95), Some(hot(Some(110)))).chart_top(), 110.0);
        assert_eq!(sample(60, None, Some(hot(None))).chart_top(), 100.0);
    }

    #[test]
    fn a_sleeping_or_lost_device_leaves_a_gap_in_the_history() {
        let mut state = State::default();
        let _ = state.update(Event::Sample(Arc::new(sample(70, Some(90), None))));
        assert_eq!(state.util.latest(), Some(90.0));
        assert_eq!(state.vram.latest(), Some(50.0));
        assert_eq!(state.widest, "0.0G");
        let device = sample(70, None, None).device;
        let _ = state.update(Event::Asleep(device));
        assert!(state.util.latest().unwrap().is_nan());
        let _ = state.update(Event::Unavailable);
        assert!(state.temp.latest().unwrap().is_nan());
    }

    #[test]
    fn losing_the_gpu_clears_previously_successful_telemetry() {
        let mut state = State::default();
        let _ = state.update(Event::Sample(Arc::new(sample(70, None, None))));
        assert!(state.has_popup());
        let _ = state.update(Event::Unavailable);
        assert!(state.shown.is_none());
    }

    #[test]
    fn a_suspended_gpu_stays_visible() {
        let mut state = State::default();
        let device = sample(70, None, None).device;
        let _ = state.update(Event::Asleep(device));
        assert!(matches!(state.shown, Some(Shown::Asleep(_))));
    }

    #[test]
    fn a_hot_junction_raises_the_level_against_its_own_limit() {
        let cool = Temp {
            temp_c: 60,
            limit_c: Some(110),
        };
        let hot = Temp {
            temp_c: 105,
            limit_c: Some(110),
        };
        let unlimited = Temp {
            temp_c: 105,
            limit_c: None,
        };
        assert_eq!(sample(55, Some(110), Some(cool)).level(), Level::Normal);
        assert_eq!(sample(55, Some(110), Some(hot)).level(), Level::Warning);
        assert_eq!(
            sample(55, Some(110), Some(unlimited)).level(),
            Level::Normal
        );
        assert_eq!(sample(95, None, None).level(), Level::Critical);
    }
}
