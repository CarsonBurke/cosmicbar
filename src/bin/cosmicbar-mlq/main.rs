//! Push-driven ML queue extension. See docs/extensions.md for the stdio protocol.
//!
//! A subscription reads daemon snapshots, a separate worker serializes mutations,
//! and stdin never waits for either. Only the main thread owns drawing state and
//! stdout, so an older frame cannot race a newer one onto the bar.
//!
//! It asks for protocol 3: cancel is a button the bar confirms inline, so a
//! press that reaches this program is already a decision, and a run with a time
//! limit draws a line under the cell that the bar advances by itself. Against
//! a bar that answers 2 it leaves the line out. Per-job cpu and VRAM come
//! from [`usage`], which runs only while the popup is open with a job running.

mod usage;

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc::{self, UnboundedSender as Sender};
use tokio::time::timeout;

// Match mlqueue's protocol version and reject oversized prefixes before allocating.
const PROTOCOL_VERSION: u32 = 8;
const MAX_FRAME_BYTES: usize = 1 << 20;
const RECONNECT_BACKOFF: [u64; 5] = [1, 2, 5, 10, 30];
const STABLE_SESSION: Duration = Duration::from_secs(60);
const ICON: &str = "\u{f1049}";
/// nf-md-close, nf-md-refresh, nf-md-play: a row's quiet verbs.
const ICON_CANCEL: &str = "\u{f0156}";
const ICON_RETRY: &str = "\u{f0450}";
const ICON_RELEASE: &str = "\u{f040a}";
const NAME_LIMIT: usize = 26;
/// A job's name in the popup. Longer than the cell's: the popup has the room,
/// and two sweeps differing only in their last token are why the name exists.
const ROW_NAME_LIMIT: usize = 44;
/// Another job's name inside a detail line (`after sweep-lr1e4`), which also
/// has to fit the job's own priority and id on one line.
const REF_NAME_LIMIT: usize = 28;
const REASON_LIMIT: usize = 48;
const MIN_TICK_MS: i64 = 50;
/// A second press of the same button sooner than this is the other half of a
/// double click, not a second request.
const REPEAT_WINDOW: Duration = Duration::from_millis(400);
/// Finished jobs the popup keeps, newest first, and how far back it looks.
const RECENT: usize = 3;
const RECENT_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;
/// Past this share of its time limit, a run's meter warns.
const LIMIT_WARNING: f64 = 0.8;

fn socket_path() -> PathBuf {
    let nonempty_env = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(runtime) = nonempty_env("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime).join("mlqueue/mlqd.sock");
    }
    let state = nonempty_env("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(nonempty_env("HOME").unwrap_or_else(|| "~".into())).join(".local/state")
        });
    state.join("mlqueue/runtime/mlqd.sock")
}

fn request_id() -> String {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    format!(
        "cosmicbar-mlq-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    )
}

async fn write_frame(socket: &mut UnixStream, body: &Value) -> Result<()> {
    let body = serde_json::to_vec(body)?;
    socket
        .write_all(&u32::try_from(body.len())?.to_be_bytes())
        .await?;
    socket.write_all(&body).await?;
    Ok(())
}

async fn read_exactly(socket: &mut UnixStream, bytes: &mut [u8], timed: bool) -> Result<bool> {
    let mut read = 0;
    while read < bytes.len() {
        let operation = socket.read(&mut bytes[read..]);
        let result = if timed {
            self::timeout(Duration::from_secs(5), operation).await?
        } else {
            operation.await
        };
        match result {
            Ok(0) if read == 0 => return Ok(false),
            Ok(0) => bail!("connection closed mid-frame"),
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

async fn read_frame(socket: &mut UnixStream, timed: bool) -> Result<Option<Value>> {
    let mut header = [0; 4];
    // Distinguish a clean close between frames from a truncated prefix/body.
    if !read_exactly(socket, &mut header, timed).await? {
        return Ok(None);
    }
    let length = u32::from_be_bytes(header) as usize;
    if length > MAX_FRAME_BYTES {
        bail!("frame of {length} bytes: stream desync");
    }
    let mut body = vec![0; length];
    if !read_exactly(socket, &mut body, timed).await? {
        bail!("connection closed mid-frame");
    }
    let response: Value = serde_json::from_slice(&body)?;
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        bail!(
            "{}: {}",
            error["code"].as_str().unwrap_or("None"),
            error["message"].as_str().unwrap_or("None")
        );
    }
    Ok(Some(response))
}

async fn request(op: Value, idempotency_key: String) -> Result<()> {
    let wait = Duration::from_secs(5);
    let mut socket = timeout(wait, UnixStream::connect(socket_path())).await??;
    timeout(
        wait,
        write_frame(
            &mut socket,
            &json!({
                "protocol_version": PROTOCOL_VERSION,
                "request_id": request_id(),
                "idempotency_key": idempotency_key,
                "op": op,
            }),
        ),
    )
    .await??;
    if read_frame(&mut socket, true).await?.is_none() {
        bail!("mlqd closed the connection without replying");
    }
    Ok(())
}

/// The daemon operation a popup button stands for, and its idempotency key:
/// `pause`, `unpause`, or a verb on one job, `cancel:12`.
fn operation(action: &str) -> Result<(Value, String)> {
    let (verb, job) = match action.split_once(':') {
        Some((verb, job)) => (verb, Some(job.trim().parse::<i64>()?)),
        None => (action, None),
    };
    let op = match (verb, job) {
        ("pause" | "unpause", None) => json!({"type": verb}),
        ("cancel", Some(job)) => json!({"type": "cancel", "job": job, "force": false}),
        ("retry" | "release", Some(job)) => json!({"type": verb, "job": job}),
        _ => bail!("unknown action `{action}`"),
    };
    let key = match job {
        Some(job) => format!("cosmicbar-mlq-{verb}-{job}-{}", request_id()),
        None => format!("cosmicbar-mlq-{verb}-{}", request_id()),
    };
    Ok((op, key))
}

async fn act(action: &str) -> Result<()> {
    let (op, key) = operation(action)?;
    request(op, key).await
}

fn elide(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        None => text.to_owned(),
        Some(_) => text.chars().take(limit - 1).chain(['…']).collect(),
    }
}

fn duration(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("{minutes}m"),
        // A time limit is set in whole hours more often than not.
        (hours, 0) => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h{minutes:02}m"),
    }
}

/// Bytes in the bar's own units: `12.7G`, and `640M` under a gibibyte.
fn size(bytes: u64) -> String {
    const GIB: f64 = (1u64 << 30) as f64;
    let gib = bytes as f64 / GIB;
    match gib < 1.0 {
        true => format!("{}M", bytes >> 20),
        false => format!("{gib:.1}G"),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// A job's time limit, when it has one.
fn time_limit(job: &Value) -> Option<i64> {
    millis(&job["timeLimitMs"]).filter(|limit| *limit > 0)
}

/// Whether most of a run's time limit is spent.
fn near_limit(elapsed: i64, limit: i64) -> bool {
    elapsed as f64 / limit as f64 >= LIMIT_WARNING
}

/// A run's meter turns peach once it is [`near_limit`].
fn limit_color(elapsed: i64, limit: i64) -> &'static str {
    match near_limit(elapsed, limit) {
        true => "peach",
        false => "green",
    }
}

/// Epoch milliseconds, which mlqd sends as integers but JSON allows as floats.
fn millis(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|value| value as i64))
}

/// `14:02` today, `Mon 14:02` before: when a job finished, which does not
/// need a clock ticking the way `12m ago` would.
fn clock(ms: i64, now: i64) -> String {
    let zone = jiff::tz::TimeZone::system();
    let (Ok(at), Ok(today)) = (
        jiff::Timestamp::from_millisecond(ms),
        jiff::Timestamp::from_millisecond(now),
    ) else {
        return String::new();
    };
    let (at, today) = (at.to_zoned(zone.clone()), today.to_zoned(zone));
    match at.date() == today.date() {
        true => at.strftime("%H:%M").to_string(),
        false => at.strftime("%a %H:%M").to_string(),
    }
}

fn jobs(status: &Value) -> impl Iterator<Item = &Value> {
    status["jobs"].as_array().into_iter().flatten()
}

fn live(status: &Value) -> impl Iterator<Item = &Value> {
    jobs(status).filter(|job| job["finishedAt"].is_null())
}

fn running(status: &Value) -> impl Iterator<Item = &Value> {
    live(status).filter(|job| job["state"] == "running")
}

fn job_id(job: &Value) -> i64 {
    job["id"].as_i64().unwrap_or(-1)
}

fn name(job: &Value) -> &str {
    job["name"].as_str().unwrap_or("?")
}

fn priority(job: &Value) -> i64 {
    job["priority"].as_i64().unwrap_or(0)
}

/// Where a job stands in the popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Standing {
    /// The scheduler is holding a slot open for it.
    Next,
    /// Ready, and waiting its turn.
    Ready,
    /// Waiting on another job first.
    After,
    Held,
}

/// What a queued job is waiting for, said the way a person would, from mlqd's
/// `eligibility` code (`waiting_for_higher_priority: job 9190 (pri 10)`).
/// Jobs are named rather than numbered: the other job is in the same list.
struct Wait {
    text: String,
    standing: Standing,
}

fn wait(job: &Value, names: &HashMap<i64, &str>) -> Wait {
    let eligibility = job["eligibility"]
        .as_str()
        .filter(|code| !code.is_empty())
        .or_else(|| job["state"].as_str())
        .unwrap_or("");
    let (code, detail) = eligibility.split_once(": ").unwrap_or((eligibility, ""));
    // `job 12 (pri 10)` names its job first; `jobs [3, 4]` lists them all.
    let ids: Vec<i64> = detail
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|digits| digits.parse().ok())
        .collect();
    let named = |id: &i64| {
        names
            .get(id)
            .map_or_else(|| format!("#{id}"), |name| elide(name, REF_NAME_LIMIT))
    };
    let other = ids
        .first()
        .map(named)
        .unwrap_or_else(|| "another job".into());
    let (text, standing) = match code {
        "protected_drain" => ("next · when a slot frees".into(), Standing::Next),
        "supersedes_lower_priority" => (format!("next · ahead of {other}"), Standing::Next),
        // Behind the job above it in the list, which says so itself: naming
        // it again on every row under it is the whole list repeating one fact.
        "waiting_for_slot" | "waiting_for_higher_priority" => ("queued".into(), Standing::Ready),
        "backfill_window_open" | "backfill_eligible" => {
            (format!("may fit in before {other}"), Standing::Ready)
        }
        "waiting_for_retry_delay" => ("retrying shortly".into(), Standing::Ready),
        "paused" => ("paused".into(), Standing::Ready),
        "admission_blocked" => ("admission blocked".into(), Standing::Ready),
        "behind_backfill_cutoff" | "backfill_bypass_consumed" => {
            (format!("after {other}"), Standing::After)
        }
        "waiting_for_dependencies" => {
            let text = match ids.as_slice() {
                [] => "after its dependencies".into(),
                [one] => format!("after {}", named(one)),
                [one, rest @ ..] => format!("after {} +{}", named(one), rest.len()),
            };
            (text, Standing::After)
        }
        "held" => ("held".into(), Standing::Held),
        // A code this build does not know yet is still better read than hidden.
        other => (other.replace('_', " "), Standing::Ready),
    };
    Wait { text, standing }
}

/// A finished job's `stateReason`, shortened to what the state does not say.
fn outcome(reason: &str) -> Option<String> {
    if let Some(code) = reason.strip_prefix("command exited with code ") {
        return Some(elide(&format!("exit {code}"), REASON_LIMIT));
    }
    if let Some(signal) = reason.strip_prefix("command terminated by signal ") {
        return Some(elide(&format!("signal {signal}"), REASON_LIMIT));
    }
    if let Some(limit) = reason
        .strip_prefix("time limit of ")
        .and_then(|rest| rest.strip_suffix(" ms exceeded"))
        .and_then(|ms| ms.parse().ok())
    {
        return Some(format!("timed out at {}", duration(limit)));
    }
    match reason {
        "" | "cancelled by request" => None,
        "cancelled before start" => Some("before start".into()),
        "cancelled before launch" => Some("before launch".into()),
        reason => Some(elide(reason, REASON_LIMIT)),
    }
}

/// A popup row in the extension protocol's shape. The detail line stays muted
/// whatever it says, so the names are what the eye runs down.
fn row(title: String, detail: String, progress: Option<Value>, action: Option<Value>) -> Value {
    let mut row = json!({
        "lines": [
            {"text": title},
            {"text": detail, "color": "muted", "small": true},
        ],
    });
    if let Some(progress) = progress {
        row["progress"] = progress;
    }
    if let Some(action) = action {
        row["action"] = action;
    }
    json!({"row": row})
}

#[derive(Default)]
struct Extension {
    status: Option<Value>,
    connected: bool,
    error: Option<String>,
    popup_open: bool,
    started: HashMap<i64, i64>,
    /// The last button sent to the daemon, and when: a double-click on a
    /// release or retry must not send it twice and report the second's error.
    pressed: Option<(String, Instant)>,
    /// What each running job is using, while the popup is open.
    usage: HashMap<i64, usage::Usage>,
    /// The protocol the bar answered the hello with; 2 until it has, because
    /// frames go out before the answer arrives and must not be refused.
    protocol: Option<u32>,
    last: String,
}

impl Extension {
    fn elapsed_ms(&self, job: &Value, now: i64) -> i64 {
        now.saturating_sub(*self.started.get(&job_id(job)).unwrap_or(&now))
            .max(0)
    }

    fn note_starts(&mut self, status: &Value) {
        let now = now_ms();
        let mut ids = HashSet::new();
        for job in running(status) {
            let id = job_id(job);
            ids.insert(id);
            // updatedAt changes on unrelated mutations too; read it only once
            // per run, otherwise changing priority resets the displayed clock.
            self.started
                .entry(id)
                .or_insert_with(|| millis(&job["updatedAt"]).unwrap_or(now).min(now));
        }
        self.started.retain(|id, _| ids.contains(id));
    }

    /// A popup button. Cancel arrives here already confirmed by the bar; what
    /// is left to catch is the second click of a double click on a verb with
    /// no confirmation, such as release or retry.
    fn press(&mut self, action: String) -> Option<String> {
        if self
            .pressed
            .as_ref()
            .is_some_and(|(last, at)| *last == action && at.elapsed() < REPEAT_WINDOW)
        {
            return None;
        }
        self.pressed = Some((action.clone(), Instant::now()));
        Some(action)
    }

    /// A job's cancel: a quiet glyph down the list, which the bar turns into
    /// the shared inline confirmation on its first press. A training run is one
    /// misclick from gone, so the question says what the press would cost.
    fn cancel(&self, job: &Value, now: i64) -> Value {
        let id = format!("cancel:{}", job_id(job));
        if job["cancelRequested"].as_bool().unwrap_or(false) {
            return json!({"id": id, "glyph": ICON_CANCEL, "enabled": false});
        }
        let (detail, verb) = match job["state"].as_str() {
            Some("running" | "starting") => (
                format!("Stops the run {} in.", duration(self.elapsed_ms(job, now))),
                "cancel run",
            ),
            Some("needs_attention") => (
                "mlqd lost contact with it; the command may still be running.".to_owned(),
                "cancel job",
            ),
            _ => ("Takes it out of the queue.".to_owned(), "cancel job"),
        };
        json!({
            "id": id,
            "glyph": ICON_CANCEL,
            "confirm": {
                "title": format!("Cancel {}?", elide(name(job), REF_NAME_LIMIT)),
                "detail": detail,
                "verb": verb,
            },
        })
    }

    fn cell(&self, status: &Value, now: i64) -> Value {
        let mut active = 0;
        let (mut lost, mut pending, mut held) = (0, 0, 0);
        let mut headline = None;
        for job in live(status) {
            match job["state"].as_str() {
                Some("running" | "starting") => {
                    active += 1;
                    // Keep the first job on a tie, as the original extension did.
                    if headline
                        .is_none_or(|old| self.elapsed_ms(job, now) > self.elapsed_ms(old, now))
                    {
                        headline = Some(job);
                    }
                }
                Some("needs_attention") => lost += 1,
                Some("held") => held += 1,
                _ => pending += 1,
            }
        }
        let paused = status["paused"].as_bool().unwrap_or(false);
        if let Some(job) = headline {
            let mut text = elide(name(job), NAME_LIMIT);
            // Everything else running or queued behind it; held and lost jobs
            // are not coming, so they stay out of the count.
            let others = active - 1 + pending;
            if others > 0 {
                text.push_str(&format!(" +{others}"));
            }
            text.push_str(&format!(" · {}", duration(self.elapsed_ms(job, now))));
            let mut cell = json!({"glyph": ICON, "text": text, "color": if self.connected { "green" } else { "muted" }});
            if let Some(progress) = self.cell_progress(job, now) {
                cell["progress"] = progress;
            }
            cell
        } else if lost > 0 {
            // The same words as the popup's header, loudest first: a lost run
            // wants `mlq recover`, a held one only waits to be released.
            json!({"glyph": ICON, "text": format!("{lost} lost"), "color": "peach"})
        } else if pending > 0 {
            json!({
                "glyph": ICON,
                "text": format!("{pending} {}", if paused { "paused" } else { "queued" }),
                "color": if paused { "peach" } else { "yellow" },
            })
        } else if held > 0 {
            json!({"glyph": ICON, "text": format!("{held} held"), "color": "muted"})
        } else {
            Value::Null
        }
    }

    /// The headline run against its time limit, as a span the bar advances on
    /// its own clock: no frame is needed for the line to move. It is the
    /// bar's accent until the run nears its limit, then peach; the green of a
    /// healthy run is already the cell's text.
    fn cell_progress(&self, job: &Value, now: i64) -> Option<Value> {
        if self.protocol.unwrap_or(2) < 3 || job["state"].as_str() == Some("starting") {
            return None;
        }
        let limit = time_limit(job)?;
        let elapsed = self.elapsed_ms(job, now);
        let start = now - elapsed;
        let mut progress = json!({"start": start, "end": start.saturating_add(limit)});
        if near_limit(elapsed, limit) {
            progress["color"] = json!("peach");
        }
        Some(progress)
    }

    /// What the queue is doing, and the verb for all of it.
    ///
    /// Held jobs are counted apart from queued ones: a held job starts only
    /// when someone releases it, so it is not part of what is coming.
    fn header(&self, status: &Value, [lost, running, queued, held]: [usize; 4]) -> Value {
        let paused = status["paused"].as_bool().unwrap_or(false);
        let title: Vec<String> = [
            // Short enough that all four counts still fit the title's one line.
            (lost, "lost"),
            (running, "running"),
            (queued, "queued"),
            (held, "held"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, word)| format!("{count} {word}"))
        .collect();
        let title = match title.is_empty() {
            true => "queue empty".to_owned(),
            false => title.join(" · "),
        };
        let leases = status["activeLeases"].as_u64().unwrap_or(0);
        let (state, color) = if !self.connected {
            ("reconnecting to mlqd".to_owned(), "peach")
        } else if paused {
            ("paused · nothing new starts".to_owned(), "peach")
        } else if status["admissionBlocked"].as_bool().unwrap_or(false) {
            ("admission blocked".to_owned(), "peach")
        } else {
            let slots = match status.get("effectiveLimit").and_then(Value::as_u64) {
                Some(limit) => format!("{leases} of {limit} slots busy"),
                None if leases == 0 => "all slots free".to_owned(),
                None => format!("{leases} slots busy"),
            };
            // What the queue holds of the GPUs, once the sampler has looked.
            let vram: u64 = self.usage.values().filter_map(|usage| usage.vram).sum();
            let slots = match vram {
                0 => slots,
                vram => format!("{slots} · jobs hold {} vram", size(vram)),
            };
            (slots, "muted")
        };
        let (action, label) = match paused {
            true => ("unpause", "resume"),
            false => ("pause", "pause"),
        };
        json!({
            "lines": [
                {"text": title},
                {"text": state, "color": color, "small": true},
            ],
            "action": {"id": action, "label": label},
        })
    }

    fn running_row(&self, job: &Value, now: i64) -> Value {
        let elapsed = self.elapsed_ms(job, now);
        let limit = time_limit(job);
        let mut detail = match (job["state"].as_str(), limit) {
            (Some("starting"), _) => "starting".to_owned(),
            (_, Some(limit)) => format!("{} of {}", duration(elapsed), duration(limit)),
            (_, None) => duration(elapsed),
        };
        if priority(job) != 0 {
            detail.push_str(&format!(" · priority {}", priority(job)));
        }
        if job["cancelRequested"].as_bool().unwrap_or(false) {
            detail.push_str(" · cancelling");
        }
        detail.push_str(&format!(" · #{}", job_id(job)));
        if let Some(usage) = self.usage.get(&job_id(job)) {
            if let Some(vram) = usage.vram {
                detail.push_str(&format!(" · {} vram", size(vram)));
            }
            if let Some(cpu) = usage.cpu {
                detail.push_str(&format!(" · {cpu:.0}% cpu"));
            }
        }
        let progress = limit.map(|limit| {
            json!({
                "value": (elapsed as f64 / limit as f64).min(1.0),
                "color": limit_color(elapsed, limit),
            })
        });
        row(
            elide(name(job), ROW_NAME_LIMIT),
            detail,
            progress,
            Some(self.cancel(job, now)),
        )
    }

    fn waiting_row(&self, job: &Value, wait: &Wait, now: i64) -> Value {
        let mut detail = Vec::new();
        if job["cancelRequested"].as_bool().unwrap_or(false) {
            // What it was waiting for stopped mattering when it was cancelled.
            detail.push("cancelling".to_owned());
        } else {
            // Under the `held` label the word would repeat on every row.
            if wait.standing != Standing::Held {
                detail.push(wait.text.clone());
            }
            if priority(job) != 0 {
                detail.push(format!("priority {}", priority(job)));
            }
        }
        detail.push(format!("#{}", job_id(job)));
        let action = match wait.standing {
            Standing::Held => {
                json!({"id": format!("release:{}", job_id(job)), "glyph": ICON_RELEASE})
            }
            _ => self.cancel(job, now),
        };
        row(
            elide(name(job), ROW_NAME_LIMIT),
            detail.join(" · "),
            None,
            Some(action),
        )
    }

    fn recent_row(job: &Value, now: i64) -> Value {
        let state = job["state"].as_str().unwrap_or("?");
        let word = match state {
            "succeeded" => "done",
            other => other,
        };
        let mut detail = vec![word.to_owned()];
        detail.extend(job["stateReason"].as_str().and_then(outcome));
        detail.extend(millis(&job["finishedAt"]).map(|at| clock(at, now)));
        detail.push(format!("#{}", job_id(job)));
        let retry = matches!(state, "failed" | "lost")
            .then(|| json!({"id": format!("retry:{}", job_id(job)), "glyph": ICON_RETRY}));
        row(
            elide(name(job), ROW_NAME_LIMIT),
            detail.join(" · "),
            None,
            retry,
        )
    }

    fn frame(&self) -> Value {
        let Some(status) = &self.status else {
            // A machine without mlqd should look like a machine with no queue.
            return json!({"cell": null, "popup": []});
        };
        let now = now_ms();
        let names: HashMap<i64, &str> = jobs(status).map(|job| (job_id(job), name(job))).collect();

        let mut attention = Vec::new();
        let mut active = Vec::new();
        let mut waiting = Vec::new();
        let mut finished = Vec::new();
        for job in jobs(status) {
            if let Some(at) = millis(&job["finishedAt"]) {
                if now - at <= RECENT_WINDOW_MS {
                    finished.push((at, job));
                }
                continue;
            }
            match job["state"].as_str() {
                Some("running" | "starting") => active.push(job),
                Some("needs_attention") => attention.push(job),
                _ => waiting.push((wait(job, &names), job)),
            }
        }
        // Longest-running first, the job the cell is already naming.
        active.sort_by_key(|job| std::cmp::Reverse(self.elapsed_ms(job, now)));
        // The order the scheduler will take them in, as far as the snapshot
        // says: the job it is draining for, then by priority and readiness,
        // then what waits on others. Held jobs sort last and get a section
        // of their own: nothing but a release will start them.
        waiting.sort_by_key(|(wait, job)| {
            (
                wait.standing,
                std::cmp::Reverse(priority(job)),
                job["readySequence"].as_i64().unwrap_or(i64::MAX),
                job_id(job),
            )
        });
        let queued = waiting.partition_point(|(wait, _)| wait.standing != Standing::Held);
        let (upcoming, held) = waiting.split_at(queued);
        finished.sort_by_key(|(at, _)| std::cmp::Reverse(*at));

        let mut popup = Vec::new();
        if let Some(error) = &self.error {
            popup.push(json!({"text": {"text": error, "color": "red", "small": true}}));
        }
        if !attention.is_empty() {
            // mlqd calls this `needs_attention`, which says neither what went
            // wrong nor what to do: it lost the run's supervisor, cannot tell
            // whether the command is still alive, and keeps its slot taken
            // until `mlq recover` settles it.
            popup.push(json!({"section": "lost contact"}));
            for job in &attention {
                let mut item = row(
                    elide(name(job), ROW_NAME_LIMIT),
                    format!("may still be running · mlq recover · #{}", job_id(job)),
                    None,
                    Some(self.cancel(job, now)),
                );
                // The one detail line that is a problem rather than a status.
                item["row"]["lines"][1]["color"] = json!("peach");
                popup.push(item);
            }
        }
        if !active.is_empty() {
            popup.push(json!({"section": "running"}));
            popup.extend(active.iter().map(|job| self.running_row(job, now)));
        }
        for (label, group) in [("up next", upcoming), ("held", held)] {
            if !group.is_empty() {
                popup.push(json!({"section": label}));
                popup.extend(
                    group
                        .iter()
                        .map(|(wait, job)| self.waiting_row(job, wait, now)),
                );
            }
        }
        if !finished.is_empty() {
            popup.push(json!({"section": "recent"}));
            popup.extend(
                finished
                    .iter()
                    .take(RECENT)
                    .map(|(_, job)| Self::recent_row(job, now)),
            );
        }

        json!({
            "cell": self.cell(status, now),
            "header": self.header(
                status,
                [attention.len(), active.len(), upcoming.len(), held.len()],
            ),
            "popup": popup,
        })
    }

    fn emit(&mut self, stdout: &mut impl Write) -> io::Result<()> {
        // `last` is empty only before the first frame.
        if self.last.is_empty() {
            // Before any frame: the bar reads this program's cancel
            // confirmations only once it has said so. Its answer, read by
            // `commands`, says whether the cell's progress line may be sent.
            stdout.write_all(b"{\"hello\":{\"protocol\":3}}\n")?;
        }
        let frame = self.frame().to_string();
        if frame != self.last {
            stdout.write_all(frame.as_bytes())?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
            self.last = frame;
        }
        Ok(())
    }

    /// When the next frame is due on its own: an elapsed time about to change
    /// its last digit, or a run whose meter is about to turn peach.
    fn cadence(&self) -> Option<Duration> {
        self.status.as_ref().and_then(|status| {
            let now = now_ms();
            let until_change = |elapsed: i64| {
                let step = if elapsed < 60_000 { 1000 } else { 60_000 };
                step - elapsed % step
            };
            // The meters on screen: every run's with the popup open, else only
            // the line under the cell, which names the longest run.
            let until_warning = |job: &Value| {
                let limit = time_limit(job)?;
                let warning = (limit as f64 * LIMIT_WARNING).ceil() as i64;
                Some(warning - self.elapsed_ms(job, now)).filter(|wait| *wait > 0)
            };
            let elapsed = running(status).map(|job| self.elapsed_ms(job, now));
            let wait = if self.popup_open {
                let digits = elapsed.map(until_change).min()?;
                running(status)
                    .filter_map(until_warning)
                    .fold(digits, i64::min)
            } else {
                // The cell keeps the first of equals; so does `min_by_key`.
                let headline = running(status)
                    .min_by_key(|job| std::cmp::Reverse(self.elapsed_ms(job, now)))?;
                let digits = until_change(self.elapsed_ms(headline, now));
                match self.protocol.unwrap_or(2) >= 3 {
                    true => until_warning(headline).map_or(digits, |wait| wait.min(digits)),
                    false => digits,
                }
            };
            Some(Duration::from_millis(wait.max(MIN_TICK_MS) as u64))
        })
    }

    /// Whether per-job usage is worth sampling: someone is looking at the
    /// running rows it would be drawn on.
    fn wants_usage(&self) -> bool {
        self.popup_open
            && self
                .status
                .as_ref()
                .is_some_and(|status| running(status).next().is_some())
    }
}

enum Event {
    /// The bar's answer to the hello: the protocol it reads.
    Hello(u32),
    Status(Value),
    Disconnected,
    Popup(bool),
    Press(String),
    ActionResult(Option<String>),
    Usage(HashMap<i64, usage::Usage>),
}

async fn subscription(events: Sender<Event>) {
    let mut attempt = 0usize;
    loop {
        let started = Instant::now();
        let session = async {
            let mut socket = UnixStream::connect(socket_path()).await?;
            write_frame(
                &mut socket,
                &json!({
                    "protocol_version": PROTOCOL_VERSION,
                    "request_id": request_id(),
                    "op": {"type": "subscribe"},
                }),
            )
            .await?;
            while let Some(mut response) = read_frame(&mut socket, false).await? {
                if response["reply"]["type"] == "status" {
                    events.send(Event::Status(response["reply"].take()))?;
                }
            }
            Ok::<(), anyhow::Error>(())
        };
        if let Err(error) = session.await {
            eprintln!("mlqd subscription ended: {error}");
        }
        if events.send(Event::Disconnected).is_err() {
            return;
        }
        if started.elapsed() >= STABLE_SESSION {
            attempt = 0;
        }
        tokio::time::sleep(Duration::from_secs(
            RECONNECT_BACKOFF[attempt.min(RECONNECT_BACKOFF.len() - 1)],
        ))
        .await;
        attempt = attempt.saturating_add(1);
    }
}

/// What one line from the bar says.
fn command(message: &Value) -> impl Iterator<Item = Event> {
    let hello = message["hello"]["protocol"]
        .as_u64()
        .map(|protocol| Event::Hello(u32::try_from(protocol).unwrap_or(u32::MAX)));
    let popup = message["popup"].as_bool().map(Event::Popup);
    let press = message["action"]
        .as_str()
        .map(|action| Event::Press(action.to_owned()));
    hello.into_iter().chain(popup).chain(press)
}

fn commands(events: Sender<Event>) {
    for line in io::stdin().lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(error) => {
                eprintln!("reading command from the bar: {error}");
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(error) => {
                eprintln!("bad command from the bar: {error}");
                continue;
            }
        };
        for event in command(&message) {
            if events.send(event).is_err() {
                return;
            }
        }
    }
    // EOF must stop even a blocked socket read, slow mutation, or stdout write.
    std::process::exit(0);
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let (events, mut inbox) = mpsc::unbounded_channel();
    let (actions, mut action_inbox) = mpsc::unbounded_channel::<String>();
    let action_events = events.clone();
    tokio::spawn(async move {
        while let Some(action) = action_inbox.recv().await {
            let error = act(&action).await.err().map(|error| error.to_string());
            if action_events.send(Event::ActionResult(error)).is_err() {
                return;
            }
        }
    });
    let input_events = events.clone();
    thread::spawn(move || commands(input_events));
    let (sampling, want) = std::sync::mpsc::channel();
    let usage_events = events.clone();
    thread::spawn(move || usage::run(want, |usage| usage_events.send(Event::Usage(usage)).is_ok()));
    tokio::spawn(subscription(events));

    let mut stdout = io::stdout().lock();
    let mut extension = Extension::default();
    let mut sampled = false;
    loop {
        let wanted = extension.wants_usage();
        if wanted != sampled {
            sampled = wanted;
            // The sampler outlives the loop; a send can only fail at exit.
            let _ = sampling.send(wanted);
            if !wanted {
                // Last time's reading is not what a job uses now.
                extension.usage.clear();
            }
        }
        if let Err(error) = extension.emit(&mut stdout) {
            return if error.kind() == io::ErrorKind::BrokenPipe {
                Ok(())
            } else {
                Err(error.into())
            };
        }
        let event = match extension.cadence() {
            Some(wait) => match timeout(wait, inbox.recv()).await {
                Ok(Some(event)) => event,
                Ok(None) => return Ok(()),
                Err(_) => continue,
            },
            None => match inbox.recv().await {
                Some(event) => event,
                None => return Ok(()),
            },
        };
        match event {
            Event::Status(status) => {
                extension.note_starts(&status);
                extension.status = Some(status);
                extension.connected = true;
                extension.error = None;
            }
            Event::Hello(protocol) => extension.protocol = Some(protocol),
            Event::Disconnected => extension.connected = false,
            Event::Popup(open) => extension.popup_open = open,
            Event::Usage(usage) => {
                // A sample already in flight when the popup closed is stale.
                if extension.wants_usage() {
                    extension.usage = usage;
                }
            }
            Event::Press(action) => {
                if let Some(action) = extension.press(action) {
                    // The worker outlives the loop; a closed inbox means exit.
                    let _ = actions.send(action);
                }
            }
            Event::ActionResult(error) => extension.error = error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting_for(eligibility: &str) -> Wait {
        let names = HashMap::from([(9190, "gate"), (9191, "ppo")]);
        wait(
            &json!({"state": "queued", "eligibility": eligibility}),
            &names,
        )
    }

    #[test]
    fn eligibility_reads_as_words_naming_the_other_job() {
        let cases = [
            (
                "protected_drain",
                "next · when a slot frees",
                Standing::Next,
            ),
            (
                "supersedes_lower_priority: job 9191 (pri 0)",
                "next · ahead of ppo",
                Standing::Next,
            ),
            (
                "waiting_for_higher_priority: job 9190 (pri 10)",
                "queued",
                Standing::Ready,
            ),
            (
                "backfill_window_open: job 9190",
                "may fit in before gate",
                Standing::Ready,
            ),
            (
                "behind_backfill_cutoff: job 9190",
                "after gate",
                Standing::After,
            ),
            (
                "waiting_for_dependencies: jobs [9190]",
                "after gate",
                Standing::After,
            ),
            (
                "waiting_for_dependencies: jobs [9191, 9190, 7]",
                "after ppo +2",
                Standing::After,
            ),
            (
                "waiting_for_dependencies: jobs [7]",
                "after #7",
                Standing::After,
            ),
            ("held", "held", Standing::Held),
            ("some_future_code", "some future code", Standing::Ready),
        ];
        for (eligibility, text, standing) in cases {
            let wait = waiting_for(eligibility);
            assert_eq!(
                (wait.text.as_str(), wait.standing),
                (text, standing),
                "{eligibility}"
            );
        }
    }

    #[test]
    fn a_missing_eligibility_falls_back_to_the_state() {
        let wait = wait(&json!({"state": "held"}), &HashMap::new());
        assert_eq!(wait.standing, Standing::Held);
    }

    #[test]
    fn actions_become_daemon_operations() {
        let (op, key) = operation("cancel:12").unwrap();
        assert_eq!(op, json!({"type": "cancel", "job": 12, "force": false}));
        assert!(key.starts_with("cosmicbar-mlq-cancel-12-"), "{key}");
        assert_eq!(
            operation("retry:3").unwrap().0,
            json!({"type": "retry", "job": 3})
        );
        assert_eq!(
            operation("release:4").unwrap().0,
            json!({"type": "release", "job": 4})
        );
        assert_eq!(operation("unpause").unwrap().0, json!({"type": "unpause"}));
        for bad in ["pause:1", "cancel", "cancel:x", "drop:1"] {
            assert!(operation(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_cancel_asks_the_bar_to_confirm_and_says_what_it_costs() {
        let now = now_ms();
        let mut extension = Extension::default();
        extension.started.insert(5, now - 6 * 60_000);
        let running = json!({"id": 5, "name": "sweep", "state": "running"});
        let cancel = extension.cancel(&running, now);
        assert_eq!(cancel["id"], "cancel:5");
        assert_eq!(cancel["confirm"]["title"], "Cancel sweep?");
        assert_eq!(cancel["confirm"]["detail"], "Stops the run 6m in.");
        assert_eq!(cancel["confirm"]["verb"], "cancel run");
        let queued = json!({"id": 6, "name": "next", "state": "queued"});
        assert_eq!(
            extension.cancel(&queued, now)["confirm"]["verb"],
            "cancel job"
        );
        // A cancel already requested is spoken for, and asks nothing.
        let cancelling = json!({"id": 5, "state": "running", "cancelRequested": true});
        let spoken = extension.cancel(&cancelling, now);
        assert_eq!(spoken["enabled"], false);
        assert!(spoken.get("confirm").is_none());
        // What the bar sends back is already confirmed: it goes straight out.
        assert_eq!(
            extension.press("cancel:5".into()).as_deref(),
            Some("cancel:5")
        );
    }

    #[test]
    fn a_double_click_sends_a_verb_once() {
        let mut extension = Extension::default();
        assert_eq!(
            extension.press("release:5".into()).as_deref(),
            Some("release:5")
        );
        assert_eq!(extension.press("release:5".into()), None);
        // Another job's button is a different decision, not a repeat.
        assert_eq!(
            extension.press("release:6".into()).as_deref(),
            Some("release:6")
        );
        extension.pressed = Instant::now()
            .checked_sub(REPEAT_WINDOW)
            .map(|at| ("release:6".into(), at));
        assert_eq!(
            extension.press("release:6".into()).as_deref(),
            Some("release:6")
        );
    }

    #[test]
    fn an_idle_cell_uses_the_headers_words() {
        let cell = |jobs: Value| {
            Extension::default().cell(&json!({"jobs": jobs}), now_ms())["text"]
                .as_str()
                .map(str::to_owned)
        };
        let held = json!({"id": 1, "state": "held"});
        let queued = json!({"id": 2, "state": "queued"});
        let lost = json!({"id": 3, "state": "needs_attention"});
        assert_eq!(cell(json!([held])).as_deref(), Some("1 held"));
        assert_eq!(cell(json!([held, queued])).as_deref(), Some("1 queued"));
        assert_eq!(cell(json!([held, queued, lost])).as_deref(), Some("1 lost"));
        assert_eq!(cell(json!([])), None);
    }

    #[test]
    fn a_busy_cell_counts_the_rest_of_the_queue() {
        let cell = |jobs: Value| {
            let text = Extension::default().cell(&json!({"jobs": jobs}), now_ms())["text"]
                .as_str()
                .map(str::to_owned);
            text.map(|text| text.split(" · ").next().unwrap().to_owned())
        };
        let running = |id| json!({"id": id, "name": "ppo", "state": "running"});
        let queued = json!({"id": 3, "state": "queued"});
        let held = json!({"id": 4, "state": "held"});
        let lost = json!({"id": 5, "state": "needs_attention"});
        assert_eq!(cell(json!([running(1)])).as_deref(), Some("ppo"));
        assert_eq!(cell(json!([running(1), queued])).as_deref(), Some("ppo +1"));
        assert_eq!(
            cell(json!([running(1), running(2), queued, held, lost])).as_deref(),
            Some("ppo +2")
        );
    }

    #[test]
    fn reasons_keep_what_the_state_does_not_say() {
        assert_eq!(
            outcome("command exited with code 137").as_deref(),
            Some("exit 137")
        );
        assert_eq!(outcome("cancelled by request"), None);
        assert_eq!(
            outcome("cancelled before start").as_deref(),
            Some("before start")
        );
        assert_eq!(outcome(""), None);
        assert_eq!(
            outcome("cancelled before launch").as_deref(),
            Some("before launch")
        );
        assert_eq!(
            outcome("command terminated by signal 9").as_deref(),
            Some("signal 9")
        );
        assert_eq!(
            outcome("time limit of 3600000 ms exceeded").as_deref(),
            Some("timed out at 1h")
        );
        assert_eq!(
            outcome("command exited with code 2 (result file missing)").as_deref(),
            Some("exit 2 (result file missing)")
        );
    }

    #[test]
    fn durations_drop_empty_minutes() {
        assert_eq!(duration(42_000), "42s");
        assert_eq!(duration(25 * 60_000), "25m");
        assert_eq!(duration(60 * 60_000), "1h");
        assert_eq!(duration(65 * 60_000), "1h05m");
    }

    #[test]
    fn the_popup_groups_jobs_in_scheduling_order() {
        let now = now_ms();
        let status = json!({
            "activeLeases": 1,
            "effectiveLimit": 2,
            "jobs": [
                {"id": 1, "name": "done", "state": "succeeded", "finishedAt": now - 1000},
                {"id": 2, "name": "ancient", "state": "failed", "finishedAt": now - RECENT_WINDOW_MS - 1},
                {"id": 3, "name": "parked", "state": "held", "eligibility": "held", "priority": 2},
                {"id": 4, "name": "low", "state": "queued", "eligibility": "waiting_for_slot", "readySequence": 1},
                {"id": 5, "name": "high", "state": "queued", "priority": 5, "eligibility": "waiting_for_slot", "readySequence": 2},
                {"id": 6, "name": "train", "state": "running", "updatedAt": now - 60_000},
                {"id": 7, "name": "orphan", "state": "needs_attention"},
            ],
        });
        let mut extension = Extension {
            connected: true,
            ..Extension::default()
        };
        extension.note_starts(&status);
        extension.status = Some(status);
        let frame = extension.frame();
        let order: Vec<&str> = frame["popup"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                item["section"]
                    .as_str()
                    .or_else(|| item["row"]["lines"][0]["text"].as_str())
                    .unwrap()
            })
            .collect();
        assert_eq!(
            order,
            [
                "lost contact",
                "orphan",
                "running",
                "train",
                "up next",
                "high",
                "low",
                "held",
                "parked",
                "recent",
                "done",
            ]
        );
        assert_eq!(
            frame["header"]["lines"][0]["text"],
            "1 lost · 1 running · 2 queued · 1 held"
        );
        let parked = &frame["popup"][8]["row"];
        assert_eq!(parked["lines"][1]["text"], "priority 2 · #3");
        assert_eq!(parked["action"]["id"], "release:3");
        assert_eq!(frame["header"]["lines"][1]["text"], "1 of 2 slots busy");
    }

    #[test]
    fn a_cancelled_wait_says_only_that() {
        let job = json!({"id": 4, "name": "low", "state": "queued", "priority": 3, "cancelRequested": true});
        let wait = waiting_for("backfill_window_open: job 9190");
        let row = Extension::default().waiting_row(&job, &wait, now_ms());
        assert_eq!(row["row"]["lines"][1]["text"], "cancelling · #4");
        assert_eq!(row["row"]["action"]["enabled"], false);
    }

    #[test]
    fn a_time_limit_draws_a_meter() {
        let now = now_ms();
        let job = json!({"id": 1, "name": "train", "state": "running", "timeLimitMs": 100_000});
        let mut extension = Extension::default();
        extension.started.insert(1, now - 90_000);
        let row = extension.running_row(&job, now);
        assert_eq!(row["row"]["lines"][1]["text"], "1m of 1m · #1");
        assert_eq!(row["row"]["progress"]["color"], "peach");
        assert!((row["row"]["progress"]["value"].as_f64().unwrap() - 0.9).abs() < 1e-9);
    }

    #[test]
    fn the_cell_line_spans_the_limit_once_the_bar_reads_protocol_3() {
        let now = now_ms();
        let status = json!({"jobs": [
            {"id": 1, "name": "train", "state": "running", "timeLimitMs": 360_000},
        ]});
        let mut extension = Extension::default();
        extension.started.insert(1, now - 26_000);
        // Before the bar's answer, and against a protocol 2 bar, no line.
        assert!(extension.cell(&status, now).get("progress").is_none());
        extension.protocol = Some(2);
        assert!(extension.cell(&status, now).get("progress").is_none());

        extension.protocol = Some(3);
        let progress = &extension.cell(&status, now)["progress"];
        assert_eq!(progress["start"], now - 26_000);
        assert_eq!(progress["end"], now - 26_000 + 360_000);
        // A healthy run is the plain line; one near its limit is tinted.
        assert!(progress.get("color").is_none());
        extension.started.insert(1, now - 300_000);
        assert_eq!(extension.cell(&status, now)["progress"]["color"], "peach");
        // Unlimited runs and runs still starting have nothing to measure.
        let unlimited = json!({"jobs": [{"id": 1, "name": "train", "state": "running"}]});
        assert!(extension.cell(&unlimited, now).get("progress").is_none());
        let starting = json!({"jobs": [
            {"id": 1, "name": "train", "state": "starting", "timeLimitMs": 360_000},
        ]});
        assert!(extension.cell(&starting, now).get("progress").is_none());
    }

    #[test]
    fn the_next_frame_is_due_when_the_cell_line_turns_peach() {
        let now = now_ms();
        let mut extension = Extension {
            status: Some(json!({"jobs": [
                {"id": 1, "name": "train", "state": "running", "timeLimitMs": 1_000_000},
            ]})),
            protocol: Some(3),
            ..Extension::default()
        };
        // 790 s in: the minute digit changes in 50 s, the colour in 10 s.
        extension.started.insert(1, now - 790_000);
        let wait = extension.cadence().unwrap();
        assert!(
            wait <= Duration::from_secs(10) && wait > Duration::from_secs(9),
            "{wait:?}"
        );
        // A protocol 2 bar has no line to recolour.
        extension.protocol = Some(2);
        assert!(extension.cadence().unwrap() > Duration::from_secs(40));
    }

    #[test]
    fn the_bars_lines_become_events() {
        let events = |line: &str| command(&serde_json::from_str(line).unwrap()).collect::<Vec<_>>();
        assert!(matches!(
            events(r#"{"hello":{"protocol":3}}"#)[..],
            [Event::Hello(3)]
        ));
        assert!(matches!(
            events(r#"{"popup":true}"#)[..],
            [Event::Popup(true)]
        ));
        assert!(
            matches!(&events(r#"{"action":"cancel:4"}"#)[..], [Event::Press(id)] if id == "cancel:4")
        );
        assert!(events(r#"{"slider":{"id":"x","value":1}}"#).is_empty());
    }

    #[test]
    fn running_rows_and_the_header_show_what_jobs_use() {
        let now = now_ms();
        let status = json!({
            "activeLeases": 1,
            "effectiveLimit": 2,
            "jobs": [{"id": 1, "name": "train", "state": "running", "updatedAt": now - 60_000}],
        });
        let mut extension = Extension {
            connected: true,
            ..Extension::default()
        };
        extension.note_starts(&status);
        extension.status = Some(status);
        extension.usage.insert(
            1,
            usage::Usage {
                cpu: Some(96.4),
                vram: Some(12_700 << 20),
            },
        );
        let frame = extension.frame();
        assert_eq!(
            frame["popup"][1]["row"]["lines"][1]["text"],
            "1m · #1 · 12.4G vram · 96% cpu"
        );
        assert_eq!(
            frame["header"]["lines"][1]["text"],
            "1 of 2 slots busy · jobs hold 12.4G vram"
        );
        // Before the second sample there is no cpu share to show.
        extension.usage.insert(
            1,
            usage::Usage {
                cpu: None,
                vram: Some(640 << 20),
            },
        );
        assert_eq!(
            extension.frame()["popup"][1]["row"]["lines"][1]["text"],
            "1m · #1 · 640M vram"
        );
    }

    #[test]
    fn usage_is_sampled_only_with_the_popup_open_on_a_running_job() {
        let mut extension = Extension {
            status: Some(json!({"jobs": [{"id": 1, "state": "queued"}]})),
            ..Extension::default()
        };
        assert!(!extension.wants_usage());
        extension.popup_open = true;
        assert!(!extension.wants_usage(), "nothing running");
        extension.status = Some(json!({"jobs": [{"id": 1, "state": "running"}]}));
        assert!(extension.wants_usage());
        extension.popup_open = false;
        assert!(!extension.wants_usage());
    }

    #[test]
    fn the_first_line_is_the_hello() {
        let mut extension = Extension::default();
        let mut out = Vec::new();
        extension.emit(&mut out).unwrap();
        extension.status = Some(json!({"jobs": []}));
        extension.emit(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], r#"{"hello":{"protocol":3}}"#);
        assert_eq!(lines.len(), 3, "{out}");
        assert!(lines[1..].iter().all(|line| !line.contains("hello")));
    }
}
