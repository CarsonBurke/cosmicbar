//! Read GNOME Calendar's selected Evolution Data Server calendars.
//!
//! A native Rust worker, `cosmicbar-calendar`, keeps calendar views alive and
//! answers with every event in the day ranges it is asked for; libecal expands
//! recurrences, including detached exceptions and calendar timezones. The bar
//! asks for the popup's month grid while it is open, and for nothing once it
//! closes. Selecting a day inside the grid is answered from
//! the snapshot already held, so a click costs no query. Dropping the stream
//! kills the worker, including any blocked native call.

use std::{
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use cosmic::iced::Color;
use cosmic::iced::futures::{SinkExt, Stream, channel::mpsc::Sender};
use jiff::{ToSpan, civil::Date, tz::TimeZone};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::watch,
};

/// Backoff between worker restarts.
const RETRY_SECS: [u64; 8] = [1, 2, 5, 10, 30, 60, 120, 300];

/// Longest running event the agenda still tags as "now".
pub(super) const LONG_SECS: i64 = 12 * 60 * 60;

/// How close an event has to be before it counts as next.
pub(super) const SOON_SECS: i64 = 60 * 60;

/// The day ranges the bar is showing, half-open and local to `zone`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Want {
    pub zone: String,
    pub ranges: Vec<(Date, Date)>,
}

impl Want {
    pub fn covers(&self, day: Date) -> bool {
        self.ranges
            .iter()
            .any(|&(start, end)| start <= day && day < end)
    }
}

/// Where the state sends a new [`Want`]; the worker always gets the latest one.
pub(super) type Requests = Arc<watch::Sender<Option<Want>>>;

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Entry {
    pub title: String,
    /// Unix seconds. An all-day event spans local midnights.
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
    #[serde(default)]
    pub location: Option<String>,
    /// Index into [`Snapshot::calendars`].
    pub calendar: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Calendar {
    pub name: String,
    #[serde(default, deserialize_with = "color")]
    pub color: Option<Color>,
}

/// GNOME Calendar stores `#rrggbb`. Anything else falls back to the accent
/// rather than failing the whole answer.
fn color<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Color>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.and_then(|value| parse_color(&value)))
}

fn parse_color(value: &str) -> Option<Color> {
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let channel = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).ok();
    Some(Color::from_rgb8(channel(0)?, channel(2)?, channel(4)?))
}

/// One answer from the worker: every event overlapping `want`.
#[derive(Debug, Deserialize)]
pub(super) struct Snapshot {
    #[serde(flatten)]
    pub want: Want,
    pub calendars: Vec<Calendar>,
    pub events: Vec<Entry>,
}

/// The next event, as the agenda badge says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Next {
    /// Starts in this many minutes, rounded up; zero at its start.
    In(i64),
    /// Already started and not yet over.
    Ongoing,
}

/// Local midnight to midnight, in Unix seconds.
fn bounds(day: Date, zone: &TimeZone) -> Option<(i64, i64)> {
    let start = day.to_zoned(zone.clone()).ok()?.timestamp().as_second();
    let end = day
        .tomorrow()
        .ok()?
        .to_zoned(zone.clone())
        .ok()?
        .timestamp()
        .as_second();
    Some((start, end))
}

impl Entry {
    /// Whether any of the event falls in `[start, end)`. A zero-length event
    /// (a reminder, a deadline) belongs to the day its instant is in.
    fn overlaps(&self, start: i64, end: i64) -> bool {
        self.start < end && (self.end > start || (self.start == self.end && self.start >= start))
    }
}

impl Snapshot {
    pub fn color(&self, calendar: usize) -> Option<Color> {
        self.calendars
            .get(calendar)
            .and_then(|calendar| calendar.color)
    }

    pub fn calendar_name(&self, calendar: usize) -> Option<&str> {
        self.calendars
            .get(calendar)
            .map(|calendar| calendar.name.as_str())
            .filter(|name| !name.is_empty())
    }

    /// The events overlapping `day`, in the snapshot's order.
    fn overlapping(&self, day: Date, zone: &TimeZone) -> impl Iterator<Item = &Entry> {
        let bounds = bounds(day, zone);
        self.events.iter().filter(move |event| {
            bounds.is_some_and(|(start, end)| event.overlaps(start, end))
        })
    }

    /// Whether anything happens on `day`: [`Snapshot::on`] without collecting
    /// or sorting the list.
    pub fn any_on(&self, day: Date, zone: &TimeZone) -> bool {
        self.overlapping(day, zone).next().is_some()
    }

    /// The day's events in agenda order: all-day first, then by start, end and
    /// title, so the list reads top to bottom like the day does.
    pub fn on(&self, day: Date, zone: &TimeZone) -> Vec<&Entry> {
        let mut events: Vec<_> = self.overlapping(day, zone).collect();
        events.sort_by(|a, b| {
            (!a.all_day, a.start, a.end, &a.title).cmp(&(!b.all_day, b.start, b.end, &b.title))
        });
        events
    }

    /// For each of `days` days from `first`, the calendars with events on it,
    /// in order of first appearance and at most `limit` of them: the dots
    /// under each day of the month grid.
    pub fn busy(&self, first: Date, days: usize, limit: usize, zone: &TimeZone) -> Vec<Vec<usize>> {
        let mut busy = vec![Vec::new(); days];
        let mut day = first;
        for calendars in &mut busy {
            if let Some((start, end)) = bounds(day, zone) {
                for event in self
                    .events
                    .iter()
                    .filter(|event| event.overlaps(start, end))
                {
                    if calendars.len() < limit && !calendars.contains(&event.calendar) {
                        calendars.push(event.calendar);
                    }
                }
            }
            day = day.checked_add(1.day()).unwrap_or(day);
        }
        busy
    }

    /// The event worth a glance at `now`: the soonest timed event starting
    /// within the hour, or failing that the one most recently started that
    /// is still running. All-day events, and running events longer than
    /// [`LONG_SECS`] (a conference, a "working hours" block), are the day's
    /// backdrop, not its next thing: they would hold the badge all day.
    pub fn next(&self, now: i64) -> Option<(&Entry, Next)> {
        let timed = || self.events.iter().filter(|event| !event.all_day);
        if let Some(event) = timed()
            .filter(|event| event.start >= now && event.start - now <= SOON_SECS)
            .min_by_key(|event| event.start)
        {
            let minutes = (event.start - now + 59).div_euclid(60);
            return Some((event, Next::In(minutes)));
        }
        timed()
            .filter(|event| {
                event.start < now && now < event.end && event.end - event.start <= LONG_SECS
            })
            .max_by_key(|event| event.start)
            .map(|event| (event, Next::Ongoing))
    }
}

/// What the worker stream tells the date module.
#[derive(Clone)]
pub(super) enum Update {
    /// A new worker stream is up; send wants here.
    Connected(Requests),
    Snapshot(Arc<Snapshot>),
    Failed(String),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Reply {
    Error { error: String },
    Snapshot(Snapshot),
}

/// Run the worker for as long as the stream is held, restarting it with
/// backoff when it fails. The want channel outlives any one worker, so a
/// restarted worker is asked for what the bar shows now, not what it showed
/// when the last one started.
pub(super) fn watch() -> impl Stream<Item = Update> {
    cosmic::iced::stream::channel(1, async move |mut sender| {
        let (requests, mut wants) = watch::channel(None);
        if sender
            .send(Update::Connected(Arc::new(requests)))
            .await
            .is_err()
        {
            return;
        }
        let mut attempt = 0usize;
        loop {
            let started = Instant::now();
            let Err(error) = session(&mut wants, &mut sender).await else {
                return;
            };
            if sender.send(Update::Failed(error)).await.is_err() {
                return;
            }
            if started.elapsed() >= Duration::from_secs(60) {
                attempt = 0;
            }
            let delay = RETRY_SECS[attempt.min(RETRY_SECS.len() - 1)];
            attempt = attempt.saturating_add(1);
            // A broken backend is retried ever more rarely while the popup
            // stays on one month, but at once when the month changes: the
            // new grid is worth another try.
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(delay)) => {}
                changed = wants.changed() => if changed.is_err() { return },
            }
        }
    })
}

/// One worker process. `Ok` means the bar stopped listening.
async fn session(
    wants: &mut watch::Receiver<Option<Want>>,
    sender: &mut Sender<Update>,
) -> Result<(), String> {
    let helper = std::env::current_exe()
        .map_err(|_| "Could not locate the calendar worker".to_owned())?
        .with_file_name("cosmicbar-calendar");
    let mut command = tokio::process::Command::new(helper);
    let mut child = crate::session::die_with_bar(&mut command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Native diagnostics may contain event contents or account credentials.
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| {
            "Calendar unavailable: install cosmicbar-calendar and Evolution Data Server".to_owned()
        })?;
    let mut stdin = child.stdin.take().expect("piped calendar helper stdin");
    let stdout = child.stdout.take().expect("piped calendar helper stdout");
    let mut lines = BufReader::new(stdout).lines();
    // Whatever the bar wants right now, including a want sent while the
    // previous worker was failing.
    wants.mark_changed();
    loop {
        // Idle views have no heartbeat. The helper bounds individual native
        // operations and view initialization, not all calendars' combined
        // startup: several healthy sources can legitimately take longer.
        tokio::select! {
            changed = wants.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                let want = wants.borrow_and_update().clone();
                if let Some(want) = want {
                    let mut line = serde_json::to_vec(&want).expect("serializable want");
                    line.push(b'\n');
                    stdin
                        .write_all(&line)
                        .await
                        .map_err(|_| "Calendar connection ended; reconnecting to Evolution Data Server".to_owned())?;
                }
            }
            line = lines.next_line() => {
                let line = line
                    .map_err(|_| "Could not read the calendar helper response".to_owned())?
                    .ok_or_else(|| {
                        "Calendar connection ended; reconnecting to Evolution Data Server".to_owned()
                    })?;
                let reply: Reply = serde_json::from_str(&line)
                    .map_err(|_| "Calendar helper returned an invalid response".to_owned())?;
                let snapshot = match reply {
                    Reply::Snapshot(snapshot) => snapshot,
                    Reply::Error { error } => return Err(error),
                };
                if sender.send(Update::Snapshot(Arc::new(snapshot))).await.is_err() {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone() -> TimeZone {
        TimeZone::get("Europe/Berlin").unwrap()
    }

    fn at(day: Date, hour: i8, minute: i8) -> i64 {
        day.at(hour, minute, 0, 0)
            .to_zoned(zone())
            .unwrap()
            .timestamp()
            .as_second()
    }

    fn entry(title: &str, start: i64, end: i64, all_day: bool, calendar: usize) -> Entry {
        Entry {
            title: title.to_owned(),
            start,
            end,
            all_day,
            location: None,
            calendar,
        }
    }

    fn snapshot(events: Vec<Entry>) -> Snapshot {
        Snapshot {
            want: Want {
                zone: "Europe/Berlin".to_owned(),
                ranges: Vec::new(),
            },
            calendars: Vec::new(),
            events,
        }
    }

    const DAY: Date = jiff::civil::date(2026, 11, 30);

    #[test]
    fn parses_worker_answers_and_errors() {
        let line = r##"{"zone":"Europe/Berlin","ranges":[["2026-11-30","2026-12-02"]],"calendars":[{"name":"Work","color":"#62a0ea"},{"name":"Odd","color":"rgb(1,2,3)"}],"events":[{"title":"Standup","start":1,"end":2,"all_day":false,"location":"Room 3","calendar":0}]}"##;
        let Reply::Snapshot(snapshot) = serde_json::from_str(line).unwrap() else {
            panic!("expected a snapshot");
        };
        assert!(snapshot.want.covers(jiff::civil::date(2026, 12, 1)));
        assert!(!snapshot.want.covers(jiff::civil::date(2026, 12, 2)));
        assert_eq!(snapshot.color(0), Some(Color::from_rgb8(0x62, 0xa0, 0xea)));
        assert_eq!(snapshot.color(1), None);
        assert_eq!(snapshot.events[0].location.as_deref(), Some("Room 3"));

        let Reply::Error { error } = serde_json::from_str(r#"{"error":"down"}"#).unwrap() else {
            panic!("expected an error");
        };
        assert_eq!(error, "down");
    }

    #[test]
    fn day_lists_all_day_first_then_by_start() {
        let midnight = at(DAY, 0, 0);
        let next_midnight = at(DAY.tomorrow().unwrap(), 0, 0);
        let snapshot = snapshot(vec![
            entry("late", at(DAY, 15, 0), at(DAY, 16, 0), false, 0),
            entry("early", at(DAY, 9, 0), at(DAY, 9, 30), false, 0),
            entry("birthday", midnight, next_midnight, true, 0),
            entry("yesterday", at(DAY, 0, 0) - 7200, midnight, false, 0),
            entry("overnight", at(DAY, 0, 0) - 3600, at(DAY, 1, 0), false, 0),
            entry("deadline", midnight, midnight, false, 0),
            entry("tomorrow", next_midnight, next_midnight + 3600, false, 0),
        ]);
        let titles: Vec<_> = snapshot
            .on(DAY, &zone())
            .iter()
            .map(|event| event.title.as_str())
            .collect();
        assert_eq!(
            titles,
            ["birthday", "overnight", "deadline", "early", "late"]
        );
    }

    #[test]
    fn busy_days_list_distinct_calendars_up_to_the_limit() {
        let first = jiff::civil::date(2026, 11, 29);
        let snapshot = snapshot(vec![
            entry("a", at(DAY, 9, 0), at(DAY, 10, 0), false, 2),
            entry("b", at(DAY, 11, 0), at(DAY, 12, 0), false, 2),
            entry("c", at(DAY, 13, 0), at(DAY, 14, 0), false, 0),
            entry("d", at(DAY, 15, 0), at(DAY, 16, 0), false, 1),
            entry("e", at(DAY, 17, 0), at(DAY, 18, 0), false, 3),
            // Three days, all-day: Dec 1 to Dec 3 inclusive.
            entry(
                "offsite",
                at(jiff::civil::date(2026, 12, 1), 0, 0),
                at(jiff::civil::date(2026, 12, 4), 0, 0),
                true,
                4,
            ),
        ]);
        let busy = snapshot.busy(first, 6, 3, &zone());
        assert_eq!(busy[0], Vec::<usize>::new());
        assert_eq!(busy[1], [2, 0, 1]);
        assert_eq!(busy[2], [4]);
        assert_eq!(busy[4], [4]);
        assert!(busy[5].is_empty());
    }

    #[test]
    fn next_prefers_an_imminent_start_over_a_running_event() {
        let now = at(DAY, 12, 26);
        let snapshot = snapshot(vec![
            entry("all day", at(DAY, 0, 0), at(DAY, 0, 0) + 86400, true, 0),
            entry("running", at(DAY, 12, 0), at(DAY, 13, 0), false, 0),
            entry("standup", at(DAY, 12, 40), at(DAY, 12, 55), false, 0),
            entry("later", at(DAY, 12, 50), at(DAY, 13, 0), false, 0),
        ]);
        let (event, next) = snapshot.next(now).unwrap();
        assert_eq!((event.title.as_str(), next), ("standup", Next::In(14)));
        // A start that is not on a minute boundary rounds up, never to "now".
        let (_, next) = snapshot.next(now - 30).unwrap();
        assert_eq!(next, Next::In(15));
        let (event, next) = snapshot.next(at(DAY, 12, 40)).unwrap();
        assert_eq!((event.title.as_str(), next), ("standup", Next::In(0)));
    }

    #[test]
    fn next_falls_back_to_the_running_event_and_ignores_far_ones() {
        let snapshot = snapshot(vec![
            entry("long", at(DAY, 9, 0), at(DAY, 17, 0), false, 0),
            entry("review", at(DAY, 10, 0), at(DAY, 11, 0), false, 0),
            entry("evening", at(DAY, 19, 0), at(DAY, 20, 0), false, 0),
        ]);
        let (event, next) = snapshot.next(at(DAY, 10, 30)).unwrap();
        assert_eq!((event.title.as_str(), next), ("review", Next::Ongoing));
        assert!(snapshot.next(at(DAY, 17, 30)).is_none());
        let (event, next) = snapshot.next(at(DAY, 18, 0)).unwrap();
        assert_eq!((event.title.as_str(), next), ("evening", Next::In(60)));
        assert!(snapshot.next(at(DAY, 17, 59)).is_none());
    }

    #[test]
    fn a_running_multi_day_event_does_not_hold_the_badge() {
        let snapshot = snapshot(vec![
            entry(
                "conference",
                at(DAY, 9, 0),
                at(DAY, 9, 0) + 3 * 86400,
                false,
                0,
            ),
            entry("talk", at(DAY, 14, 0), at(DAY, 15, 0), false, 0),
        ]);
        assert!(snapshot.next(at(DAY, 11, 0)).is_none());
        let (event, next) = snapshot.next(at(DAY, 13, 30)).unwrap();
        assert_eq!((event.title.as_str(), next), ("talk", Next::In(30)));
    }
}
