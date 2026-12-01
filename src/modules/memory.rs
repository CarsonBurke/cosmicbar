//! Memory: a meter and the GiB in use, with a breakdown popup.
//!
//! The cell is coloured by memory pressure (`/proc/pressure/memory`, read on
//! the same tick as `/proc/meminfo`) rather than by percent used: a training
//! run can hold 90% for hours without anything waiting on memory, and colour
//! that never goes away stops meaning anything. Tasks stalling on reclaim is
//! the warning that comes before the OOM killer. The popup charts both over
//! the last three minutes.
//!
//! Replaces waybar's `memory` module, whose whole tooltip was one line of pango
//! (`Memory Used: {used:0.1f} GB / {total:0.1f} GB`). `/proc/meminfo` has no
//! push interface — it is a synthesised text file, and inotify never fires on
//! procfs — so this module polls on a 2s timer inside its own subscription
//! (waybar polled at 10s), on the bar's shared sampling beat. The popup's
//! process list opens `/proc/<pid>/statm` for every process, so that part
//! runs on a blocking thread.

pub(crate) mod origin;

use std::sync::Arc;
use std::time::Duration;

use cosmic::app::Task;
use cosmic::iced::futures::{SinkExt, Stream};
use cosmic::iced::{Color, Subscription};
use cosmic::Element;

use crate::bar::Message;
use crate::history::{History, Ticks};
use crate::modules::gpu::sysfs::Text;
use crate::modules::{Ctx, ModuleEvent};
use crate::plot::{self, Plot};
use crate::popup::{self, Card};
use crate::pressure::Pressure;
use crate::theme::{Island, Palette};

/// waybar: `#memory` sits on `@cpu` = surface0.
pub const ISLAND: Island = Island::Start;

const POLL: Duration = Duration::from_secs(2);

/// waybar `memory.jsonc`: `states.warning` / `states.critical`. Only used
/// when the kernel has no PSI.
const WARNING: f32 = 75.0;
const CRITICAL: f32 = 90.0;
/// `some avg10` of `/proc/pressure/memory`, in percent: the share of the last
/// ten seconds in which a task waited on reclaim or swap-in. A healthy machine
/// reads zero however full it is; two percent is reclaim starting to get in
/// the way, ten is a machine thrashing towards an OOM kill.
const PRESSURE_NOTICE: f32 = 2.0;
const PRESSURE_ALERT: f32 = 10.0;

/// md-chip: waybar's memory glyph.
const ICON: &str = "\u{f061a}";
/// md-timer_sand, for the pressure row.
const ICON_STALL: &str = "\u{f051f}";
/// md-swap_horizontal, for the swap row.
const ICON_SWAP: &str = "\u{f04e1}";
/// md-database, for the page-cache row.
const ICON_CACHE: &str = "\u{f01bc}";
/// md-checkbox_blank_circle_outline, for the available row.
const ICON_FREE: &str = "\u{f0130}";

/// Height of the usage meter, and of the slimmer bar under each process.
const METER_HEIGHT: f32 = 7.0;
const PROCESS_METER_HEIGHT: f32 = 3.0;
/// Processes listed in the popup.
const TOP_PROCESSES: usize = 5;
/// x86-64 base page size; `/proc/<pid>/statm` counts pages, and this kernel
/// has no huge base pages.
const PAGE_BYTES: u64 = 4096;
const KIB: f64 = 1024.0;

#[derive(Debug, Clone)]
pub enum Event {
    Sample(Arc<Sample>),
}

/// One poll of `/proc/meminfo`, in kibibytes as the file reports them.
#[derive(Debug, Default)]
pub struct Sample {
    total_kib: u64,
    available_kib: u64,
    cached_kib: u64,
    swap_total_kib: u64,
    swap_free_kib: u64,
    /// `some avg10` of `/proc/pressure/memory`; `None` without PSI.
    pressure: Option<f32>,
    /// Only gathered while the popup is on screen; empty otherwise.
    top: Vec<TopProcess>,
}

impl Sample {
    /// waybar computes `used = MemTotal - MemAvailable`, and its percentage
    /// from that; anything else disagrees with the bar it replaces.
    fn used_kib(&self) -> u64 {
        self.total_kib.saturating_sub(self.available_kib)
    }

    fn percent(&self) -> f32 {
        if self.total_kib == 0 {
            return 0.0;
        }
        self.used_kib() as f32 * 100.0 / self.total_kib as f32
    }

    fn swap_used_kib(&self) -> u64 {
        self.swap_total_kib.saturating_sub(self.swap_free_kib)
    }
}

/// What the bar cell and the history keep of a sample: used memory to a tenth
/// of a GiB, the total, pressure to a tenth of a percent, and the colour tier.
/// A sample that agrees with the last one sent here is kept back, and the
/// history repeats the last reading over the slots it would have filled.
type BarKey = (i64, i64, Option<i32>, u8);

impl Sample {
    fn bar_key(&self) -> BarKey {
        (
            (gib(self.used_kib()) * 10.0).round() as i64,
            (gib(self.total_kib) * 10.0).round() as i64,
            self.pressure.map(|stalled| (stalled * 10.0).round() as i32),
            tier(self),
        )
    }
}

#[derive(Debug)]
struct TopProcess {
    pid: u32,
    origin: origin::Origin,
    rss_bytes: u64,
}

#[derive(Debug, Default)]
pub struct State {
    sample: Option<Arc<Sample>>,
    /// The widest reading this machine can produce: its own total. A field
    /// measured from the data cannot drift. Kept here because the total never
    /// changes, so it is formatted once, not on every view.
    widest: String,
    ticks: Ticks,
    /// Percent of memory in use, and pressure, one slot per poll.
    used: History,
    stalled: History,
    chart: Plot,
    /// A group's process table is on screen and lists resident memory for
    /// every process: the popup's own ranking is not scanned.
    table: bool,
}

/// What a poll reads beyond `/proc/meminfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Depth {
    /// Someone is looking: every poll is sent.
    detailed: bool,
    /// The per-process RSS ranking.
    processes: bool,
}

/// The depth is part of the subscription's identity, so opening the popup
/// restarts this stream with the per-process scan switched on.
fn stream(depth: &Depth) -> impl Stream<Item = Message> + use<> {
    let Depth {
        detailed,
        processes,
    } = *depth;
    cosmic::iced::stream::channel(4, async move |mut sender| {
        let mut pressure = Pressure::memory();
        // What the last sample sent to the bar drew, while the popup is shut.
        let mut drawn = None;
        let mut meminfo = None;
        loop {
            // The meminfo read is one `pread` of a held file, cheaper than a
            // trip to a blocking thread; the per-process scan is not, and only
            // runs while the popup is open, on a blocking thread so the
            // runtime's one worker keeps running.
            let mut sampled = read_meminfo(&mut meminfo);
            if processes && let Some(sample) = sampled.as_mut() {
                match tokio::task::spawn_blocking(top_processes).await {
                    Ok(top) => sample.top = top,
                    Err(error) => log::debug!("memory sampler failed: {error}"),
                }
            }
            match sampled {
                Some(sample) => {
                    // Used memory holds still for minutes at a time on an idle
                    // desktop: a poll that reads back the same cell is not worth
                    // waking the bar for.
                    // Pressure is one `pread` of a held file: no thread needed.
                    let sample = Sample {
                        pressure: pressure.some_avg10(),
                        ..sample
                    };
                    let key = sample.bar_key();
                    if detailed || drawn != Some(key) {
                        drawn = Some(key);
                        if sender
                            .send(event_message(Event::Sample(Arc::new(sample))))
                            .await
                            .is_err()
                        {
                            // The bar dropped the subscription.
                            return;
                        }
                    }
                }
                // Unreadable /proc/meminfo: leave the last value on screen and
                // try again next tick rather than ending the subscription.
                None => log::debug!("/proc/meminfo unreadable"),
            }
            tokio::time::sleep_until(crate::bar::beat(POLL)).await;
        }
    })
}

impl State {
    /// `open` selects the sampling depth: the RSS ranking is popup-only.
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
                if self.sample.as_ref().is_none_or(|last| last.total_kib != sample.total_kib) {
                    self.widest = format!("{:.0}G", gib(sample.total_kib));
                }
                let step = self.ticks.advance(std::time::Instant::now());
                self.used.record(step, sample.percent());
                self.stalled
                    .record(step, sample.pressure.unwrap_or(f32::NAN));
                self.chart.invalidate();
                self.sample = Some(sample);
            }
        }
        Task::none()
    }

    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let sample = self.sample.as_ref()?;
        let palette = &ctx.palette;
        let (meter_color, text_color) = match tier(sample) {
            0 => (palette.mauve, palette.fg()),
            1 => (palette.yellow, palette.yellow),
            _ => (palette.red, palette.red),
        };
        Some(crate::theme::lead(
            ICON,
            ctx.font_size,
            palette.muted(),
            [
                plot::cell_meter(sample.percent() / 100.0, meter_color, palette, ctx.font_size),
                crate::theme::text_fixed(
                    format!("{:.0}G", gib(sample.used_kib())),
                    self.widest.as_str(),
                    ctx.font_size,
                    cosmic::theme::Text::Color(text_color),
                ),
            ],
        ))
    }

    /// Data arrives on this module's own timer; the bar clock stays slow.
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
        let percent = sample.percent();
        let color = attention(sample, palette);

        let swap = if sample.swap_total_kib == 0 {
            "none".to_string()
        } else {
            format!(
                "{:.1} / {:.1} GiB",
                gib(sample.swap_used_kib()),
                gib(sample.swap_total_kib)
            )
        };
        // Any swap in use on a 96 GiB box is worth noticing.
        let swap_color = if sample.swap_used_kib() > 0 {
            palette.peach
        } else {
            palette.muted()
        };

        let available = format!("{:.1} GiB", gib(sample.available_kib));
        let cached = format!("{:.1} GiB", gib(sample.cached_kib));
        let mut card = Card::new()
            .block(
                popup::column()
                    .push(popup::split(
                        popup::title(
                            format!(
                                "{:.1} GiB of {:.1} GiB",
                                gib(sample.used_kib()),
                                gib(sample.total_kib)
                            ),
                            ctx,
                        ),
                        [popup::title(format!("{percent:.0}%"), ctx)
                            .class(cosmic::theme::Text::Color(color))
                            .into()],
                    ))
                    .push(meter(sample, palette, METER_HEIGHT)),
            )
            .block(plot::history(
                &self.chart,
                [
                    (
                        plot::Line::percent(self.used.all(), palette.mauve, plot::Style::Area),
                        "used %",
                    ),
                    (
                        plot::Line::percent(self.stalled.all(), palette.blue, plot::Style::Solid),
                        "waiting %",
                    ),
                ],
                marks,
                ctx,
            ))
            .maybe(table)
            .block(
                popup::column()
                    .push(popup::section("breakdown", ctx))
                    .push(
                        popup::detail_row("available", available, ctx)
                            .glyph(ICON_FREE)
                            .color(palette.green),
                    )
                    .push(
                        popup::detail_row("page cache", cached, ctx)
                            .glyph(ICON_CACHE)
                            .color(palette.blue),
                    )
                    .push(popup::detail_row("swap", swap, ctx).glyph(ICON_SWAP).color(swap_color))
                    .push_maybe(sample.pressure.map(|stalled| {
                        popup::detail_row(
                            "waiting",
                            format!("{stalled:.1}% of the last 10 s"),
                            ctx,
                        )
                        .glyph(ICON_STALL)
                        .color(color)
                    })),
            );

        if !sample.top.is_empty() {
            // Scaled against the biggest listed process, not total RAM: on
            // 96 GiB every bar would otherwise be a sliver.
            let largest = sample
                .top
                .iter()
                .map(|process| process.rss_bytes)
                .max()
                .unwrap_or(1)
                .max(1);
            let mut block = popup::column().push(popup::section("processes", ctx));
            for process in &sample.top {
                // Which script, which project, launched by what: five rows of
                // `python` would say nothing about whose memory this is.
                let context = (!process.origin.context.is_empty())
                    .then(|| popup::detail(process.origin.context.join(" · "), ctx));
                block = block.push(
                    popup::lines()
                        .push(popup::split(
                            popup::item(process.origin.name.as_str(), ctx),
                            [
                                popup::detail(format!("{}", process.pid), ctx)
                                    .class(cosmic::theme::Text::Color(palette.overlay0))
                                    .into(),
                                popup::detail(
                                    format!("{:>5.0} MiB", process.rss_bytes as f64 / (KIB * KIB)),
                                    ctx,
                                )
                                .class(cosmic::theme::Text::Color(palette.mauve))
                                .into(),
                            ],
                        ))
                        .push_maybe(context)
                        .push(popup::meter(
                            process.rss_bytes as f32 / largest as f32,
                            palette.mauve,
                            palette,
                            PROCESS_METER_HEIGHT,
                        )),
                );
            }
            card = card.block(block);
        }

        Some(card.build())
    }
}

fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Memory(event))
}

/// How much trouble memory is in: 0 calm, 1 reclaim is getting in the way,
/// 2 thrashing. From pressure where the kernel has it, and from waybar's
/// percent-used states where it does not. Split out from the colour so a
/// sample can be compared for "draws the same" without a palette in hand.
fn tier(sample: &Sample) -> u8 {
    match sample.pressure {
        Some(stalled) => (stalled >= PRESSURE_NOTICE) as u8 + (stalled >= PRESSURE_ALERT) as u8,
        None => {
            let percent = sample.percent();
            (percent >= WARNING) as u8 + (percent >= CRITICAL) as u8
        }
    }
}

/// The colour of text that reports the tier: plain while calm.
fn attention(sample: &Sample, palette: &Palette) -> Color {
    match tier(sample) {
        0 => palette.fg(),
        1 => palette.yellow,
        _ => palette.red,
    }
}

fn gib(kib: u64) -> f64 {
    kib as f64 / (KIB * KIB)
}

/// The usage meter, coloured by the tier the cell reports, in memory's own
/// mauve while calm.
fn meter<'a>(sample: &Sample, palette: &Palette, height: f32) -> Element<'a, Message> {
    let fraction = sample.percent() / 100.0;
    let color = match tier(sample) {
        0 => palette.mauve,
        1 => palette.yellow,
        _ => palette.red,
    };
    popup::meter(fraction, color, palette, height)
}

/// One read of `/proc/meminfo` through `file`, opened on first use and again
/// after a failed read. `None` only when it is unreadable, which keeps the
/// last good value on screen instead of showing zeroes.
fn read_meminfo(file: &mut Option<Text>) -> Option<Sample> {
    if file.is_none() {
        *file = Text::open(std::path::Path::new("/proc/meminfo")).ok();
    }
    match file.as_mut()?.read() {
        Ok(text) => parse_meminfo(text),
        Err(_) => {
            *file = None;
            None
        }
    }
}

fn parse_meminfo(text: &str) -> Option<Sample> {
    let mut sample = Sample::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        // Every field used here is reported in kB (= KiB, despite the unit).
        let Some(kib) = value
            .split_whitespace()
            .next()
            .and_then(|number| number.parse::<u64>().ok())
        else {
            continue;
        };
        match key {
            "MemTotal" => sample.total_kib = kib,
            "MemAvailable" => sample.available_kib = kib,
            "Cached" => sample.cached_kib = kib,
            "SwapTotal" => sample.swap_total_kib = kib,
            "SwapFree" => sample.swap_free_kib = kib,
            _ => continue,
        }
    }
    if sample.total_kib == 0 {
        return None;
    }
    Some(sample)
}

/// The largest resident processes owned by this user.
fn top_processes() -> Vec<TopProcess> {
    use std::os::unix::fs::MetadataExt;

    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let uid = *UID;

    let mut ranked: Vec<(u32, u64)> = Vec::with_capacity(512);
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // Owner of /proc/<pid> is the process's real uid.
        if entry.metadata().ok().map(|meta| meta.uid()) != Some(uid) {
            continue;
        }
        // statm: size resident shared text lib data dirty, in pages.
        let Ok(statm) = std::fs::read_to_string(entry.path().join("statm")) else {
            continue;
        };
        let Some(resident) = statm
            .split_whitespace()
            .nth(1)
            .and_then(|pages| pages.parse::<u64>().ok())
        else {
            continue;
        };
        ranked.push((pid, resident * PAGE_BYTES));
    }

    ranked.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.1));
    ranked.truncate(TOP_PROCESSES);
    ranked
        .into_iter()
        .map(|(pid, rss_bytes)| TopProcess {
            pid,
            // Read only for the few winners: the four extra reads per process
            // would multiply the syscalls for a list that shows five names.
            origin: origin::identify(pid),
            rss_bytes,
        })
        .collect()
}

/// Owner of this bar. `/proc/self`'s owner is this process's real uid, and it
/// cannot change, so it is resolved once for the life of the bar.
static UID: std::sync::LazyLock<u32> = std::sync::LazyLock::new(|| {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|meta| meta.uid())
        .unwrap_or(0)
});

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(used_percent: u64, pressure: Option<f32>) -> Sample {
        Sample {
            total_kib: 100 * 1024 * 1024,
            available_kib: (100 - used_percent) * 1024 * 1024,
            pressure,
            ..Sample::default()
        }
    }

    #[test]
    fn full_memory_is_calm_until_tasks_stall_on_it() {
        assert_eq!(tier(&sample(95, Some(0.0))), 0);
        assert_eq!(tier(&sample(40, Some(2.5))), 1);
        assert_eq!(tier(&sample(40, Some(12.0))), 2);
        // Without PSI, percent used is all there is.
        assert_eq!(tier(&sample(80, None)), 1);
        assert_eq!(tier(&sample(95, None)), 2);
    }

    #[test]
    fn a_change_in_pressure_alone_is_sent_for_the_history() {
        assert_ne!(
            sample(50, Some(0.0)).bar_key(),
            sample(50, Some(0.5)).bar_key()
        );
        assert_eq!(
            sample(50, Some(0.51)).bar_key(),
            sample(50, Some(0.49)).bar_key()
        );
    }

    #[test]
    fn samples_feed_the_history_and_the_reserved_width() {
        let mut state = State::default();
        let _ = state.update(Event::Sample(Arc::new(sample(25, Some(1.0)))));
        assert_eq!(state.widest, "100G");
        assert_eq!(state.used.latest(), Some(25.0));
        assert_eq!(state.stalled.latest(), Some(1.0));
    }
}
