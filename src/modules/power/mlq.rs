//! What the machine-wide ML queue (mlq) has running, read straight from its
//! daemon while a power confirmation needs to know, or while the system
//! group's chart marks when jobs started and ended.
//!
//! mlqd speaks length-prefixed JSON on a unix socket (big-endian `u32` length,
//! then the body). A `subscribe` request turns the connection into a stream of
//! full queue snapshots, pushed on every change, so the bar never polls: it
//! holds the stream open exactly while a session-ending action is armed or
//! waiting for the queue to drain, and drops it otherwise. The `cosmicbar-mlq`
//! extension speaks the same protocol from its own process; the bar cannot
//! borrow that connection, and the few lines of framing are not worth a shared
//! crate.
//!
//! A machine without mlq looks like an empty queue that cannot be paused.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use cosmic::iced::futures::{SinkExt, Stream};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// mlqueue's protocol version; it rejects any other.
const PROTOCOL_VERSION: u32 = 8;
/// Refuse a length prefix past this before allocating for it.
const MAX_FRAME_BYTES: usize = 1 << 20;
/// A request (not the stream) that takes longer than this has hung.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Between attempts to reach a daemon that is not there.
const RETRY: [u64; 4] = [1, 2, 5, 10];
const STABLE_SESSION: Duration = Duration::from_secs(60);

/// A job that holds a run slot: one a reboot would kill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: i64,
    pub name: String,
    /// When its current attempt started, wall-clock milliseconds, once known.
    pub started_ms: Option<i64>,
    /// Its per-attempt time limit.
    pub limit_ms: Option<i64>,
}

/// The part of the queue a power action cares about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Queue {
    /// Running jobs, longest-running first.
    pub running: Vec<Job>,
    /// Intake is stopped: nothing new starts.
    pub paused: bool,
    /// Run leases still out. Zero with nothing running is a drained queue: a
    /// job's lease outlives its state flip by the time its process group
    /// takes to exit.
    pub leases: u32,
    /// The finished jobs the daemon still reports, newest first: what a
    /// history chart marks as an end.
    pub ended: Vec<Ended>,
}

/// A job that has finished, as the status snapshot keeps it for a while.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    pub id: i64,
    pub name: String,
    /// Wall-clock milliseconds.
    pub finished_ms: i64,
    /// When its last attempt started, if this stream saw it running.
    pub started_ms: Option<i64>,
    /// It exited cleanly: `succeeded`, as opposed to failed or cancelled.
    pub succeeded: bool,
}

impl Queue {
    pub fn drained(&self) -> bool {
        self.running.is_empty() && self.leases == 0
    }
}

/// What the daemon's `status` reply carries that the bar reads.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    #[serde(default)]
    jobs: Vec<StatusJob>,
    #[serde(default)]
    active_leases: u32,
    #[serde(default)]
    paused: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusJob {
    id: i64,
    #[serde(default)]
    name: String,
    state: String,
    #[serde(default)]
    time_limit_ms: Option<i64>,
    #[serde(default)]
    finished_at: Option<i64>,
    #[serde(default)]
    attempts: Vec<Attempt>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Attempt {
    state: String,
    created_at: i64,
}

impl StatusJob {
    /// A job with a process the action would end. `starting` has its slot and
    /// is spawning; a finished job has nothing left to kill.
    fn holds_a_slot(&self) -> bool {
        self.finished_at.is_none() && matches!(self.state.as_str(), "running" | "starting")
    }

    /// When its running attempt began, from a `show` reply, which unlike a
    /// status snapshot lists attempts.
    fn started(&self) -> Option<i64> {
        self.attempts
            .iter()
            .rev()
            .find(|attempt| attempt.state == "running")
            .map(|attempt| attempt.created_at)
    }
}

/// Fold a status reply into a [`Queue`], with start times already learned.
fn queue(status: Status, started: &HashMap<i64, i64>) -> Queue {
    let (running, ended): (Vec<StatusJob>, Vec<StatusJob>) =
        status.jobs.into_iter().partition(StatusJob::holds_a_slot);
    let mut ended: Vec<Ended> = ended
        .into_iter()
        .filter_map(|job| {
            Some(Ended {
                finished_ms: job.finished_at?,
                started_ms: started.get(&job.id).copied(),
                succeeded: job.state == "succeeded",
                id: job.id,
                name: job.name,
            })
        })
        .collect();
    ended.sort_by_key(|job| std::cmp::Reverse(job.finished_ms));
    let mut running: Vec<Job> = running
        .into_iter()
        .map(|job| Job {
            started_ms: started.get(&job.id).copied(),
            id: job.id,
            name: job.name,
            limit_ms: job.time_limit_ms.filter(|limit| *limit > 0),
        })
        .collect();
    running.sort_by_key(|job| (job.started_ms.unwrap_or(i64::MAX), job.id));
    Queue {
        running,
        paused: status.paused,
        leases: status.active_leases,
        ended,
    }
}

fn socket_path() -> PathBuf {
    let nonempty = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(runtime) = nonempty("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime).join("mlqueue/mlqd.sock");
    }
    nonempty("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(nonempty("HOME").unwrap_or_else(|| "~".into())).join(".local/state")
        })
        .join("mlqueue/runtime/mlqd.sock")
}

fn request_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "cosmicbar-power-{}-{}-{}",
        std::process::id(),
        jiff::Timestamp::now().as_nanosecond(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

async fn write_frame(socket: &mut UnixStream, body: &Value) -> anyhow::Result<()> {
    let body = serde_json::to_vec(body)?;
    socket
        .write_all(&u32::try_from(body.len())?.to_be_bytes())
        .await?;
    socket.write_all(&body).await?;
    Ok(())
}

/// The next reply on the connection, or `None` at a clean close between
/// frames. A daemon error becomes an error here.
async fn read_reply(socket: &mut UnixStream) -> anyhow::Result<Option<Value>> {
    let mut header = [0; 4];
    match socket.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let length = u32::from_be_bytes(header) as usize;
    if length > MAX_FRAME_BYTES {
        bail!("mlqd sent a {length}-byte frame");
    }
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await?;
    reply(serde_json::from_slice(&body)?).map(Some)
}

/// The `reply` of a response, or its `error` as an error.
fn reply(mut response: Value) -> anyhow::Result<Value> {
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        bail!(
            "mlqd: {}",
            error["message"]
                .as_str()
                .or(error["code"].as_str())
                .unwrap_or("error")
        );
    }
    Ok(response["reply"].take())
}

fn envelope(op: Value, idempotent: bool) -> Value {
    let mut request = json!({
        "protocol_version": PROTOCOL_VERSION,
        "request_id": request_id(),
        "op": op,
    });
    if idempotent {
        // Each press is its own intent, so the key is as unique as the id.
        request["idempotency_key"] = Value::String(request_id());
    }
    request
}

/// One request, one reply.
async fn request(op: Value, mutation: bool) -> anyhow::Result<Value> {
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        let mut socket = UnixStream::connect(socket_path()).await?;
        write_frame(&mut socket, &envelope(op, mutation)).await?;
        read_reply(&mut socket)
            .await?
            .context("mlqd closed the connection without answering")
    })
    .await
    .context("mlqd did not answer")?
}

/// Stop or restart intake. Running jobs are untouched either way.
pub async fn set_paused(paused: bool) -> anyhow::Result<()> {
    let op = match paused {
        true => json!({"type": "pause"}),
        false => json!({"type": "unpause"}),
    };
    let reply = request(op, true).await?;
    match reply["paused"].as_bool() {
        Some(now) if now == paused => Ok(()),
        _ => bail!("mlqd did not confirm the {}", if paused { "pause" } else { "unpause" }),
    }
}

/// When `job`'s running attempt started.
async fn started(job: i64) -> Option<i64> {
    let reply = request(json!({"type": "show", "job": job}), false)
        .await
        .inspect_err(|error| log::debug!("mlq show {job}: {error:#}"))
        .ok()?;
    serde_json::from_value::<StatusJob>(reply["job"].clone())
        .ok()?
        .started()
}

/// The queue, as pushed by mlqd: `Some` on every change, `None` while the
/// daemon cannot be reached. Runs until dropped.
pub fn watch() -> impl Stream<Item = Option<Queue>> {
    cosmic::iced::stream::channel(1, async move |mut sender| {
        // Learned once per job and kept across reconnects: a start time does
        // not change while the attempt runs.
        let mut starts: HashMap<i64, i64> = HashMap::new();
        let mut attempt = 0usize;
        loop {
            let opened = Instant::now();
            let session = async {
                let mut socket = UnixStream::connect(socket_path()).await?;
                write_frame(&mut socket, &envelope(json!({"type": "subscribe"}), false)).await?;
                while let Some(reply) = read_reply(&mut socket).await? {
                    if reply["type"] != "status" {
                        continue;
                    }
                    let status: Status = serde_json::from_value(reply)?;
                    for job in status.jobs.iter().filter(|job| job.holds_a_slot()) {
                        if let std::collections::hash_map::Entry::Vacant(slot) = starts.entry(job.id)
                            && let Some(at) = started(job.id).await
                        {
                            slot.insert(at);
                        }
                    }
                    // Kept while the daemon still lists the job, so a job that
                    // ends keeps the start it was seen with.
                    starts.retain(|id, _| status.jobs.iter().any(|job| job.id == *id));
                    if sender.send(Some(queue(status, &starts))).await.is_err() {
                        return Ok(());
                    }
                }
                Ok::<(), anyhow::Error>(())
            };
            if let Err(error) = session.await {
                log::debug!("mlqd: {error:#}");
            }
            if sender.send(None).await.is_err() {
                return;
            }
            if opened.elapsed() >= STABLE_SESSION {
                attempt = 0;
            }
            tokio::time::sleep(Duration::from_secs(RETRY[attempt.min(RETRY.len() - 1)])).await;
            attempt = attempt.saturating_add(1);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(value: Value) -> Status {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn only_jobs_holding_a_slot_count_and_the_oldest_comes_first() {
        let snapshot = status(json!({
            "type": "status",
            "jobs": [
                {"id": 1, "name": "queued", "state": "queued"},
                {"id": 2, "name": "late", "state": "running", "timeLimitMs": 3_600_000},
                {"id": 3, "name": "early", "state": "running"},
                {"id": 4, "name": "spawning", "state": "starting"},
                {"id": 5, "name": "done", "state": "succeeded", "finishedAt": 9},
            ],
            "activeLeases": 3,
            "paused": true,
        }));
        let starts = HashMap::from([(2, 200), (3, 100)]);
        let queue = queue(snapshot, &starts);
        let names: Vec<&str> = queue.running.iter().map(|job| job.name.as_str()).collect();
        assert_eq!(names, ["early", "late", "spawning"]);
        assert_eq!(queue.ended.len(), 1);
        assert_eq!((queue.ended[0].id, queue.ended[0].finished_ms), (5, 9));
        assert!(queue.ended[0].succeeded);
        assert_eq!(queue.running[1].limit_ms, Some(3_600_000));
        assert!(queue.paused);
        assert!(!queue.drained());
    }

    #[test]
    fn a_lease_still_out_is_not_drained() {
        let queue = queue(status(json!({"jobs": [], "activeLeases": 1})), &HashMap::new());
        assert!(!queue.drained(), "a job's process group may still be exiting");
        let queue = super::queue(status(json!({"jobs": []})), &HashMap::new());
        assert!(queue.drained());
    }

    #[test]
    fn a_shown_job_dates_its_running_attempt() {
        let job: StatusJob = serde_json::from_value(json!({
            "id": 107, "name": "train", "state": "running",
            "attempts": [
                {"state": "failed", "createdAt": 10},
                {"state": "running", "createdAt": 20},
            ],
        }))
        .unwrap();
        assert_eq!(job.started(), Some(20));
    }

    #[test]
    fn a_daemon_error_is_an_error_and_a_reply_is_its_payload() {
        let error = reply(json!({"error": {"code": "invalid_state", "message": "nope"}}));
        assert!(error.unwrap_err().to_string().contains("nope"));
        let payload = reply(json!({"error": null, "reply": {"type": "paused", "paused": true}}));
        assert_eq!(payload.unwrap()["paused"], true);
    }

    #[test]
    fn mutations_carry_an_idempotency_key_and_reads_do_not() {
        let pause = envelope(json!({"type": "pause"}), true);
        assert!(pause["idempotency_key"].is_string());
        assert_eq!(pause["protocol_version"], PROTOCOL_VERSION);
        assert!(envelope(json!({"type": "subscribe"}), false)["idempotency_key"].is_null());
    }
}
