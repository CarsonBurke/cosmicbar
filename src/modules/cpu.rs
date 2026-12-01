//! CPU: package temperature and total usage, with a per-core popup.
//!
//! Replaces waybar's `group/cpu` — the `temperature` module plus
//! `custom/cpu_usage` (`scripts/cpu_usage.sh`), which differenced `/proc/stat`
//! through a file in `/tmp` every 2s.
//!
//! This is one of the few sources the kernel genuinely cannot push: `/proc/stat`
//! is a monotonic jiffy counter that only means something when differenced, and
//! `/sys/class/hwmon/*/temp*_input` is an ordinary file with no poll/inotify
//! semantics (inotify never fires on sysfs attributes). So the subscription
//! samples on a 2s timer — waybar's usage interval — and does its file reads on
//! a blocking thread so a few thousand `/proc/<pid>/stat` opens never stall the
//! compositor frame loop.
//!
//! The cell is a two-minute sparkline of usage and the current percent,
//! coloured by CPU pressure (`/proc/pressure/cpu`, read on the same tick)
//! rather than by percent used: every core busy is a machine doing its job,
//! tasks queueing for a core is the one that has fallen behind. The package
//! temperature appears only within ten degrees of its limit. The popup charts
//! the last three minutes of both.
//!
//! The hwmon device is resolved by name rather than by path: waybar hardcodes
//! `/sys/class/hwmon/hwmon4/temp1_input`, and hwmon numbering is discovery
//! order, so on this machine that number now belongs to the DIMM sensor
//! (`spd5118`) and waybar has been showing RAM temperature as CPU temperature.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use cosmic::app::Task;
use cosmic::iced::futures::{SinkExt, Stream};
use cosmic::iced::{Alignment, Color, Length, Subscription};
use cosmic::widget;
use cosmic::{Apply, Element};

use crate::bar::Message;
use crate::history::{History, Ticks};
use crate::modules::gpu::sysfs::{Attr, Text};
use crate::modules::{Ctx, ModuleEvent};
use crate::plot::{self, Plot};
use crate::popup::{self, Card};
use crate::pressure::Pressure;
use crate::theme::{Island, Palette};

/// waybar: `#temperature`/`#custom-cpu_usage` sit on `@temperature` = mantle.
pub const ISLAND: Island = Island::Start;

/// Sampling interval, matching waybar's `custom/cpu_usage`.
const POLL: Duration = Duration::from_secs(2);
/// First delta is taken over a short window so the bar is populated at startup
/// instead of showing nothing for two seconds.
const PRIME: Duration = Duration::from_millis(250);

/// waybar `cpu.jsonc`: `states.warning` / `states.critical`. Now only the
/// per-core meters' colours, and the cell's when the kernel has no PSI.
const WARNING: f32 = 75.0;
const CRITICAL: f32 = 90.0;
/// `some avg10` of `/proc/pressure/cpu`, in percent: the share of the last ten
/// seconds in which a runnable task waited for a core. A desktop sits in single
/// digits, and a training run that keeps every core at 100% stays there too
/// while it is the only thing asking; a quarter of the time is work visibly
/// queueing, and most of it is a machine that is behind.
const PRESSURE_NOTICE: f32 = 25.0;
const PRESSURE_ALERT: f32 = 60.0;
/// Where the package starts throttling when hwmon does not say. k10temp
/// publishes no limit, and 95°C is AMD's Tjmax for Zen 2, 4 and 5 desktop
/// parts (Zen 3's is 90°C, which this reports five degrees late).
const TEMP_LIMIT: f32 = 95.0;
/// The cell shows the temperature from this close to the limit.
const TEMP_MARGIN: f32 = 10.0;

/// Sparkline length in history slots: two minutes.
const SPARK_SLOTS: usize = 60;
/// Polls a near-limit temperature stays in the cell after it cools, so a
/// reading hovering at the threshold does not make the cell jump.
const HOLD: usize = 5;

/// md-memory: waybar's cpu glyph.
const ICON: &str = "\u{f035b}";
/// md-thermometer_low / md-thermometer / md-thermometer_high, ramped up to the
/// limit for the popup's sensors.
const TEMP_ICONS: [&str; 3] = ["\u{f10c3}", "\u{f050f}", "\u{f10c2}"];
/// md-alert: waybar's `temperature.format-critical`.
const TEMP_ALERT: &str = "\u{f0026}";
/// md-timer_sand, for the pressure row.
const ICON_STALL: &str = "\u{f051f}";
/// md-speedometer, for the clock row.
const ICON_CLOCK: &str = "\u{f04c5}";
/// md-pulse, for the load row.
const ICON_LOAD: &str = "\u{f0430}";

/// Height of a meter bar, and of the slimmer per-core meters.
const METER_HEIGHT: f32 = 7.0;
const CORE_METER_HEIGHT: f32 = 5.0;
/// Threads per popup column; 24 threads fit as two columns of twelve.
const CORE_COLUMNS: usize = 2;
/// Processes listed in the popup.
const TOP_PROCESSES: usize = 5;
/// The model name is elided rather than allowed to grow, because the total
/// usage sits beside it in the header and a marketing name long enough to push
/// that number off the card would hide the one reading the popup is about.
const MODEL_LIMIT: usize = 32;

#[derive(Debug, Clone)]
pub enum Event {
    Sample(Arc<Sample>),
}

/// One poll's worth of CPU state. Built on the sampling thread, then shared.
#[derive(Debug, Default)]
pub struct Sample {
    /// Aggregate busy percentage, computed exactly like `cpu_usage.sh`.
    total: f32,
    /// Per-thread busy percentage, in `/proc/stat` order. Free: it comes out of
    /// the same `/proc/stat` read as the aggregate.
    cores: Vec<f32>,
    /// hwmon readings, `Tctl` first.
    temps: Vec<(String, f32)>,
    /// Package temperature: `Tctl` when present.
    package_c: Option<f32>,
    /// Where the package throttles: hwmon's `_crit` or `_max` for it, or
    /// [`TEMP_LIMIT`].
    limit_c: f32,
    /// `some avg10` of `/proc/pressure/cpu`; `None` without PSI.
    pressure: Option<f32>,
    /// Only sampled while the popup is on screen.
    detail: Option<Detail>,
}

/// The part of a sample only the popup shows, and which costs real syscalls:
/// a 50 KiB `/proc/cpuinfo` parse and a `/proc/<pid>/stat` read per process.
#[derive(Debug)]
struct Detail {
    load: [f64; 3],
    /// `/proc/loadavg`'s runnable/total entity count, verbatim.
    entities: String,
    mhz_avg: f32,
    mhz_max: f32,
    /// Shared with the sampler: the model string is read once per process.
    model: Arc<str>,
    top: Vec<TopProcess>,
}

#[derive(Debug)]
struct TopProcess {
    pid: u32,
    name: String,
    /// Percentage of one core, the same convention `top` prints.
    share: f32,
}

#[derive(Debug, Default)]
pub struct State {
    sample: Option<Arc<Sample>>,
    ticks: Ticks,
    /// Total busy percent and package °C, one slot per poll.
    usage: History,
    temp: History,
    spark: Plot,
    chart: Plot,
    /// A group's process table is on screen, and lists processes for all of
    /// cpu, memory and gpu: the popup's own top list is not scanned.
    table: bool,
}

/// What a poll reads beyond the cell's numbers: the popup's detail, and
/// within that the per-process scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Depth {
    detailed: bool,
    processes: bool,
}

/// One poller either way; the depth is part of the subscription's identity,
/// so opening the popup restarts the stream with the expensive reads switched
/// on and closing it switches them back off.
fn stream(depth: &Depth) -> impl Stream<Item = Message> + use<> {
    let depth = *depth;
    cosmic::iced::stream::channel(4, async move |mut sender| {
        let mut sampler = Sampler::default();
        let mut delay = Some(PRIME);
        loop {
            // Up to ~2k `/proc/<pid>/stat` opens while the popup is open: not
            // work for the runtime's one worker. With it shut a poll is one
            // `pread` of `/proc/stat` and one per sensor, which costs less
            // than handing it to a blocking thread and waking that thread.
            let sampled = match depth.detailed {
                true => {
                    tokio::task::spawn_blocking(move || {
                        let mut sampler = sampler;
                        let sample = sampler.sample(depth);
                        (sampler, sample)
                    })
                    .await
                }
                false => {
                    let sample = sampler.sample(depth);
                    Ok((sampler, sample))
                }
            };
            match sampled {
                Ok((next, sample)) => {
                    sampler = next;
                    // Every poll is sent: the sparkline moves along by a slot
                    // each time, so no two of them draw the same cell, and
                    // the history needs every reading.
                    if let Some(sample) = sample
                        && sender
                            .send(event_message(Event::Sample(Arc::new(sample))))
                            .await
                            .is_err()
                    {
                        // The bar dropped the subscription.
                        return;
                    }
                }
                // The sampling thread died with its counters; start a fresh
                // baseline rather than killing the module for good.
                Err(error) => {
                    log::debug!("cpu sampler failed: {error}");
                    sampler = Sampler::default();
                }
            }
            match delay.take() {
                Some(delay) => tokio::time::sleep(delay).await,
                None => tokio::time::sleep_until(crate::bar::beat(POLL)).await,
            }
        }
    })
}

impl State {
    /// `open` selects the sampling depth, so the per-process scan only runs
    /// while someone is looking at it.
    pub fn subscription(&self, open: bool) -> Subscription<Message> {
        let depth = Depth {
            detailed: open,
            processes: open && !self.table,
        };
        Subscription::run_with(depth, stream)
    }

    /// Whether a group's process table lists this module's processes.
    pub fn set_table(&mut self, table: bool) {
        self.table = table;
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Sample(sample) => {
                self.record(std::time::Instant::now(), &sample);
                self.sample = Some(sample);
            }
        }
        Task::none()
    }

    fn record(&mut self, now: std::time::Instant, sample: &Sample) {
        let step = self.ticks.advance(now);
        self.usage.record(step, sample.total);
        self.temp
            .record(step, sample.package_c.unwrap_or(f32::NAN));
        self.spark.invalidate();
        self.chart.invalidate();
    }

    /// The package temperature while it is near its limit, or was within the
    /// last few polls.
    fn hot(&self, sample: &Sample) -> Option<f32> {
        let temp = sample.package_c?;
        let near = |temp: f32| temp + TEMP_MARGIN >= sample.limit_c;
        (near(temp) || self.temp.any_recent(HOLD, near)).then_some(temp)
    }

    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let sample = self.sample.as_ref()?;
        let palette = &ctx.palette;
        let color = attention(sample, palette);
        let (width, height) = plot::cell_sparkline_size(ctx.font_size);
        let usage = [
            plot::sparkline(self.usage.last(SPARK_SLOTS), color, height, ctx.scale)
                .min(Some(0.0))
                .max(Some(100.0))
                .width(width)
                .slots(SPARK_SLOTS)
                .cache(&self.spark)
                .into(),
            crate::theme::text_fixed(
                format!("{:.0}%", sample.total),
                "100%",
                ctx.font_size,
                cosmic::theme::Text::Color(color),
            ),
        ];
        let temp = self.hot(sample).map(|temp| {
            crate::theme::text_fixed(
                format!("{temp:.0}°"),
                "100°",
                ctx.font_size,
                cosmic::theme::Text::Color(temp_color(temp, sample.limit_c, palette)),
            )
        });
        Some(crate::theme::lead(
            ICON,
            ctx.font_size,
            palette.muted(),
            usage.into_iter().chain(temp),
        ))
    }

    /// The data arrives on this module's own timer, so the bar clock does not
    /// need to be sped up for it.
    pub fn fast_tick(&self, _open: bool) -> bool {
        false
    }

    /// Mirrors `popup`'s own test, so the bar can ask which cells are
    /// clickable without building any popup's contents.
    pub fn has_popup(&self) -> bool {
        self.sample.is_some()
    }

    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        self.popup_with(ctx, Vec::new(), None)
    }

    /// The popup with `marks` on its chart and `table` right under it, as a
    /// group's tab shows it.
    pub fn popup_with<'a>(
        &'a self,
        ctx: &Ctx,
        marks: Vec<plot::Mark>,
        table: Option<Element<'a, Message>>,
    ) -> Option<Element<'a, Message>> {
        let sample = self.sample.as_ref()?;
        let palette = &ctx.palette;
        let usage_color = attention(sample, palette);

        let model = sample
            .detail
            .as_ref()
            .map(|detail| &*detail.model)
            .unwrap_or("cpu");
        let mut card = Card::new().block(
            popup::column()
                .push(popup::split(
                    popup::title(popup::elide(model, MODEL_LIMIT), ctx),
                    [popup::title(format!("{:.0}%", sample.total), ctx)
                        .class(cosmic::theme::Text::Color(usage_color))
                        .into()],
                ))
                .push(meter(sample.total / 100.0, palette, METER_HEIGHT)),
        );

        card = card.block(plot::history(
            &self.chart,
            [
                (
                    plot::Line::percent(self.usage.all(), palette.blue, plot::Style::Area),
                    "usage %",
                ),
                (
                    plot::Line::percent(self.temp.all(), palette.peach, plot::Style::Dashed),
                    "package °C",
                ),
            ],
            marks,
            ctx,
        ));
        card = card.maybe(table);

        if !sample.cores.is_empty() {
            card = card.block(
                popup::column()
                    .push(popup::section("cores", ctx))
                    .push(core_grid(&sample.cores, ctx)),
            );
        }

        // Present from the first detailed poll, a quarter second after the
        // popup opens.
        if let Some(detail) = &sample.detail {
            let load = format!(
                "{:.2} {:.2} {:.2}   {} runnable",
                detail.load[0], detail.load[1], detail.load[2], detail.entities
            );
            let mut block = popup::column()
                .push(popup::section("activity", ctx))
                .push(
                    popup::detail_row("load", load, ctx)
                        .glyph(ICON_LOAD)
                        .color(palette.muted()),
                );
            if let Some(stalled) = sample.pressure {
                block = block.push(
                    popup::detail_row("waiting", stalled_text(stalled), ctx)
                        .glyph(ICON_STALL)
                        .color(usage_color),
                );
            }
            if detail.mhz_max > 0.0 {
                let clock = format!(
                    "{:.2} GHz avg   {:.2} GHz peak",
                    detail.mhz_avg / 1000.0,
                    detail.mhz_max / 1000.0
                );
                block = block.push(
                    popup::detail_row("clock", clock, ctx)
                        .glyph(ICON_CLOCK)
                        .color(palette.muted()),
                );
            }
            card = card.block(block);
        }

        if !sample.temps.is_empty() {
            let mut block = popup::column().push(popup::section("temperatures", ctx));
            for (label, value) in &sample.temps {
                let (icon, color) = temp_state(*value, sample.limit_c, palette);
                block = block.push(
                    popup::detail_row(label.as_str(), format!("{value:.1}°C"), ctx)
                        .glyph(icon)
                        .color(color),
                );
            }
            card = card.block(block);
        }

        if let Some(detail) = &sample.detail
            && !detail.top.is_empty()
        {
            let mut block = popup::column().push(popup::section("processes", ctx));
            for process in &detail.top {
                block = block.push(popup::split(
                    popup::item(process.name.as_str(), ctx),
                    [
                        popup::detail(format!("{}", process.pid), ctx)
                            .class(cosmic::theme::Text::Color(palette.overlay0))
                            .into(),
                        popup::detail(format!("{:>5.1}%", process.share), ctx)
                            .class(cosmic::theme::Text::Color(palette.blue))
                            .into(),
                    ],
                ));
            }
            card = card.block(block);
        }

        Some(card.build())
    }
}

fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Cpu(event))
}

/// How much trouble the cpu is in: 0 calm, 1 worth a look, 2 behind. Read
/// from pressure where the kernel has it, and from percent used (waybar's
/// 75% and 90%) where it does not.
fn tier(sample: &Sample) -> u8 {
    match sample.pressure {
        Some(stalled) => (stalled >= PRESSURE_NOTICE) as u8 + (stalled >= PRESSURE_ALERT) as u8,
        None => (sample.total >= WARNING) as u8 + (sample.total >= CRITICAL) as u8,
    }
}

fn attention(sample: &Sample, palette: &Palette) -> Color {
    match tier(sample) {
        0 => palette.fg(),
        1 => palette.yellow,
        _ => palette.red,
    }
}

fn stalled_text(stalled: f32) -> String {
    format!("{stalled:.1}% of the last 10 s")
}

/// Yellow from [`TEMP_MARGIN`] below the limit, red at it.
fn temp_color(temp: f32, limit: f32, palette: &Palette) -> Color {
    match temp_tier(temp, limit) {
        0 => palette.fg(),
        1 => palette.yellow,
        _ => palette.red,
    }
}

fn temp_tier(temp: f32, limit: f32) -> u8 {
    (temp + TEMP_MARGIN >= limit) as u8 + (temp >= limit) as u8
}

/// The thermometer ramps across `0..limit`, and the alert glyph takes over at
/// the limit.
fn temp_state(temp: f32, limit: f32, palette: &Palette) -> (&'static str, Color) {
    let icon = match temp >= limit {
        true => TEMP_ALERT,
        false => {
            let step = limit / TEMP_ICONS.len() as f32;
            TEMP_ICONS[((temp / step) as usize).min(TEMP_ICONS.len() - 1)]
        }
    };
    (icon, temp_color(temp, limit, palette))
}

/// Colour a meter by the same thresholds as the bar text, so a hot core is
/// visible without reading the number.
fn meter_color(fraction: f32, palette: &Palette) -> Color {
    let percent = fraction * 100.0;
    if percent >= CRITICAL {
        palette.red
    } else if percent >= WARNING {
        palette.yellow
    } else {
        palette.blue
    }
}

/// The load meter, coloured by the threshold it has crossed: the thresholds
/// are the point of it.
fn meter<'a>(fraction: f32, palette: &Palette, height: f32) -> Element<'a, Message> {
    let color = meter_color(fraction.clamp(0.0, 1.0), palette);
    popup::meter(fraction, color, palette, height)
}

/// 24 threads in two columns: one row per thread would be taller than the
/// popup, and a single wide row per thread wastes the width.
fn core_grid<'a>(cores: &[f32], ctx: &Ctx) -> Element<'a, Message> {
    // `chunks(0)` panics, and a `/proc/stat` with only the aggregate line
    // leaves this empty.
    let per_column = cores.len().div_ceil(CORE_COLUMNS).max(1);
    let mut columns = widget::Row::new()
        .spacing(popup::ROW_GAP)
        .width(Length::Fill);
    for (index, chunk) in cores.chunks(per_column).enumerate() {
        let start = index * per_column;
        // The threads of one column are the lines of a single reading rather
        // than a list of separate items, so they sit at the tighter gap.
        let mut column = popup::lines().width(Length::FillPortion(1));
        for (offset, &value) in chunk.iter().enumerate() {
            column = column.push(
                widget::Row::new()
                    .push(popup::section(format!("{:>2}", start + offset), ctx))
                    .push(
                        meter(value / 100.0, &ctx.palette, CORE_METER_HEIGHT)
                            .apply(widget::container)
                            .width(Length::Fill),
                    )
                    .push(popup::detail(format!("{value:>3.0}"), ctx))
                    .align_y(Alignment::Center)
                    .spacing(popup::GAP),
            );
        }
        columns = columns.push(column);
    }
    columns.into()
}

/// Jiffy counters for one `/proc/stat` cpu line.
#[derive(Debug, Clone, Copy, Default)]
struct Times {
    total: u64,
    idle: u64,
}

/// Carries the previous poll's counters; owned by the subscription task.
#[derive(Debug, Default)]
struct Sampler {
    /// `None` until the first poll; then the resolved `k10temp` sensors, which
    /// is empty when the device is absent so the lookup is not retried.
    sensors: Option<Vec<(String, Attr)>>,
    /// `/proc/stat`, held open; `None` until the first poll, and again after a
    /// failed read so the next poll reopens it.
    stat: Option<Text>,
    /// Aggregate line first, then one entry per thread.
    prev: Vec<Times>,
    /// pid -> utime+stime jiffies at the previous poll.
    prev_procs: HashMap<u32, u64>,
    /// Owner of this bar; only its processes are listed.
    uid: Option<u32>,
    /// Model name, resolved on the first detailed poll and then shared.
    model: Option<Arc<str>>,
    /// `/proc/pressure/cpu`, held open from the first poll.
    pressure: Option<Pressure>,
    /// The package's throttling point, resolved with the sensors.
    limit_c: Option<f32>,
}

impl Sampler {
    /// `None` on the very first call: a jiffy counter has no meaning until
    /// there is something to subtract it from. `detailed` adds the popup-only
    /// reads, which are the expensive ones.
    fn sample(&mut self, Depth { detailed, processes }: Depth) -> Option<Sample> {
        if self.stat.is_none() {
            self.stat = Text::open(Path::new("/proc/stat")).ok();
        }
        let now: Vec<Times> = match self.stat.as_mut()?.read() {
            Ok(stat) => stat
                .lines()
                .take_while(|line| line.starts_with("cpu"))
                .filter_map(times)
                .collect(),
            Err(_) => {
                self.stat = None;
                return None;
            }
        };
        if now.is_empty() {
            return None;
        }
        if self.prev.len() != now.len() {
            // First poll, or a cpu was hotplugged; wait for a matching pair.
            self.prev = now;
            if processes {
                self.prev_procs = read_process_times(self.uid());
            }
            return None;
        }

        let busy: Vec<f32> = now
            .iter()
            .zip(&self.prev)
            .map(|(now, before)| percent(*now, *before))
            .collect();
        let total_delta = now[0].total.saturating_sub(self.prev[0].total);
        let threads = now.len() - 1;
        self.prev = now;

        let temps = self.read_temps();
        let package_c = temps
            .iter()
            .find(|(label, _)| label == "Tctl")
            .or_else(|| temps.first())
            .map(|(_, value)| *value);

        let detail = detailed.then(|| {
            let (mhz_avg, mhz_max) = read_clocks();
            let (load, entities) = read_loadavg();
            Detail {
                load,
                entities,
                mhz_avg,
                mhz_max,
                model: self.model(),
                top: match processes {
                    true => self.read_top(total_delta, threads),
                    false => Vec::new(),
                },
            }
        });

        Some(Sample {
            total: busy[0],
            cores: busy[1..].to_vec(),
            temps,
            package_c,
            limit_c: *self.limit_c.get_or_insert_with(package_limit),
            pressure: self
                .pressure
                .get_or_insert_with(Pressure::cpu)
                .some_avg10(),
            detail,
        })
    }

    /// The model name cannot change while the process lives.
    fn model(&mut self) -> Arc<str> {
        self.model.get_or_insert_with(read_model).clone()
    }

    fn uid(&mut self) -> u32 {
        *self.uid.get_or_insert_with(|| {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata("/proc/self")
                .map(|meta| meta.uid())
                .unwrap_or(0)
        })
    }

    /// hwmon paths never change while the device is bound, so resolve once.
    fn read_temps(&mut self) -> Vec<(String, f32)> {
        let sensors = self.sensors.get_or_insert_with(resolve_sensors);
        sensors
            .iter()
            .filter_map(|(label, input)| {
                let milli = input.i64().ok()?;
                Some((label.clone(), milli as f32 / 1000.0))
            })
            .collect()
    }

    /// Top processes by CPU time consumed since the previous poll. `total_delta`
    /// spans every thread, so scaling by the thread count converts a share of
    /// the machine into the share-of-one-core number `top` reports.
    fn read_top(&mut self, total_delta: u64, threads: usize) -> Vec<TopProcess> {
        let uid = self.uid();
        let now = read_process_times(uid);
        if total_delta == 0 {
            self.prev_procs = now;
            return Vec::new();
        }

        let scale = 100.0 * threads.max(1) as f32 / total_delta as f32;
        let mut ranked: Vec<(u32, f32)> = now
            .iter()
            .filter_map(|(pid, ticks)| {
                let before = self.prev_procs.get(pid)?;
                let delta = ticks.saturating_sub(*before);
                (delta > 0).then_some((*pid, delta as f32 * scale))
            })
            .collect();
        self.prev_procs = now;
        ranked.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
        ranked.truncate(TOP_PROCESSES);

        ranked
            .into_iter()
            .map(|(pid, share)| TopProcess {
                pid,
                // Only for the few winners: one read per process would double
                // the syscalls for a list that shows five names.
                name: std::fs::read_to_string(format!("/proc/{pid}/comm"))
                    .map(|name| name.trim().to_string())
                    .unwrap_or_else(|_| format!("[{pid}]")),
                share,
            })
            .collect()
    }
}

/// `cpu_usage.sh` summed the first eight fields for the total and
/// `idle + iowait` for the idle part; guest time is already counted inside
/// user time, so the later fields must stay out of the sum.
fn times(line: &str) -> Option<Times> {
    let mut fields = line.split_whitespace();
    fields.next()?;
    let values: Vec<u64> = fields
        .take(8)
        .map(|field| field.parse().unwrap_or(0))
        .collect();
    if values.len() < 5 {
        return None;
    }
    Some(Times {
        total: values.iter().sum(),
        idle: values[3] + values[4],
    })
}

fn percent(now: Times, before: Times) -> f32 {
    let total = now.total.saturating_sub(before.total);
    if total == 0 {
        return 0.0;
    }
    let idle = now.idle.saturating_sub(before.idle);
    (total.saturating_sub(idle) as f32 * 100.0 / total as f32).clamp(0.0, 100.0)
}

/// Every `k10temp` sensor that carries a label, `Tctl` (the package control
/// temperature the firmware fan curve uses) first, then the per-CCD dies.
fn resolve_sensors() -> Vec<(String, Attr)> {
    let Ok(entries) = std::fs::read_dir("/sys/class/hwmon") else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let device = entry.path();
        let name = std::fs::read_to_string(device.join("name")).unwrap_or_default();
        if name.trim() != "k10temp" {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&device) else {
            continue;
        };
        let mut sensors: Vec<(String, Attr)> = files
            .flatten()
            .filter_map(|file| {
                let path = file.path();
                let stem = path.file_name()?.to_str()?.strip_suffix("_label")?;
                let label = std::fs::read_to_string(&path).ok()?.trim().to_string();
                let input = Attr::open(&device.join(format!("{stem}_input"))).ok()?;
                Some((label, input))
            })
            .collect();
        sensors.sort_by(|a, b| (a.0 != "Tctl", &a.0).cmp(&(b.0 != "Tctl", &b.0)));
        return sensors;
    }
    Vec::new()
}

/// Where `Tctl` throttles: its `_crit`, or failing that `_max`, when the
/// k10temp device publishes one, which current kernels do not.
fn package_limit() -> f32 {
    let Ok(entries) = std::fs::read_dir("/sys/class/hwmon") else {
        return TEMP_LIMIT;
    };
    for entry in entries.flatten() {
        let device = entry.path();
        let name = std::fs::read_to_string(device.join("name")).unwrap_or_default();
        if name.trim() != "k10temp" {
            continue;
        }
        let read = |name: String| std::fs::read_to_string(device.join(name)).ok();
        let tctl = (1..=16).find(|index| {
            read(format!("temp{index}_label")).is_some_and(|label| label.trim() == "Tctl")
        });
        let limit = tctl.and_then(|index| {
            ["crit", "max"].into_iter().find_map(|kind| {
                let milli: f32 = read(format!("temp{index}_{kind}"))?.trim().parse().ok()?;
                (milli > 0.0).then_some(milli / 1000.0)
            })
        });
        return limit.unwrap_or(TEMP_LIMIT);
    }
    TEMP_LIMIT
}

/// Current per-thread clocks: average and peak MHz across `/proc/cpuinfo`.
fn read_clocks() -> (f32, f32) {
    let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") else {
        return (0.0, 0.0);
    };
    let mut sum = 0.0f32;
    let mut count = 0u32;
    let mut max = 0.0f32;
    for line in text.lines() {
        let Some(value) = line.strip_prefix("cpu MHz") else {
            continue;
        };
        let Some((_, value)) = value.split_once(':') else {
            continue;
        };
        if let Ok(mhz) = value.trim().parse::<f32>() {
            sum += mhz;
            count += 1;
            max = max.max(mhz);
        }
    }
    let avg = if count == 0 { 0.0 } else { sum / count as f32 };
    (avg, max)
}

/// The `model name` of the first thread, which is the package's marketing name.
/// Fixed for the life of the machine, so the caller reads it once.
fn read_model() -> Arc<str> {
    let text = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    text.lines()
        .filter_map(|line| line.strip_prefix("model name"))
        .filter_map(|rest| rest.split_once(':'))
        .map(|(_, value)| value.trim().trim_end_matches(" Processor"))
        .next()
        .unwrap_or("cpu")
        .into()
}

fn read_loadavg() -> ([f64; 3], String) {
    let Ok(text) = std::fs::read_to_string("/proc/loadavg") else {
        return ([0.0; 3], String::new());
    };
    let mut fields = text.split_whitespace();
    let mut load = [0.0f64; 3];
    for slot in &mut load {
        *slot = fields.next().and_then(|f| f.parse().ok()).unwrap_or(0.0);
    }
    (load, fields.next().unwrap_or_default().to_string())
}

/// utime+stime jiffies for every process owned by `uid`.
fn read_process_times(uid: u32) -> HashMap<u32, u64> {
    use std::os::unix::fs::MetadataExt;

    let Ok(entries) = std::fs::read_dir("/proc") else {
        return HashMap::new();
    };
    let mut times = HashMap::with_capacity(512);
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // Owner of /proc/<pid> is the process's real uid; other users'
        // processes are not this bar's business.
        if entry.metadata().ok().map(|meta| meta.uid()) != Some(uid) {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // The comm field is parenthesised and may contain spaces and ')', so
        // the numeric fields start after the *last* ')'.
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        // `rest` starts at `state` (field 3), so utime (14) and stime (15) are
        // the twelfth and thirteenth tokens. Taken straight off the iterator:
        // collecting ~40 fields per process would allocate for every pid.
        let mut fields = rest.split_whitespace().skip(11);
        if let (Some(utime), Some(stime)) = (fields.next(), fields.next())
            && let (Ok(utime), Ok(stime)) = (utime.parse::<u64>(), stime.parse::<u64>())
        {
            times.insert(pid, utime + stime);
        }
    }
    times
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history;

    fn sample(total: f32, package_c: f32, pressure: Option<f32>) -> Sample {
        Sample {
            total,
            package_c: Some(package_c),
            limit_c: TEMP_LIMIT,
            pressure,
            ..Sample::default()
        }
    }

    #[test]
    fn every_core_busy_is_calm_until_tasks_queue_for_one() {
        assert_eq!(tier(&sample(100.0, 60.0, Some(3.0))), 0);
        assert_eq!(tier(&sample(100.0, 60.0, Some(30.0))), 1);
        assert_eq!(tier(&sample(40.0, 60.0, Some(75.0))), 2);
        // Without PSI, percent used is all there is.
        assert_eq!(tier(&sample(80.0, 60.0, None)), 1);
        assert_eq!(tier(&sample(95.0, 60.0, None)), 2);
    }

    #[test]
    fn the_temperature_shows_near_its_limit_and_lingers_briefly() {
        let start = std::time::Instant::now();
        let mut state = State::default();
        let poll = |state: &mut State, index: u64, temp: f32| {
            let reading = sample(10.0, temp, Some(0.0));
            state.record(start + history::PERIOD * index as u32, &reading);
            state.hot(&reading)
        };
        assert_eq!(poll(&mut state, 0, 70.0), None);
        assert_eq!(poll(&mut state, 1, 86.0), Some(86.0));
        // Cooled, but only just: still shown for a few polls.
        assert_eq!(poll(&mut state, 2, 80.0), Some(80.0));
        // The hot reading stays among the last `HOLD` polls this long.
        for index in 3..1 + HOLD as u64 {
            assert!(poll(&mut state, index, 80.0).is_some());
        }
        assert_eq!(poll(&mut state, 1 + HOLD as u64, 80.0), None);
        assert_eq!(temp_tier(84.9, 95.0), 0);
        assert_eq!(temp_tier(85.0, 95.0), 1);
        assert_eq!(temp_tier(95.0, 95.0), 2);
    }

    #[test]
    fn readings_fill_the_history_one_slot_per_poll() {
        let start = std::time::Instant::now();
        let mut state = State::default();
        state.record(start, &sample(10.0, 50.0, None));
        state.record(start + history::PERIOD, &sample(20.0, 51.0, None));
        // A restarted sampler's quick first reading replaces its slot.
        state.record(
            start + history::PERIOD + std::time::Duration::from_millis(250),
            &sample(30.0, 52.0, None),
        );
        let usage = state.usage.all();
        assert_eq!(usage, [10.0, 30.0]);
        let mut cold = sample(5.0, 0.0, None);
        cold.package_c = None;
        state.record(start + history::PERIOD * 2, &cold);
        assert!(state.temp.latest().unwrap().is_nan());
    }
}
