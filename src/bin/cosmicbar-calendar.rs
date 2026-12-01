//! Evolution Data Server worker for the date module. No interpreter or GI
//! startup, and process isolation lets the bar stop even an unresponsive
//! native backend.
//!
//! The bar writes one JSON line whenever what it shows changes:
//! `{"zone": "Europe/Berlin", "ranges": [["2026-10-26", "2026-12-08"]]}`, each
//! range a half-open span of local days. The worker answers with every event
//! instance overlapping any range, and answers again after any calendar change
//! its views report: `{"zone", "ranges", "calendars": [{"name", "color"}],
//! "events": [{"title", "start", "end", "all_day", "location", "calendar"}]}`,
//! times as Unix seconds and `calendar` an index into `calendars`. An answer
//! identical to the previous one is not repeated. Failure is a final
//! `{"error": "..."}` line and a non-zero exit; end of input is a clean exit.
//!
//! Nothing here wakes on a timer: the bar owns the clock and sends a new range
//! when its day or time zone changes.
#![allow(unsafe_op_in_unsafe_fn)]

use jiff::{civil::Date, tz::TimeZone};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::{BTreeMap, HashSet},
    ffi::{CStr, CString, c_char, c_void},
    io::{self, BufRead, Write},
    ptr,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

#[allow(
    dead_code,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    unnecessary_transmutes,
    // Generated C bindings preserve C names, signatures and layout idioms.
    clippy::ptr_offset_with_cast,
    clippy::too_many_arguments,
    clippy::upper_case_acronyms,
    clippy::useless_transmute
)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/calendar.rs"));
}
use ffi::*;

/// The library loaded rather than linked. Linking would pin the worker to the
/// sonames of every library behind it - `libedataserver` and `libical-glib`
/// change theirs between distributions that all ship `libecal-2.0.so.3` - so
/// a binary built on one would not start on another. Every symbol is looked
/// up through this one handle, which reaches the GLib and libical libraries
/// it depends on, and all of them must resolve before anything is called.
const LIBRARY: &str = "libecal-2.0.so.3";

/// Evolution Data Server, loaded by `main` before anything else runs.
fn eds() -> &'static Eds {
    static EDS: std::sync::OnceLock<Eds> = std::sync::OnceLock::new();
    EDS.get_or_init(|| match unsafe { Eds::new(LIBRARY) } {
        Ok(eds) => eds,
        Err(error) => fail_with(&format!(
            "Calendar unavailable: install Evolution Data Server ({error})"
        )),
    })
}

/// What the bar is showing: the popup's month grid, the next-event chip's
/// window, or both. Dates are local to `zone`.
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
struct Want {
    zone: String,
    ranges: Vec<(Date, Date)>,
}

#[derive(Serialize)]
struct Event {
    title: String,
    start: i64,
    end: i64,
    all_day: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<String>,
    calendar: usize,
}

fn fail_with(message: &str) -> ! {
    let _ = writeln!(
        io::stdout().lock(),
        "{}",
        serde_json::json!({ "error": message })
    );
    std::process::exit(1)
}

fn fail() -> ! {
    fail_with("Calendar connection failed; check GNOME Calendar and Evolution Data Server")
}

// Every potentially blocking native call is bounded; no idle watchdog polling.
struct Deadline(mpsc::Sender<bool>);
impl Deadline {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(active) = rx.recv() {
                if active && rx.recv_timeout(Duration::from_secs(20)).is_err() {
                    fail();
                }
            }
        });
        Self(tx)
    }
    fn call<T>(&self, call: impl FnOnce() -> T) -> T {
        self.0.send(true).unwrap();
        let result = call();
        self.0.send(false).unwrap();
        result
    }
}

struct Object<T>(*mut T);
impl<T> Drop for Object<T> {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                eds().g_object_unref(self.0.cast());
            }
        }
    }
}

#[derive(Default)]
struct Changes {
    sources: Cell<bool>,
    events: Cell<bool>,
    failed: Cell<bool>,
}
unsafe extern "C" fn source_changed(_: *mut c_void, _: *mut c_void, data: *mut c_void) {
    (*(data as *const Changes)).sources.set(true);
}
unsafe extern "C" fn events_changed(_: *mut c_void, _: *mut c_void, data: *mut c_void) {
    (*(data as *const Changes)).events.set(true);
}
unsafe extern "C" fn completed(_: *mut c_void, error: *mut c_void, data: *mut c_void) {
    let changes = &*(data as *const Changes);
    if error.is_null() {
        // Start acknowledges before backend enumeration finishes. With initial
        // adds suppressed, reconcile once at the completion fence so changes
        // between our fast first query and subscription readiness cannot vanish.
        changes.events.set(true);
    } else {
        changes.failed.set(true);
    }
}
unsafe extern "C" fn backend_died(_: *mut c_void, data: *mut c_void) {
    (*(data as *const Changes)).failed.set(true);
}
unsafe extern "C" fn source_service_lost(
    _: *mut GDBusConnection,
    _: *const c_char,
    _: *mut c_void,
) {
    fail();
}
unsafe fn signal<T>(
    object: *mut T,
    name: &CStr,
    callback: unsafe extern "C" fn(),
    changes: &Changes,
) {
    eds().g_signal_connect_data(
        object.cast(),
        name.as_ptr(),
        Some(callback),
        (changes as *const Changes).cast_mut().cast(),
        None,
        0,
    );
}
unsafe fn check(error: *mut GError) {
    if !error.is_null() {
        eds().g_error_free(error);
        fail();
    }
}

/// Borrowed C string, copied; `None` for null or blank.
unsafe fn string(value: *const c_char) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let value = CStr::from_ptr(value).to_string_lossy();
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// How a calendar is labelled where its events are shown: the name and colour
/// GNOME Calendar gives it.
#[derive(Serialize, Clone, PartialEq, Eq)]
struct Look {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    color: Option<String>,
}
impl Look {
    unsafe fn of(source: *mut ESource) -> Self {
        let selectable = eds().e_source_get_extension(source, c"Calendar".as_ptr());
        Self {
            name: string(eds().e_source_get_display_name(source)).unwrap_or_default(),
            color: string(eds().e_source_selectable_get_color(selectable.cast())),
        }
    }
}

struct Calendar {
    view: Object<ECalClientView>,
    client: Object<ECalClient>,
    look: Look,
}
unsafe fn reconcile(
    registry: *mut ESourceRegistry,
    calendars: &mut BTreeMap<String, Calendar>,
    changes: &Changes,
    deadline: &Deadline,
) -> bool {
    let list = eds().e_source_registry_list_sources(registry, c"Calendar".as_ptr());
    let mut cursor = list;
    let mut selected = BTreeMap::new();
    while !cursor.is_null() {
        let source = Object((*cursor).data.cast::<ESource>());
        if eds().e_source_registry_check_enabled(registry, source.0) != 0
            && eds().e_source_selectable_get_selected(
                eds()
                    .e_source_get_extension(source.0, c"Calendar".as_ptr())
                    .cast(),
            ) != 0
        {
            selected.insert(
                CStr::from_ptr(eds().e_source_get_uid(source.0))
                    .to_string_lossy()
                    .into_owned(),
                source,
            );
        }
        cursor = (*cursor).next;
    }
    eds().g_list_free(list);
    let mut changed = calendars.keys().ne(selected.keys());
    // A renamed or recoloured calendar keeps its connection; only its label
    // changes, and that alone is worth a new answer.
    for (uid, calendar) in calendars.iter_mut() {
        if let Some(source) = selected.get(uid) {
            let look = Look::of(source.0);
            changed |= calendar.look != look;
            calendar.look = look;
        }
    }
    calendars.retain(|uid, calendar| {
        if selected.contains_key(uid) {
            true
        } else {
            deadline.call(|| {
                let mut error = ptr::null_mut();
                eds().e_cal_client_view_stop(calendar.view.0, &mut error);
                check(error);
            });
            false
        }
    });
    for (uid, source) in selected {
        if calendars.contains_key(&uid) {
            continue;
        }
        let calendar = deadline.call(|| {
            let mut error = ptr::null_mut();
            // EDS documents UINT_MAX (-1) as skipping remote-connect waits.
            let client = Object(
                eds()
                    .e_cal_client_connect_sync(
                        source.0,
                        ECalClientSourceType_E_CAL_CLIENT_SOURCE_TYPE_EVENTS,
                        u32::MAX,
                        ptr::null_mut(),
                        &mut error,
                    )
                    .cast::<ECalClient>(),
            );
            check(error);
            if client.0.is_null() {
                fail();
            }
            let mut view = ptr::null_mut();
            if eds().e_cal_client_get_view_sync(
                client.0,
                c"#t".as_ptr(),
                &mut view,
                ptr::null_mut(),
                &mut error,
            ) == 0
            {
                check(error);
                fail();
            }
            let view = Object(view);
            eds().e_cal_client_view_set_flags(view.0, 0, &mut error);
            check(error);
            let fields = GSList {
                data: c"UID".as_ptr().cast_mut().cast(),
                next: ptr::null_mut(),
            };
            eds().e_cal_client_view_set_fields_of_interest(view.0, &fields, &mut error);
            check(error);
            for name in [c"objects-added", c"objects-modified", c"objects-removed"] {
                signal(
                    view.0,
                    name,
                    std::mem::transmute::<
                        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void),
                        unsafe extern "C" fn(),
                    >(events_changed),
                    changes,
                );
            }
            signal(
                view.0,
                c"complete",
                std::mem::transmute::<
                    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void),
                    unsafe extern "C" fn(),
                >(completed),
                changes,
            );
            signal(
                client.0,
                c"backend-died",
                std::mem::transmute::<
                    unsafe extern "C" fn(*mut c_void, *mut c_void),
                    unsafe extern "C" fn(),
                >(backend_died),
                changes,
            );
            // `backend-error` is deliberately not watched: it reports a failed
            // operation (an offline CalDAV server, an expired token), not a
            // dead connection, and the backend keeps serving its cache. With
            // the chip on, treating it as fatal would restart the worker
            // every time a remote calendar is unreachable. `backend-died` is
            // the one that means the connection is gone.
            eds().e_cal_client_view_start(view.0, &mut error);
            check(error);
            Calendar {
                view,
                client,
                look: Look::of(source.0),
            }
        });
        calendars.insert(uid, calendar);
    }
    changed
}

/// Instances gathered for one answer. `calendar` and the range bounds are set
/// before each calendar's expansion; libecal calls `collect` once per instance.
struct Collection {
    start: i64,
    end: i64,
    zone: TimeZone,
    native_zone: *mut ICalTimezone,
    calendar: usize,
    /// An instance overlapping two of the requested ranges is expanded twice.
    seen: HashSet<(usize, String, i64)>,
    events: Vec<Event>,
}
impl Collection {
    /// `None` for a date no calendar should hold; that one instance is
    /// skipped rather than aborting the worker from inside a C callback.
    unsafe fn timestamp(&self, value: *mut ICalTime, all_day: bool) -> Option<i64> {
        if all_day {
            let date = Date::new(
                i16::try_from(eds().i_cal_time_get_year(value)).ok()?,
                i8::try_from(eds().i_cal_time_get_month(value)).ok()?,
                i8::try_from(eds().i_cal_time_get_day(value)).ok()?,
            )
            .ok()?;
            Some(
                date.to_zoned(self.zone.clone())
                    .ok()?
                    .timestamp()
                    .as_second(),
            )
        } else {
            // Borrowed cached timezone; releasing it invalidates other times.
            let zone = eds().i_cal_time_get_timezone(value);
            Some(eds().i_cal_time_as_timet_with_zone(
                value,
                if zone.is_null() {
                    self.native_zone
                } else {
                    zone
                },
            ))
        }
    }
}
unsafe extern "C" fn collect(
    component: *mut ICalComponent,
    first: *mut ICalTime,
    last: *mut ICalTime,
    data: *mut c_void,
    _: *mut GCancellable,
    _: *mut *mut GError,
) -> i32 {
    let output = &mut *data.cast::<Collection>();
    if eds().i_cal_component_get_status(component) == ICalPropertyStatus_I_CAL_STATUS_CANCELLED {
        return 1;
    }
    let dtstart = Object(eds().i_cal_component_get_dtstart(component));
    if dtstart.0.is_null() {
        return 1;
    }
    let all_day = eds().i_cal_time_is_date(dtstart.0) != 0;
    let (Some(first), Some(last)) = (
        output.timestamp(first, all_day),
        output.timestamp(last, all_day),
    ) else {
        return 1;
    };
    // Zero-length events (reminders, deadlines) count at their instant.
    if first >= output.end || (last <= output.start && !(first == last && first >= output.start)) {
        return 1;
    }
    let uid = string(eds().i_cal_component_get_uid(component)).unwrap_or_default();
    if !output.seen.insert((output.calendar, uid, first)) {
        return 1;
    }
    output.events.push(Event {
        title: string(eds().i_cal_component_get_summary(component))
            .unwrap_or_else(|| "Untitled event".to_owned()),
        start: first,
        end: last,
        all_day,
        location: string(eds().i_cal_component_get_location(component)),
        calendar: output.calendar,
    });
    1
}

/// Overlapping and touching ranges become one, so a month grid that already
/// contains today's window costs one query per calendar, not two.
fn merge(ranges: &[(Date, Date)]) -> Vec<(Date, Date)> {
    let mut ranges: Vec<_> = ranges
        .iter()
        .copied()
        .filter(|(start, end)| start < end)
        .collect();
    ranges.sort_unstable();
    let mut merged: Vec<(Date, Date)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Answer `want`, unless the answer is the one last sent.
unsafe fn refresh(
    calendars: &BTreeMap<String, Calendar>,
    deadline: &Deadline,
    want: &Want,
    previous: &mut String,
) {
    let Ok(zone) = TimeZone::get(&want.zone) else {
        fail_with("Unknown time zone");
    };
    let tzid = CString::new(want.zone.as_str()).unwrap_or_else(|_| fail());
    let native_zone = eds().i_cal_timezone_get_builtin_timezone(tzid.as_ptr());
    if native_zone.is_null() {
        fail_with("Unknown time zone");
    }
    let mut output = Collection {
        start: 0,
        end: 0,
        zone: zone.clone(),
        native_zone,
        calendar: 0,
        seen: HashSet::new(),
        events: Vec::new(),
    };
    let stamp = |date: Date| {
        date.to_zoned(zone.clone())
            .unwrap_or_else(|_| fail())
            .timestamp()
            .as_second()
    };
    let utc = |stamp| {
        jiff::Timestamp::from_second(stamp)
            .unwrap()
            .strftime("%Y%m%dT%H%M%SZ")
            .to_string()
    };
    let ranges = merge(&want.ranges);
    for (index, calendar) in calendars.values().enumerate() {
        output.calendar = index;
        for &(first, last) in &ranges {
            let (start, end) = (stamp(first), stamp(last));
            output.start = start;
            output.end = end;
            // A day of slack each side: all-day events are floating dates that
            // the server places in UTC, not in the user's zone.
            let expression = CString::new(format!(
                "(occur-in-time-range? (make-time \"{}\") (make-time \"{}\"))",
                utc(start - 86400),
                utc(end + 86400)
            ))
            .unwrap();
            deadline.call(|| {
                eds().e_cal_client_set_default_timezone(calendar.client.0, native_zone);
                let mut components = ptr::null_mut();
                let mut error = ptr::null_mut();
                if eds().e_cal_client_get_object_list_sync(
                    calendar.client.0,
                    expression.as_ptr(),
                    &mut components,
                    ptr::null_mut(),
                    &mut error,
                ) == 0
                {
                    check(error);
                    fail();
                }
                let any = !components.is_null();
                eds().g_slist_free_full(components, Some(eds().g_object_unref));
                if any {
                    eds().e_cal_client_generate_instances_sync(
                        calendar.client.0,
                        start - 86400,
                        end + 86400,
                        ptr::null_mut(),
                        Some(collect),
                        (&mut output as *mut Collection).cast(),
                    );
                }
            });
        }
    }
    output
        .events
        .sort_by(|a, b| (a.start, a.end, &a.title).cmp(&(b.start, b.end, &b.title)));
    #[derive(Serialize)]
    struct Reply<'a> {
        #[serde(flatten)]
        want: &'a Want,
        calendars: Vec<&'a Look>,
        events: &'a [Event],
    }
    let reply = serde_json::to_string(&Reply {
        want,
        calendars: calendars.values().map(|calendar| &calendar.look).collect(),
        events: &output.events,
    })
    .unwrap();
    if reply == *previous {
        return;
    }
    let mut stdout = io::stdout().lock();
    // The bar closed the pipe: it no longer wants an answer.
    if writeln!(stdout, "{reply}")
        .and_then(|()| stdout.flush())
        .is_err()
    {
        std::process::exit(0);
    }
    *previous = reply;
}

/// Read wants on their own thread, keeping only the latest, and wake the GLib
/// loop for each. End of input means the bar is gone.
fn read_wants() -> Arc<Mutex<Option<Want>>> {
    let latest = Arc::new(Mutex::new(None));
    let shared = Arc::clone(&latest);
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Ok(want) = serde_json::from_str::<Want>(&line) else {
                fail_with("Calendar worker received an invalid request");
            };
            *shared.lock().unwrap() = Some(want);
            // SAFETY: waking the default context is thread-safe by contract.
            unsafe { eds().g_main_context_wakeup(ptr::null_mut()) };
        }
        std::process::exit(0);
    });
    latest
}

fn main() {
    if std::env::args_os().len() > 1 {
        eprintln!("Usage: cosmicbar-calendar < requests (see the source for the protocol)");
        std::process::exit(2);
    }
    eds();
    let wants = read_wants();
    // All FFI objects and callbacks stay on this process's GLib main thread.
    unsafe {
        let deadline = Deadline::new();
        let changes = Changes::default();
        let registry = deadline.call(|| {
            let mut error = ptr::null_mut();
            let registry = Object(eds().e_source_registry_new_sync(ptr::null_mut(), &mut error));
            check(error);
            if registry.0.is_null() {
                fail();
            }
            registry
        });
        let bus = deadline.call(|| {
            let mut error = ptr::null_mut();
            let bus = Object(eds().g_bus_get_sync(
                GBusType_G_BUS_TYPE_SESSION,
                ptr::null_mut(),
                &mut error,
            ));
            check(error);
            if bus.0.is_null() {
                fail();
            }
            bus
        });
        eds().g_bus_watch_name_on_connection(
            bus.0,
            c"org.gnome.evolution.dataserver.Sources5".as_ptr(),
            0,
            None,
            Some(source_service_lost),
            ptr::null_mut(),
            None,
        );
        for name in [
            c"source-added",
            c"source-changed",
            c"source-removed",
            c"source-enabled",
            c"source-disabled",
        ] {
            signal(
                registry.0,
                name,
                std::mem::transmute::<
                    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void),
                    unsafe extern "C" fn(),
                >(source_changed),
                &changes,
            );
        }
        // Connecting overlaps with the bar sending its first request. Answers
        // do not wait for initial view completion: the first read renders at
        // once, and the completion fence reconciles anything it missed.
        let mut calendars = BTreeMap::new();
        reconcile(registry.0, &mut calendars, &changes, &deadline);
        let mut want: Option<Want> = None;
        let mut previous = String::new();
        loop {
            // Blocks until a view or the registry signals, or a request wakes it.
            eds().g_main_context_iteration(ptr::null_mut(), 1);
            while eds().g_main_context_iteration(ptr::null_mut(), 0) != 0 {}
            if changes.failed.replace(false) {
                fail();
            }
            let mut dirty = changes.events.replace(false);
            if changes.sources.replace(false) {
                dirty |= reconcile(registry.0, &mut calendars, &changes, &deadline);
            }
            if let Some(next) = wants.lock().unwrap().take()
                && want.as_ref() != Some(&next)
            {
                want = Some(next);
                dirty = true;
            }
            if dirty && let Some(want) = &want {
                refresh(&calendars, &deadline, want, &mut previous);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_merge_when_they_touch_or_overlap() {
        let day = |d| jiff::civil::date(2026, 11, d);
        assert_eq!(
            merge(&[
                (day(26), day(30)),
                (day(1), day(3)),
                (day(28), day(29)),
                (day(3), day(5))
            ]),
            [(day(1), day(5)), (day(26), day(30))]
        );
        // Empty and inverted ranges ask for nothing.
        assert!(merge(&[(day(5), day(5)), (day(6), day(2))]).is_empty());
    }

    #[test]
    fn wants_round_trip_as_the_bar_writes_them() {
        let want: Want = serde_json::from_str(
            r#"{"zone":"Europe/Berlin","ranges":[["2026-11-30","2026-12-02"]]}"#,
        )
        .unwrap();
        assert_eq!(want.zone, "Europe/Berlin");
        assert_eq!(
            want.ranges,
            [(
                jiff::civil::date(2026, 11, 30),
                jiff::civil::date(2026, 12, 2)
            )]
        );
    }
}
