//! One process table for a group's cpu, memory and gpu tabs.
//!
//! The cpu and memory popups each scan `/proc` for their own top five; with
//! both in one popup that would be two scans for one table, and each would
//! only know its own column. One `/proc/<pid>/stat` read per process gives
//! both: CPU time and resident pages are fields of the same line. The scan
//! runs while a tab that shows the table is on screen, every
//! [`crate::history::PERIOD`], on a blocking thread, and the two modules skip
//! theirs meanwhile (see `set_table` on each).
//!
//! Only the processes that can make the table are identified beyond their
//! pid: the top few by CPU and by memory get what [`origin`] reads (four small
//! files) and their environment, which names the mlq job that launched them.
//! An identity is kept for as long as its process lives, keyed by pid and
//! start time so a reused pid is a new process.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use cosmic::iced::futures::{SinkExt, Stream};

use crate::bar::Message;
use crate::modules::memory::origin;

/// Rows a table lists, and so how many of each ranking are identified.
pub const ROWS: usize = 6;
/// First sample a quarter second in, so the table fills as the tab opens.
const PRIME: Duration = Duration::from_millis(250);
/// x86-64 base page size: `stat`'s rss field counts pages.
const PAGE_BYTES: u64 = 4096;
/// Set by mlqd in every job's environment, and inherited by its children.
const JOB_VARIABLE: &[u8] = b"MLQ_JOB_ID=";

/// Every process of this user, as of one scan.
#[derive(Debug, Default)]
pub struct Table {
    /// Sorted by pid.
    pub processes: Vec<Process>,
}

impl Table {
    pub fn get(&self, pid: u32) -> Option<&Process> {
        self.processes
            .binary_search_by_key(&pid, |process| process.pid)
            .ok()
            .map(|at| &self.processes[at])
    }
}

#[derive(Debug)]
pub struct Process {
    pub pid: u32,
    /// Percent of one core over the last period, the convention `top` uses.
    pub cpu: f32,
    pub rss_bytes: u64,
    /// Present for the processes that can make the table.
    pub identity: Option<Arc<Identity>>,
}

/// What a process is, beyond its pid.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Identity {
    pub name: String,
    /// Where it came from: the project, the unit that launched it.
    pub context: String,
    /// The mlq job it runs under.
    pub job: Option<i64>,
}

/// The table, rescanned every period until the subscription is dropped.
pub fn stream() -> impl Stream<Item = Message> + use<> {
    cosmic::iced::stream::channel(1, async move |mut sender| {
        let mut sampler = Sampler::default();
        let mut delay = PRIME;
        loop {
            tokio::time::sleep(delay).await;
            delay = crate::history::PERIOD;
            let sampled = tokio::task::spawn_blocking(move || {
                let table = sampler.sample();
                (sampler, table)
            })
            .await;
            let Ok((next, table)) = sampled else {
                sampler = Sampler::default();
                continue;
            };
            sampler = next;
            let event = super::Event::Table(Arc::new(table));
            if sender
                .send(Message::Module(crate::modules::ModuleEvent::Group(event)))
                .await
                .is_err()
            {
                return;
            }
        }
    })
}

/// What one scan needs from the last.
#[derive(Debug, Default)]
struct Sampler {
    /// `/proc/stat`'s aggregate jiffies and the thread count at the last scan.
    total: Option<u64>,
    /// pid -> (start time, utime + stime) at the last scan.
    times: HashMap<u32, (u64, u64)>,
    /// (pid, start time) -> what that process is.
    identities: HashMap<(u32, u64), Arc<Identity>>,
}

/// One process's line of `/proc/<pid>/stat`, reduced to what the table uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stat {
    ticks: u64,
    start: u64,
    rss_pages: u64,
}

impl Sampler {
    fn sample(&mut self) -> Table {
        use std::os::unix::fs::MetadataExt;

        let (total, threads) = aggregate().unwrap_or((0, 1));
        let elapsed = self
            .total
            .replace(total)
            .map_or(0, |before| total.saturating_sub(before));
        // Jiffies across every thread, so scaling by the thread count turns a
        // share of the machine into a share of one core.
        let scale = match elapsed {
            0 => 0.0,
            elapsed => 100.0 * threads as f32 / elapsed as f32,
        };
        let uid = *UID;
        let mut processes = Vec::with_capacity(self.times.len().max(256));
        let mut stats = Vec::with_capacity(processes.capacity());
        let mut times = HashMap::with_capacity(self.times.len().max(256));
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Table::default();
        };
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
            let Some(stat) = std::fs::read_to_string(entry.path().join("stat"))
                .ok()
                .as_deref()
                .and_then(parse_stat)
            else {
                continue;
            };
            let cpu = match self.times.get(&pid) {
                Some(&(start, before)) if start == stat.start => {
                    stat.ticks.saturating_sub(before) as f32 * scale
                }
                // New since the last scan: its whole life is not a rate.
                _ => 0.0,
            };
            times.insert(pid, (stat.start, stat.ticks));
            stats.push(stat);
            processes.push(Process {
                pid,
                cpu,
                rss_bytes: stat.rss_pages * PAGE_BYTES,
                identity: None,
            });
        }
        self.times = times;

        // Only what can make a table is worth four more reads per process.
        let mut wanted: Vec<usize> = Vec::with_capacity(2 * ROWS);
        for key in [Rank::Cpu, Rank::Memory] {
            wanted.extend(top(&processes, key, ROWS));
        }
        for index in wanted {
            let key = (processes[index].pid, stats[index].start);
            let identity = self
                .identities
                .entry(key)
                .or_insert_with(|| Arc::new(identify(key.0)))
                .clone();
            processes[index].identity = Some(identity);
        }
        let live = &self.times;
        self.identities
            .retain(|(pid, start), _| live.get(pid).is_some_and(|(now, _)| now == start));

        processes.sort_unstable_by_key(|process| process.pid);
        Table { processes }
    }
}

/// Which column a ranking is by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rank {
    Cpu,
    Memory,
}

/// Indices of the `count` processes highest by `rank`, highest first.
fn top(processes: &[Process], rank: Rank, count: usize) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..processes.len()).collect();
    let key = |index: &usize| {
        let process = &processes[*index];
        match rank {
            Rank::Cpu => process.cpu as f64,
            Rank::Memory => process.rss_bytes as f64,
        }
    };
    indices.sort_unstable_by(|a, b| key(b).total_cmp(&key(a)));
    indices.truncate(count);
    indices
}

/// The fields of a `/proc/<pid>/stat` line the table reads. The comm field is
/// parenthesised and may hold spaces and `)`, so the numbers start after the
/// last `)`; from there `state` is token 0, utime and stime 11 and 12, the
/// start time 19 and the resident pages 21.
fn parse_stat(line: &str) -> Option<Stat> {
    let (_, rest) = line.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    let start: u64 = fields.nth(6)?.parse().ok()?;
    let rss_pages: u64 = fields.nth(1)?.parse().ok()?;
    Some(Stat {
        ticks: utime + stime,
        start,
        rss_pages,
    })
}

/// `/proc/stat`'s aggregate jiffies, and how many threads it counts.
fn aggregate() -> Option<(u64, usize)> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let mut lines = stat.lines();
    // The first eight fields, as the cpu module sums them: guest time is
    // already inside user time.
    let total = lines
        .next()?
        .split_whitespace()
        .skip(1)
        .take(8)
        .filter_map(|field| field.parse::<u64>().ok())
        .sum();
    let threads = lines.take_while(|line| line.starts_with("cpu")).count();
    Some((total, threads.max(1)))
}

fn identify(pid: u32) -> Identity {
    let origin = origin::identify(pid);
    let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
    Identity {
        name: origin.name,
        context: origin.context.join(" · "),
        job: job(&environ),
    }
}

/// The mlq job a NUL-separated environment names.
fn job(environ: &[u8]) -> Option<i64> {
    environ
        .split(|byte| *byte == 0)
        .find_map(|entry| entry.strip_prefix(JOB_VARIABLE))
        .and_then(|id| std::str::from_utf8(id).ok()?.parse().ok())
}

/// Owner of this bar, which cannot change while it runs.
static UID: std::sync::LazyLock<u32> = std::sync::LazyLock::new(|| {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|meta| meta.uid())
        .unwrap_or(0)
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stat_line_reads_past_a_comm_with_spaces_and_parentheses() {
        let line = "4242 (tmux: server) (x)) S 1 4242 4242 0 -1 4194560 3 0 0 0 \
                    150 25 0 0 20 0 1 0 987654 12345678 2048 18446744073709551615";
        assert_eq!(
            parse_stat(line),
            Some(Stat {
                ticks: 175,
                start: 987654,
                rss_pages: 2048,
            })
        );
        assert_eq!(parse_stat("1 (init) S 0 1"), None);
    }

    #[test]
    fn the_environment_names_the_mlq_job() {
        assert_eq!(
            job(b"HOME=/home/me\0MLQ_JOB_ID=9186\0MLQ_ATTEMPT=1\0"),
            Some(9186)
        );
        assert_eq!(job(b"HOME=/home/me\0XMLQ_JOB_ID=1\0"), None);
        assert_eq!(job(b"MLQ_JOB_ID=\0"), None);
        assert_eq!(job(b""), None);
    }

    #[test]
    fn rankings_are_highest_first_and_bounded() {
        let process = |pid, cpu, rss_bytes| Process {
            pid,
            cpu,
            rss_bytes,
            identity: None,
        };
        let processes = [
            process(1, 5.0, 300),
            process(2, 50.0, 100),
            process(3, 0.0, 900),
        ];
        assert_eq!(top(&processes, Rank::Cpu, 2), [1, 0]);
        assert_eq!(top(&processes, Rank::Memory, 5), [2, 0, 1]);
    }
}
