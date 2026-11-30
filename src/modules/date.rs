//! Date, with a real calendar in its popup instead of a pango tooltip.
//!
//! Events come from GNOME Calendar's Evolution Data Server calendars through
//! the `cosmicbar-calendar` worker (see [`agenda`]). It runs while the popup is
//! open and, only when `next_event` is set, all the time for the bar's
//! next-event chip; with it unset nothing calendar-related runs in the
//! background.

mod agenda;

use std::process::Stdio;
use std::sync::Arc;

use cosmic::app::Task;
use cosmic::iced::futures::{Stream, StreamExt};
use cosmic::iced::{Alignment, Color, Length, Subscription};
use cosmic::widget;
use cosmic::widget::calendar::{CalendarModel, get_calendar_first};
use cosmic::{Apply, Element};
use jiff::ToSpan;
use jiff::civil::{Date, Weekday};
use jiff::tz::TimeZone;

use self::agenda::{Entry, Next, Requests, Snapshot, Update, Want};
use crate::bar::Message;
use crate::modules::{Ctx, ModuleEvent};
use crate::popup::{self, Card, Chip};
use crate::theme::Island;

pub const ISLAND: Island = Island::Join;

/// nf-md-calendar-month
const ICON: &str = "\u{f0e17}";
/// nf-md-calendar-clock
const NEXT_ICON: &str = "\u{f00f0}";

#[derive(Debug, Clone)]
pub enum Event {
    PrevMonth,
    NextMonth,
    Select(Date),
    Today(Date),
    Copy(Date),
    Open(Date),
    Opened(Result<(), String>),
    Agenda(AgendaUpdate),
}

/// A worker update, opaque outside this module.
#[derive(Clone)]
pub struct AgendaUpdate(Update);

// Module messages are logged by the bar. Never include private calendar content.
impl std::fmt::Debug for AgendaUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Update::Connected(_) => f.write_str("Connected"),
            Update::Snapshot(snapshot) => f
                .debug_struct("Snapshot")
                .field("ranges", &snapshot.want.ranges)
                .field("event_count", &snapshot.events.len())
                .finish(),
            Update::Failed(_) => f.write_str("Failed"),
        }
    }
}

pub struct State {
    calendar: CalendarModel,
    follows_selected_day: bool,
    follows_visible_day: bool,
    copied: Option<Date>,
    error: Option<String>,
    /// Config `next_event`: keep the worker running for the bar's chip.
    next_event: bool,
    /// This module's popup is on screen.
    open: bool,
    today: Date,
    /// The bar's time zone, read once per tick, and its IANA name, which the
    /// worker places days in. Every day boundary the popup and chip draw uses
    /// this one zone, so they agree with the snapshot they read.
    tz: TimeZone,
    zone: String,
    /// Pipe to the running worker stream, if one is running.
    requests: Option<Requests>,
    /// Latest answer from the running worker.
    agenda: Option<Arc<Snapshot>>,
    /// Why the worker is restarting. The last answer stays for the chip: a
    /// backend restart should not blank the bar.
    failure: Option<String>,
    /// The cell's text and the chip's title and countdown, rebuilt when the
    /// clock ticks or an answer arrives rather than on every frame the bar
    /// draws: a hover repaints the bar, and that should not reformat dates
    /// or rescan the agenda.
    label: String,
    chip: Option<(String, String)>,
    /// The minute `chip` was computed for, so the bar's per-second tick (while
    /// some other module shows seconds) does not rescan the agenda.
    chip_minute: i64,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("calendar", &self.calendar)
            .field("next_event", &self.next_event)
            .field("open", &self.open)
            .field("connected", &self.requests.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for State {
    fn default() -> Self {
        Self::at(&jiff::Zoned::now())
    }
}

impl State {
    fn at(now: &jiff::Zoned) -> Self {
        let today = now.date();
        Self {
            calendar: CalendarModel::new(today, today),
            follows_selected_day: true,
            follows_visible_day: true,
            copied: None,
            error: None,
            next_event: false,
            open: false,
            today,
            tz: now.time_zone().clone(),
            zone: zone_name(now.time_zone()),
            requests: None,
            agenda: None,
            failure: None,
            label: now.strftime("%m-%d").to_string(),
            chip: None,
            chip_minute: i64::MIN,
        }
    }

    /// Advance untouched calendar fields with the wall clock while preserving
    /// any month or day the user deliberately chose.
    pub(crate) fn sync_today(&mut self, now: &jiff::Zoned) {
        let today = now.date();
        if self.follows_selected_day {
            self.calendar.selected = today;
        }
        if self.follows_visible_day {
            self.calendar.visible = today;
        }
        let mut moved = self.today != today;
        if moved {
            self.today = today;
            self.label = now.strftime("%m-%d").to_string();
        }
        if *now.time_zone() != self.tz {
            self.tz = now.time_zone().clone();
            self.zone = zone_name(&self.tz);
            moved = true;
        }
        if moved {
            self.request();
        }
        let now = now.timestamp().as_second();
        if now.div_euclid(60) != self.chip_minute {
            self.update_chip(now);
        }
    }

    /// Recompute the chip for `now`, in Unix seconds.
    fn update_chip(&mut self, now: i64) {
        self.chip_minute = now.div_euclid(60);
        self.chip = match self.snapshot_for(self.today) {
            Some(snapshot) if self.next_event => snapshot
                .next(now)
                .map(|(event, next)| (elide(&event.title, CHIP_TITLE_LIMIT), countdown(next))),
            _ => None,
        };
    }

    /// Config `next_event`. Off, the worker runs only while the popup is open.
    pub(crate) fn set_next_event(&mut self, enabled: bool) {
        self.next_event = enabled;
        self.request();
        if !enabled && !self.open {
            self.release();
        }
        self.update_chip(jiff::Timestamp::now().as_second());
    }

    /// The worker stops when nothing on screen wants it. What it said goes
    /// too, so reopening shows "loading" rather than hours-old events.
    fn release(&mut self) {
        self.requests = None;
        self.agenda = None;
        self.failure = None;
    }

    /// Called after every bar update with whether this popup is on screen.
    pub(crate) fn set_open(&mut self, open: bool) {
        if self.open != open {
            self.open = open;
            self.request();
            if !open && !self.next_event {
                self.release();
            }
        }
    }

    /// What the worker should be watching: the popup's grid, plus one more day
    /// for the "tomorrow" summary, while it is open, and today and tomorrow for
    /// the chip, whose hour ahead can cross midnight.
    fn want(&self) -> Option<Want> {
        let mut ranges = Vec::with_capacity(2);
        if self.open {
            let (first, weeks) = month_grid(self.calendar.visible);
            let days = i64::try_from(weeks * 7 + 1).unwrap_or(43);
            ranges.push((first, first.checked_add(days.days()).ok()?));
        }
        if self.next_event {
            ranges.push((self.today, self.today.checked_add(2.days()).ok()?));
        }
        (!ranges.is_empty()).then(|| Want {
            zone: self.zone.clone(),
            ranges,
        })
    }

    /// Tell the worker what is on screen. A no-op unless that changed: this
    /// runs after every bar update.
    fn request(&self) {
        let Some(requests) = &self.requests else {
            return;
        };
        let want = self.want();
        requests.send_if_modified(|current| {
            if want.is_none() || *current == want {
                return false;
            }
            *current = want;
            true
        });
    }

    pub fn subscription(&self, open: bool) -> Subscription<Message> {
        // Without a named zone the worker cannot place days; the popup says so
        // instead of restarting a worker that can only fail.
        if (open || self.next_event) && !self.zone.is_empty() {
            Subscription::run(agenda_stream)
        } else {
            Subscription::none()
        }
    }

    pub fn update(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Agenda(AgendaUpdate(update)) => {
                match update {
                    // A new worker knows nothing yet, and what an old one said
                    // may be stale by the time the popup reopens.
                    Update::Connected(requests) => {
                        self.requests = Some(requests);
                        self.agenda = None;
                        self.failure = None;
                        self.request();
                    }
                    Update::Snapshot(snapshot) => {
                        self.agenda = Some(snapshot);
                        self.failure = None;
                    }
                    Update::Failed(error) => self.failure = Some(error),
                }
                self.update_chip(jiff::Timestamp::now().as_second());
                Task::none()
            }
            Event::PrevMonth => {
                self.move_month(-1);
                Task::none()
            }
            Event::NextMonth => {
                self.move_month(1);
                Task::none()
            }
            Event::Select(date) => {
                if date.month() != self.calendar.visible.month()
                    || date.year() != self.calendar.visible.year()
                {
                    self.calendar.visible = date;
                }
                self.calendar.selected = date;
                self.follows_selected_day = false;
                self.follows_visible_day = false;
                self.copied = None;
                self.request();
                Task::none()
            }
            Event::Today(today) => {
                self.calendar.selected = today;
                self.calendar.visible = today;
                self.follows_selected_day = true;
                self.follows_visible_day = true;
                self.copied = None;
                self.request();
                Task::none()
            }
            Event::Copy(date) => {
                self.copied = Some(date);
                cosmic::iced::clipboard::write(numeric_date(date))
            }
            Event::Open(date) => {
                self.error = None;
                Task::future(async move {
                    cosmic::Action::App(event_message(Event::Opened(
                        spawn_calendar(date).map_err(|error| format!("{error:#}")),
                    )))
                })
            }
            Event::Opened(Ok(())) => Task::done(cosmic::Action::App(Message::ClosePopup)),
            Event::Opened(Err(error)) => {
                log::warn!("calendar launch failed: {error}");
                self.error = Some(error);
                Task::none()
            }
        }
    }

    /// The answer, when it covers `day`.
    fn snapshot_for(&self, day: Date) -> Option<&Snapshot> {
        self.agenda
            .as_deref()
            .filter(|snapshot| snapshot.want.zone == self.zone && snapshot.want.covers(day))
    }

    /// The bar's next-event chip: the event starting within the hour, or the
    /// one running now. Drawn after the cells of this module's island, so it
    /// follows the time when date and time are joined.
    pub fn accessory(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        let (title, countdown) = self.chip.as_ref()?;
        Some(
            widget::Row::new()
                .push(crate::theme::label(
                    NEXT_ICON,
                    title.as_str(),
                    ctx.font_size,
                    cosmic::theme::Text::Default,
                ))
                .push(
                    crate::theme::text(countdown.as_str())
                        .size(ctx.font_size)
                        .class(cosmic::theme::Text::Color(ctx.palette.muted())),
                )
                .spacing(crate::theme::GLYPH_GAP)
                .align_y(Alignment::Center)
                .into(),
        )
    }

    fn move_month(&mut self, months: i64) {
        let month = shift_month(self.calendar.visible, months);
        self.calendar.visible = select_in_month(month, self.calendar.selected.day());
        self.calendar.selected = self.calendar.visible;
        self.follows_selected_day = false;
        self.follows_visible_day = false;
        self.copied = None;
        self.request();
    }

    pub fn view(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        Some(crate::theme::label(
            ICON,
            self.label.as_str(),
            ctx.font_size,
            cosmic::theme::Text::Default,
        ))
    }

    /// Mirrors `popup`'s own test, so the bar can ask which cells are
    /// clickable without building any popup's contents.
    pub fn has_popup(&self) -> bool {
        true
    }

    pub fn popup(&self, ctx: &Ctx) -> Option<Element<'_, Message>> {
        const PREVIOUS: &str = "\u{f0141}";
        const NEXT: &str = "\u{f0142}";

        let heading = widget::Row::new()
            .push(popup::title(month_name(self.calendar.visible), ctx))
            .push(popup::section(
                weekday(self.calendar.selected.weekday()),
                ctx,
            ))
            .spacing(popup::ROW_GAP)
            .align_y(Alignment::Center);
        let header = popup::split(
            heading,
            [
                popup::icon_chip(
                    PREVIOUS,
                    Chip::Plain,
                    ctx,
                    Some(event_message(Event::PrevMonth)),
                ),
                popup::icon_chip(
                    NEXT,
                    Chip::Plain,
                    ctx,
                    Some(event_message(Event::NextMonth)),
                ),
                popup::popout(
                    ctx,
                    Some(event_message(Event::Open(self.calendar.selected))),
                ),
            ],
        );

        let mut weekdays = widget::Row::new().spacing(DAY_GAP);
        for label in ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"] {
            weekdays = weekdays.push(
                popup::section(label, ctx)
                    .width(Length::Fixed(DAY_SIZE))
                    .align_x(Alignment::Center),
            );
        }

        let zone = &self.tz;
        let now = jiff::Timestamp::from_millisecond(ctx.now_ms)
            .unwrap_or_else(|_| jiff::Timestamp::now())
            .to_zoned(zone.clone());
        let today = now.date();
        let (first, weeks) = month_grid(self.calendar.visible);
        let snapshot = self
            .agenda
            .as_deref()
            .filter(|snapshot| snapshot.want.zone == self.zone);
        let busy = snapshot
            .map(|snapshot| snapshot.busy(first, weeks * 7, MAX_DOTS, zone))
            .unwrap_or_default();
        let mut week_rows = widget::Column::new().spacing(popup::GAP);
        for week in 0..weeks {
            let mut days = widget::Row::new().spacing(DAY_GAP);
            for day in 0..7 {
                let index = week * 7 + day;
                let offset = i64::try_from(index).unwrap_or_default();
                let date = first.checked_add(offset.days()).unwrap_or(first);
                let in_month = date.month() == self.calendar.visible.month()
                    && date.year() == self.calendar.visible.year();
                let dots: Vec<Color> = match (snapshot, busy.get(index)) {
                    (Some(snapshot), Some(calendars)) if snapshot.want.covers(date) => calendars
                        .iter()
                        .map(|&calendar| snapshot.color(calendar).unwrap_or(ctx.palette.accent()))
                        .collect(),
                    _ => Vec::new(),
                };
                days = days.push(day_button(
                    date,
                    in_month,
                    date == self.calendar.selected,
                    date == today,
                    &dots,
                    ctx,
                ));
            }
            week_rows = week_rows.push(days);
        }

        let calendar = widget::Column::new()
            .spacing(popup::GAP)
            .push(weekdays)
            .push(week_rows)
            .apply(widget::container)
            .width(Length::Fixed(CALENDAR_WIDTH))
            .align_x(Alignment::Center);

        let selected = self.calendar.selected;
        let week = selected.iso_week_date().week();
        let status = match self.copied == Some(selected) {
            true => format!("copied to clipboard · week {week}"),
            false => format!("{} · week {week}", relative_date(selected, today)),
        };
        let mut actions: Vec<Element<'_, Message>> = vec![popup::chip(
            numeric_date(selected),
            Chip::Plain,
            ctx,
            Some(event_message(Event::Copy(selected))),
        )];
        if selected != today {
            actions.push(popup::chip(
                "today",
                Chip::Plain,
                ctx,
                Some(event_message(Event::Today(today))),
            ));
        }
        // What the next day holds, from the grid's own answer: the range asked
        // for runs one day past the last cell for exactly this.
        let following = selected.tomorrow().ok().and_then(|next| {
            let snapshot = self.snapshot_for(next)?;
            Some(day_summary(
                &relative_date(next, today),
                &snapshot.on(next, zone),
                next,
                zone,
            ))
        });
        let selection = popup::lines()
            .push(popup::detail(status, ctx))
            .push_maybe(following.map(|summary| popup::detail(summary, ctx)));
        let body = widget::Row::new()
            .push(self.agenda_view(&now, zone, ctx))
            .push(calendar)
            .spacing(AGENDA_GAP)
            .width(Length::Shrink);

        Some(
            Card::new()
                .block(header)
                .block(body)
                .block(popup::split(selection, actions))
                .maybe(self.error.as_ref().map(|error| {
                    popup::detail(error.as_str(), ctx)
                        .class(cosmic::theme::Text::Color(ctx.palette.red))
                }))
                .build_fit(),
        )
    }

    fn agenda_view(&self, now: &jiff::Zoned, zone: &TimeZone, ctx: &Ctx) -> Element<'_, Message> {
        let today = now.date();
        let mut items = popup::column().width(Length::Shrink);
        let selected = self.calendar.selected;
        let mut count = None;
        let failure = match self.zone.is_empty() {
            true => Some("Set a named system time zone to read calendars"),
            false => self.failure.as_deref(),
        };
        match (failure, self.snapshot_for(selected)) {
            (Some(error), _) => {
                items = items
                    .push(
                        popup::item("Calendar unavailable", ctx)
                            .class(cosmic::theme::Text::Color(ctx.palette.red)),
                    )
                    .push(
                        popup::detail(error, ctx)
                            .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph),
                    )
                    .push_maybe(
                        (!self.zone.is_empty()).then(|| popup::detail("Reconnecting…", ctx)),
                    );
            }
            (_, None) => {
                items = items.push(popup::detail("Loading events…", ctx));
            }
            (_, Some(snapshot)) => {
                let events = snapshot.on(selected, zone);
                count = Some(events.len());
                if events.is_empty() {
                    items = items.push(popup::detail("No events", ctx));
                }
                let now_secs = now.timestamp().as_second();
                let is_today = selected == today;
                // The badge goes on the event the bar's chip would show.
                let next = is_today.then(|| snapshot.next(now_secs)).flatten();
                // Today's now-line sits after everything already started, once
                // there is a timed event for it to be between.
                let mut line_due = is_today && events.iter().any(|event| !event.all_day);
                for event in events {
                    if line_due && !event.all_day && event.start >= now_secs {
                        items = items.push(now_line(now, ctx));
                        line_due = false;
                    }
                    let badge = next
                        .filter(|(next, _)| std::ptr::eq(*next, event))
                        .map(|(_, next)| next);
                    let past = is_today && event.end <= now_secs && !event.all_day;
                    items =
                        items.push(event_row(event, snapshot, selected, zone, badge, past, ctx));
                }
                if line_due {
                    items = items.push(now_line(now, ctx));
                }
            }
        }
        // The grid keeps its native cell size. Only agenda text wraps when the
        // popup's maximum width is reached; short text is measured, not padded
        // out to the cap. The scrollbar claims space only when needed.
        let events = widget::scrollable(items)
            .width(Length::Shrink)
            .height(Length::Shrink)
            .scrollbar_width(6.0)
            .scroller_width(6.0)
            .spacing(2.0)
            .class(cosmic::theme::iced::Scrollable::Minimal)
            .apply(widget::container)
            .max_height(240.0)
            .width(Length::Shrink);
        popup::column()
            .width(Length::Shrink)
            .push(
                popup::lines()
                    .width(Length::Shrink)
                    .push(popup::title(
                        if selected == today {
                            "Today".to_owned()
                        } else {
                            numeric_date(selected)
                        },
                        ctx,
                    ))
                    .push(popup::detail(
                        match count {
                            Some(count) => events_label(count),
                            None => "GNOME Calendar".to_owned(),
                        },
                        ctx,
                    )),
            )
            .push(events)
            .max_width(
                crate::bar::CALENDAR_MAX_WIDTH - CALENDAR_WIDTH - AGENDA_GAP - 2.0 * popup::PAD_X,
            )
            .into()
    }

    pub fn fast_tick(&self, _open: bool) -> bool {
        false
    }
}

/// One worker stream for as long as the popup is open, or for as long as the
/// bar runs with `next_event` set. Dropping it kills the worker.
fn agenda_stream() -> impl Stream<Item = Message> + use<> {
    agenda::watch().map(|update| event_message(Event::Agenda(AgendaUpdate(update))))
}

/// One agenda row: time, a bar in the calendar's colour, the title with its
/// countdown when it is next, and where it is and whose calendar it is from.
fn event_row<'a>(
    event: &'a Entry,
    snapshot: &'a Snapshot,
    day: Date,
    zone: &TimeZone,
    badge: Option<Next>,
    past: bool,
    ctx: &Ctx,
) -> Element<'a, Message> {
    let palette = ctx.palette;
    let mut color = snapshot.color(event.calendar).unwrap_or(palette.accent());
    let (text, subtle) = match past {
        true => {
            color.a = 0.5;
            (palette.faint(), palette.faint())
        }
        false => (palette.fg(), palette.muted()),
    };
    let (when, length) = times(event, day, zone);
    let time = popup::lines()
        .width(Length::Fixed(TIME_WIDTH))
        .push(popup::detail(when, ctx).class(cosmic::theme::Text::Color(subtle)))
        .push_maybe(length.map(|length| {
            popup::detail(length, ctx).class(cosmic::theme::Text::Color(palette.faint()))
        }));
    let bar = widget::space::vertical()
        .width(Length::Fixed(EVENT_BAR_WIDTH))
        .height(Length::Fill)
        .apply(widget::container)
        .width(Length::Fixed(EVENT_BAR_WIDTH))
        .height(Length::Fill)
        .class(swatch(color, EVENT_BAR_WIDTH / 2.0));
    let title = widget::Row::new()
        .push(
            popup::item(event.title.as_str(), ctx)
                .class(cosmic::theme::Text::Color(text))
                .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph),
        )
        .push_maybe(badge.map(|next| tag(next, ctx)))
        .spacing(popup::GAP)
        .align_y(Alignment::Center);
    let place = [
        event.location.as_deref(),
        snapshot.calendar_name(event.calendar),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    let about =
        popup::lines()
            .width(Length::Shrink)
            .push(title)
            .push_maybe((!place.is_empty()).then(|| {
                popup::detail(place, ctx)
                    .class(cosmic::theme::Text::Color(subtle))
                    .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
            }));
    widget::Row::new()
        .push(time)
        .push(bar)
        .push(about)
        .spacing(popup::ROW_GAP)
        .into()
}

/// "in 14m" beside the next event, tinted like the accent it is.
fn tag<'a>(next: Next, ctx: &Ctx) -> Element<'a, Message> {
    let accent = ctx.palette.accent();
    let label = match next {
        Next::In(minutes) if minutes > 0 => format!("in {}", countdown(next)),
        _ => countdown(next),
    };
    crate::theme::text(label)
        .size(ctx.small())
        .class(cosmic::theme::Text::Color(accent))
        .apply(widget::container)
        .padding([0.0, 5.0])
        .class(swatch(Color { a: 0.22, ..accent }, 4.0))
        .into()
}

/// The current time across today's agenda: a dot, a rule and the clock.
fn now_line<'a>(now: &jiff::Zoned, ctx: &Ctx) -> Element<'a, Message> {
    let red = ctx.palette.red;
    let dot = widget::space::horizontal()
        .width(Length::Fixed(NOW_DOT))
        .height(Length::Fixed(NOW_DOT))
        .apply(widget::container)
        .class(swatch(red, NOW_DOT / 2.0));
    let rule = widget::space::horizontal()
        .width(Length::Fill)
        .height(Length::Fixed(1.5))
        .apply(widget::container)
        .width(Length::Fill)
        .class(swatch(red, 0.75));
    widget::Row::new()
        .push(dot)
        .push(rule)
        .push(
            popup::detail(now.strftime("%H:%M").to_string(), ctx)
                .class(cosmic::theme::Text::Color(red)),
        )
        .spacing(popup::GAP)
        .align_y(Alignment::Center)
        .into()
}

/// A flat, rounded patch of colour.
fn swatch(color: Color, radius: f32) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |_theme| widget::container::Style {
        background: Some(cosmic::iced::Background::Color(color)),
        border: cosmic::iced::Border {
            radius: radius.into(),
            ..Default::default()
        },
        ..Default::default()
    })
}

/// The time column of an agenda row on `day`: when it starts and how long it
/// runs, or until when for an event that began on an earlier day.
fn times(event: &Entry, day: Date, zone: &TimeZone) -> (String, Option<String>) {
    let local = |stamp: i64| {
        jiff::Timestamp::from_second(stamp)
            .unwrap_or_default()
            .to_zoned(zone.clone())
    };
    let (start, end) = (local(event.start), local(event.end));
    let days = |start: &jiff::Zoned, end: &jiff::Zoned| {
        (end.date().duration_since(start.date()).as_hours() / 24).max(1)
    };
    if event.all_day {
        let days = days(&start, &end);
        return ("all day".to_owned(), (days > 1).then(|| format!("{days}d")));
    }
    let clock = |time: &jiff::Zoned| time.strftime("%H:%M").to_string();
    match (start.date() == day, end.date() == day) {
        (true, _) => (
            clock(&start),
            (event.end > event.start).then(|| duration(event.end - event.start)),
        ),
        (false, true) => ("until".to_owned(), Some(clock(&end))),
        (false, false) => ("all day".to_owned(), None),
    }
}

/// `30m`, `1h`, `1h 30m`, `2d`.
/// `30m`, `1h`, `1h 30m`, `25h`; days only from two of them, as `2d 3h`.
fn duration(seconds: i64) -> String {
    let minutes = (seconds + 59) / 60;
    let (hours, minutes) = (minutes / 60, minutes % 60);
    match (hours, minutes) {
        (0, minutes) => format!("{minutes}m"),
        (hours, 0) if hours < 48 => format!("{hours}h"),
        (hours, minutes) if hours < 48 => format!("{hours}h {minutes}m"),
        (hours, _) if hours % 24 == 0 => format!("{}d", hours / 24),
        (hours, _) => format!("{}d {}h", hours / 24, hours % 24),
    }
}

/// The countdown on the chip and the agenda's tag.
fn countdown(next: Next) -> String {
    match next {
        Next::In(0) | Next::Ongoing => "now".to_owned(),
        Next::In(60) => "1h".to_owned(),
        Next::In(minutes) => format!("{minutes}m"),
    }
}

fn events_label(count: usize) -> String {
    match count {
        0 => "no events".to_owned(),
        1 => "1 event".to_owned(),
        count => format!("{count} events"),
    }
}

/// "tomorrow: 2 events · first at 10:00", for the day after the selection.
fn day_summary(label: &str, events: &[&Entry], day: Date, zone: &TimeZone) -> String {
    let Some(start) = day
        .to_zoned(zone.clone())
        .ok()
        .map(|start| start.timestamp().as_second())
    else {
        return format!("{label}: {}", events_label(events.len()));
    };
    let first = events
        .iter()
        .filter(|event| !event.all_day && event.start >= start)
        .map(|event| event.start)
        .min();
    match (events.len(), first) {
        (0, _) => format!("{label}: no events"),
        (count, Some(first)) => format!(
            "{label}: {} · first at {}",
            events_label(count),
            jiff::Timestamp::from_second(first)
                .unwrap_or_default()
                .to_zoned(zone.clone())
                .strftime("%H:%M")
        ),
        (count, None) => format!("{label}: {}", events_label(count)),
    }
}

/// At most `limit` characters, the last of them an ellipsis when cut. The bar
/// has a budget for a chip; an event title does not.
fn elide(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some(_) => {
            let mut kept: String = text.chars().take(limit.saturating_sub(1)).collect();
            kept.truncate(kept.trim_end().len());
            kept.push('…');
            kept
        }
        None => text.to_owned(),
    }
}

/// IANA name of a zone, or empty for one without (a bare offset), which the
/// worker reports as an unknown zone instead of guessing.
fn zone_name(zone: &TimeZone) -> String {
    zone.iana_name().unwrap_or_default().to_owned()
}

const DAY_SIZE: f32 = 28.0;
const DAY_GAP: f32 = 4.0;
const CALENDAR_WIDTH: f32 = 7.0 * DAY_SIZE + 6.0 * DAY_GAP;
const AGENDA_GAP: f32 = 24.0;
/// Agenda time column: fits "all day" and "until" at the detail size.
const TIME_WIDTH: f32 = 44.0;
const EVENT_BAR_WIDTH: f32 = 3.0;
const NOW_DOT: f32 = 7.0;
/// Calendars marked under one day of the grid, as dots.
const MAX_DOTS: usize = 3;
const DOT_SIZE: f32 = 3.0;
/// Characters of an event title on the bar's chip.
const CHIP_TITLE_LIMIT: usize = 24;
const DAY_RADIUS: f32 = 7.0;
const CALENDAR_APP: &str = "gnome-calendar";

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

fn month_name(date: Date) -> String {
    format!("{} {}", month(date), date.year())
}

fn month(date: Date) -> &'static str {
    let index = usize::try_from(date.month().saturating_sub(1)).unwrap_or_default();
    MONTHS[index]
}

fn weekday(day: Weekday) -> &'static str {
    match day {
        Weekday::Monday => "Monday",
        Weekday::Tuesday => "Tuesday",
        Weekday::Wednesday => "Wednesday",
        Weekday::Thursday => "Thursday",
        Weekday::Friday => "Friday",
        Weekday::Saturday => "Saturday",
        Weekday::Sunday => "Sunday",
    }
}

fn numeric_date(date: Date) -> String {
    format!("{:02}-{:02}-{:04}", date.day(), date.month(), date.year())
}

fn relative_date(date: Date, today: Date) -> String {
    let days = date.duration_since(today).as_hours() / 24;
    match days {
        0 => "today".into(),
        1 => "tomorrow".into(),
        -1 => "yesterday".into(),
        days if days > 0 => format!("in {days} days"),
        days => format!("{} days ago", -days),
    }
}

fn month_grid(visible: Date) -> (Date, usize) {
    let first_of_month = visible.with().day(1).build().unwrap_or(visible);
    let first = get_calendar_first(
        first_of_month.year(),
        first_of_month.month(),
        Weekday::Monday,
    );
    let leading =
        usize::try_from(first_of_month.duration_since(first).as_hours() / 24).unwrap_or_default();
    (first, (leading + days_in_month(first_of_month)).div_ceil(7))
}

fn days_in_month(month: Date) -> usize {
    let next = shift_month(month, 1);
    let last = next.checked_sub(1.days()).unwrap_or(month);
    usize::try_from(last.day()).unwrap_or(31)
}

fn select_in_month(month: Date, day: i8) -> Date {
    let day = day.min(i8::try_from(days_in_month(month)).unwrap_or(31));
    month.with().day(day).build().unwrap_or(month)
}

fn day_button<'a>(
    date: Date,
    in_month: bool,
    selected: bool,
    today: bool,
    dots: &[Color],
    ctx: &Ctx,
) -> Element<'a, Message> {
    let palette = ctx.palette;
    let color = if selected {
        palette.crust
    } else if today {
        palette.accent()
    } else if in_month {
        palette.fg()
    } else {
        palette.overlay0
    };
    let label = crate::theme::text(date.day().to_string())
        .size(ctx.body())
        .class(cosmic::theme::Text::Color(color))
        .align_x(Alignment::Center)
        .align_y(Alignment::Center);
    let content = widget::container(label)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Alignment::Center)
        .align_y(Alignment::Center);
    // Days with events carry a dot per calendar under the number, drawn over
    // the cell so a busy day's number sits exactly where an empty day's does.
    let content: Element<'a, Message> = match dots.is_empty() {
        true => content.into(),
        false => {
            let mut row = widget::Row::new().spacing(2.0);
            for &dot in dots {
                // On the accent fill of the selected day, calendar colours
                // would vanish into it; the label's colour does not.
                let dot = if selected { color } else { dot };
                row = row.push(
                    widget::space::horizontal()
                        .width(Length::Fixed(DOT_SIZE))
                        .height(Length::Fixed(DOT_SIZE))
                        .apply(widget::container)
                        .class(swatch(dot, DOT_SIZE / 2.0)),
                );
            }
            cosmic::iced::widget::stack![
                content,
                widget::container(row)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .padding([0.0, 0.0, 3.0, 0.0])
                    .align_x(Alignment::Center)
                    .align_y(Alignment::End),
            ]
            .into()
        }
    };
    let button = widget::button::custom(content)
        .padding(0)
        .width(Length::Fixed(DAY_SIZE))
        .height(Length::Fixed(DAY_SIZE))
        .class(crate::theme::cell(color, [DAY_RADIUS; 4]))
        .on_press(event_message(Event::Select(date)));

    let base = if selected {
        Some(palette.accent())
    } else if today {
        Some(palette.hover_over(palette.base))
    } else {
        None
    };
    crate::fill::fill(
        button,
        crate::fill::Fill {
            base,
            over: Some(palette.hover_over(base.unwrap_or(palette.base))),
            pressed: Some(palette.press_over(base.unwrap_or(palette.base))),
        },
        [DAY_RADIUS; 4],
    )
}

fn shift_month(date: Date, months: i64) -> Date {
    let first = date.with().day(1).build().unwrap_or(date);
    first
        .checked_add(jiff::Span::new().months(months))
        .unwrap_or(date)
}

fn event_message(event: Event) -> Message {
    Message::Module(ModuleEvent::Date(event))
}

fn spawn_calendar(date: Date) -> anyhow::Result<()> {
    let mut child = tokio::process::Command::new(CALENDAR_APP)
        .arg("--date")
        .arg(date.strftime("%Y-%m-%d").to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(false)
        .spawn()
        .map_err(|error| anyhow::anyhow!("{CALENDAR_APP}: {error}"))?;
    tokio::spawn(async move {
        if let Err(error) = child.wait().await {
            log::warn!("{CALENDAR_APP} wait failed: {error}");
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const ZONE: &str = "Europe/Berlin";

    fn noon(date: Date) -> jiff::Zoned {
        date.at(12, 0, 0, 0).in_tz(ZONE).unwrap()
    }

    fn state_at(date: Date) -> State {
        State::at(&noon(date))
    }

    /// A state wired to a worker channel, as after `Connected`.
    fn connected(state: &mut State) -> tokio::sync::watch::Receiver<Option<Want>> {
        let (requests, wants) = tokio::sync::watch::channel(None);
        drop(
            state.update(Event::Agenda(AgendaUpdate(Update::Connected(Arc::new(
                requests,
            ))))),
        );
        wants
    }

    fn entry(title: &str, start: i64, end: i64, all_day: bool) -> Entry {
        serde_json::from_value(serde_json::json!({
            "title": title, "start": start, "end": end, "all_day": all_day, "calendar": 0,
        }))
        .unwrap()
    }

    fn stamp(date: Date, hour: i8, minute: i8) -> i64 {
        date.at(hour, minute, 0, 0)
            .in_tz(ZONE)
            .unwrap()
            .timestamp()
            .as_second()
    }

    #[test]
    fn nothing_runs_while_shut_unless_the_chip_is_on() {
        let mut state = state_at(Date::new(2026, 11, 30).unwrap());
        assert!(state.want().is_none());

        state.set_next_event(true);
        let want = state.want().unwrap();
        assert_eq!(want.zone, ZONE);
        assert_eq!(
            want.ranges,
            [(
                Date::new(2026, 11, 30).unwrap(),
                Date::new(2026, 12, 2).unwrap()
            )]
        );
    }

    #[test]
    fn the_worker_is_asked_for_the_grid_once_per_month() {
        let mut state = state_at(Date::new(2026, 11, 30).unwrap());
        let mut wants = connected(&mut state);
        assert!(
            !wants.has_changed().unwrap(),
            "shut and chip off: no request"
        );

        state.set_open(true);
        let grid = wants.borrow_and_update().clone().unwrap();
        // November 2026 starts on a Sunday: six weeks from Oct 26 to Dec 6,
        // plus the day after the last cell for the footer.
        assert_eq!(
            grid.ranges,
            [(
                Date::new(2026, 10, 26).unwrap(),
                Date::new(2026, 12, 8).unwrap()
            )]
        );

        // Picking another day of the month is answered from the snapshot held.
        drop(state.update(Event::Select(Date::new(2026, 11, 12).unwrap())));
        assert!(!wants.has_changed().unwrap());

        drop(state.update(Event::NextMonth));
        let december = wants.borrow_and_update().clone().unwrap();
        assert_eq!(december.ranges[0].0, Date::new(2026, 11, 30).unwrap());

        // Closing with the chip off drops the worker and what it said.
        state.set_open(false);
        assert!(wants.has_changed().is_err(), "request channel released");
        assert!(state.agenda.is_none());
    }

    #[test]
    fn turning_the_chip_off_while_shut_releases_the_worker() {
        let mut state = state_at(Date::new(2026, 11, 30).unwrap());
        state.set_next_event(true);
        let wants = connected(&mut state);
        state.set_next_event(false);
        assert!(wants.has_changed().is_err(), "request channel released");
        assert!(state.agenda.is_none() && state.chip.is_none());
    }

    #[test]
    fn midnight_moves_the_chip_window() {
        let mut state = state_at(Date::new(2026, 11, 30).unwrap());
        state.set_next_event(true);
        let mut wants = connected(&mut state);
        wants.borrow_and_update();

        state.sync_today(&noon(Date::new(2026, 11, 30).unwrap()));
        assert!(!wants.has_changed().unwrap(), "same day, no request");
        state.sync_today(&noon(Date::new(2026, 12, 1).unwrap()));
        assert_eq!(
            wants.borrow_and_update().clone().unwrap().ranges,
            [(
                Date::new(2026, 12, 1).unwrap(),
                Date::new(2026, 12, 3).unwrap()
            )]
        );
    }

    #[test]
    fn the_chip_follows_the_clock_between_frames() {
        let day = Date::new(2026, 11, 30).unwrap();
        let mut state = state_at(day);
        state.set_next_event(true);
        drop(connected(&mut state));
        let snapshot: Snapshot = serde_json::from_value(serde_json::json!({
            "zone": ZONE,
            "ranges": [["2026-11-30", "2026-12-02"]],
            "calendars": [{"name": "Work"}],
            "events": [{
                "title": "standup", "start": stamp(day, 12, 40), "end": stamp(day, 12, 55),
                "all_day": false, "calendar": 0,
            }],
        }))
        .unwrap();
        drop(
            state.update(Event::Agenda(AgendaUpdate(Update::Snapshot(Arc::new(
                snapshot,
            ))))),
        );

        let at = |hour, minute| day.at(hour, minute, 0, 0).in_tz(ZONE).unwrap();
        state.sync_today(&at(11, 30));
        assert_eq!(state.chip, None, "more than an hour away");
        state.sync_today(&at(12, 26));
        assert_eq!(state.chip, Some(("standup".into(), "14m".into())));
        state.sync_today(&at(12, 50));
        assert_eq!(state.chip, Some(("standup".into(), "now".into())));
        state.sync_today(&at(12, 55));
        assert_eq!(state.chip, None, "over");

        state.set_next_event(false);
        state.sync_today(&at(12, 40));
        assert_eq!(state.chip, None, "the chip is opt-in");
    }

    #[test]
    fn agenda_times_read_like_the_day() {
        let zone = TimeZone::get(ZONE).unwrap();
        let day = Date::new(2026, 11, 30).unwrap();
        let next = day.tomorrow().unwrap();
        let timed = entry("standup", stamp(day, 12, 40), stamp(day, 12, 55), false);
        assert_eq!(
            times(&timed, day, &zone),
            ("12:40".into(), Some("15m".into()))
        );
        let overnight = entry("deploy", stamp(day, 23, 0), stamp(next, 1, 30), false);
        assert_eq!(
            times(&overnight, day, &zone),
            ("23:00".into(), Some("2h 30m".into()))
        );
        assert_eq!(
            times(&overnight, next, &zone),
            ("until".into(), Some("01:30".into()))
        );
        let offsite = entry(
            "offsite",
            stamp(day, 0, 0),
            stamp(day, 0, 0) + 3 * 86400,
            true,
        );
        assert_eq!(
            times(&offsite, next, &zone),
            ("all day".into(), Some("3d".into()))
        );
        let birthday = entry("birthday", stamp(day, 0, 0), stamp(next, 0, 0), true);
        assert_eq!(times(&birthday, day, &zone), ("all day".into(), None));
    }

    #[test]
    fn durations_and_countdowns_are_compact() {
        assert_eq!(duration(1), "1m");
        assert_eq!(duration(30 * 60), "30m");
        assert_eq!(duration(3600), "1h");
        assert_eq!(duration(5400), "1h 30m");
        assert_eq!(duration(25 * 3600), "25h");
        assert_eq!(duration(2 * 86400 + 60), "2d");
        assert_eq!(duration(2 * 86400 + 3 * 3600), "2d 3h");
        assert_eq!(countdown(Next::In(14)), "14m");
        assert_eq!(countdown(Next::In(60)), "1h");
        assert_eq!(countdown(Next::In(0)), "now");
        assert_eq!(countdown(Next::Ongoing), "now");
    }

    #[test]
    fn day_summary_names_the_first_timed_start() {
        let zone = TimeZone::get(ZONE).unwrap();
        let day = Date::new(2026, 12, 1).unwrap();
        let all_day = entry("holiday", stamp(day, 0, 0), stamp(day, 0, 0) + 86400, true);
        let planning = entry("planning", stamp(day, 10, 0), stamp(day, 11, 0), false);
        let reading = entry("reading", stamp(day, 14, 0), stamp(day, 15, 0), false);
        assert_eq!(
            day_summary("tomorrow", &[&all_day, &planning, &reading], day, &zone),
            "tomorrow: 3 events · first at 10:00"
        );
        assert_eq!(
            day_summary("tomorrow", &[&all_day], day, &zone),
            "tomorrow: 1 event"
        );
        assert_eq!(
            day_summary("tomorrow", &[], day, &zone),
            "tomorrow: no events"
        );
    }

    #[test]
    fn chip_titles_are_cut_with_an_ellipsis() {
        assert_eq!(elide("standup", 24), "standup");
        assert_eq!(elide("quarterly planning review", 12), "quarterly p…");
        assert_eq!(elide("日本語のイベント名です", 5), "日本語の…");
    }

    #[test]
    fn untouched_calendar_advances_to_current_weekday() {
        let tuesday = Date::new(2026, 8, 18).unwrap();
        let thursday = Date::new(2026, 8, 20).unwrap();
        let mut state = state_at(tuesday);

        state.sync_today(&noon(thursday));

        assert_eq!(state.calendar.selected, thursday);
        assert_eq!(state.calendar.visible, thursday);
        assert_eq!(state.calendar.visible.weekday(), Weekday::Thursday);
    }

    #[test]
    fn calendar_keeps_dates_chosen_by_the_user() {
        let mut state = state_at(Date::new(2026, 8, 18).unwrap());
        let selected = Date::new(2026, 7, 12).unwrap();
        drop(state.update(Event::PrevMonth));
        let visible = state.calendar.visible;
        drop(state.update(Event::Select(selected)));

        state.sync_today(&noon(Date::new(2026, 8, 20).unwrap()));

        assert_eq!(state.calendar.selected, selected);
        assert_eq!(state.calendar.visible.month(), visible.month());
        assert_eq!(state.calendar.visible.year(), visible.year());
    }

    #[test]
    fn selecting_a_date_stops_the_calendar_following_the_clock() {
        let tuesday = Date::new(2026, 8, 18).unwrap();
        let thursday = Date::new(2026, 8, 20).unwrap();
        let mut state = state_at(tuesday);
        drop(state.update(Event::Select(tuesday)));

        state.sync_today(&noon(thursday));

        assert_eq!(state.calendar.selected, tuesday);
        assert_eq!(state.calendar.visible, tuesday);
    }

    #[test]
    fn today_action_restores_clock_following() {
        let today = Date::new(2026, 8, 18).unwrap();
        let tomorrow = Date::new(2026, 8, 19).unwrap();
        let mut state = state_at(today);
        drop(state.update(Event::Select(Date::new(2026, 7, 12).unwrap())));
        drop(state.update(Event::PrevMonth));

        drop(state.update(Event::Today(today)));
        state.sync_today(&noon(tomorrow));

        assert_eq!(state.calendar.selected, tomorrow);
        assert_eq!(state.calendar.visible, tomorrow);
    }

    #[test]
    fn selecting_an_adjacent_month_date_navigates_to_it() {
        let mut state = state_at(Date::new(2026, 8, 18).unwrap());
        let september = Date::new(2026, 9, 1).unwrap();

        drop(state.update(Event::Select(september)));

        assert_eq!(state.calendar.selected, september);
        assert_eq!(state.calendar.visible, september);
    }

    #[test]
    fn month_navigation_preserves_or_clamps_the_day() {
        let mut state = state_at(Date::new(2026, 1, 31).unwrap());

        drop(state.update(Event::NextMonth));

        assert_eq!(state.calendar.selected, Date::new(2026, 2, 28).unwrap());
        assert_eq!(state.calendar.visible, Date::new(2026, 2, 28).unwrap());
    }

    #[test]
    fn month_grid_uses_only_the_rows_the_month_needs() {
        let (_, february) = month_grid(Date::new(2026, 2, 1).unwrap());
        let (_, march) = month_grid(Date::new(2026, 3, 1).unwrap());

        assert_eq!(february, 5);
        assert_eq!(march, 6);
    }

    #[test]
    fn numeric_date_is_day_month_year() {
        assert_eq!(numeric_date(Date::new(2026, 8, 7).unwrap()), "07-08-2026");
    }

    #[test]
    fn relative_dates_explain_the_selection() {
        let today = Date::new(2026, 8, 18).unwrap();

        assert_eq!(relative_date(today, today), "today");
        assert_eq!(
            relative_date(Date::new(2026, 8, 19).unwrap(), today),
            "tomorrow"
        );
        assert_eq!(
            relative_date(Date::new(2026, 8, 15).unwrap(), today),
            "3 days ago"
        );
    }
}
