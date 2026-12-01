//! What each running job is using: its processes' cpu, and the VRAM they hold.
//!
//! mlqd puts `MLQ_JOB_ID` in the environment of every attempt it starts, and a
//! process inherits it from whatever forked it, so a dataloader worker or a
//! shell pipeline counts toward the job that started it. A process's job is
//! read from `/proc/<pid>/environ` once, the first time its pid is seen, and
//! remembered until the pid goes away; only a job's own processes are read
//! again on each sample. Everything else on the machine costs one directory
//! listing per sample.
//!
//! VRAM comes from two places, because neither covers every GPU:
//!
//! * the DRM `fdinfo` a process's render node descriptors carry
//!   (`drm-resident-vram`), which amdgpu, i915/xe and most other kernel drivers
//!   fill in. Several descriptors, and every child that inherited them, can
//!   share one DRM client, so clients are counted once each per job;
//! * NVML for NVIDIA's driver, whose fdinfo has no memory keys. It is opened on
//!   the first sample and kept: opening it is the slow part.
//!
//! Nothing here runs unless the popup is open with a job running; see
//! [`run`].

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Between samples while the popup is open. A per-job cpu share over two
/// seconds is steady enough to read, and the cell's own clock already wakes
/// this program once a second while the popup is up.
const INTERVAL: Duration = Duration::from_secs(2);
/// The second sample after opening comes sooner: cpu is a difference between
/// two samples, and a popup that waits two seconds to show one looks broken.
const FIRST_INTERVAL: Duration = Duration::from_millis(500);
/// Linux reports cpu time in `/proc/<pid>/stat` in USER_HZ, which the kernel
/// fixes at 100 for user space on every architecture it supports.
const TICKS_PER_SECOND: f64 = 100.0;

/// One job's share of the machine.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    /// Percent of one core, summed over the job's processes: `340` is three
    /// and a bit cores busy. `None` until two samples have been taken.
    pub cpu: Option<f64>,
    /// Bytes of VRAM the job's processes hold, when any GPU says so.
    pub vram: Option<u64>,
}

/// What is known about one pid.
#[derive(Debug)]
struct Process {
    job: Option<i64>,
    /// Kernel start time, read only for a job's processes: a pid reused by
    /// another process starts at a different time, and is read again.
    start: Option<u64>,
    /// User plus system ticks at the previous sample.
    ticks: Option<u64>,
}

#[derive(Default)]
pub struct Sampler {
    processes: HashMap<u32, Process>,
    last: Option<Instant>,
    /// `None` until first asked; then the session, or `None` inside for a
    /// machine without NVIDIA's library, which is not asked again.
    nvml: Option<Option<nvml_wrapper::Nvml>>,
}

impl Sampler {
    /// Start over for a popup that just opened: the first cpu reading covers
    /// the time it is open rather than the time it was shut, and pids are
    /// looked up afresh, since over that time any of them may have been reused
    /// by a job's process. A few hundred small reads, once per opening.
    fn restart(&mut self) {
        self.last = None;
        self.processes.clear();
    }

    pub fn sample(&mut self) -> HashMap<i64, Usage> {
        let now = Instant::now();
        let elapsed = self.last.map(|last| now.duration_since(last).as_secs_f64());
        self.last = Some(now);

        let Ok(entries) = fs::read_dir("/proc") else {
            return HashMap::new();
        };
        let alive: HashSet<u32> = entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        self.processes.retain(|pid, _| alive.contains(pid));

        let mut usage: HashMap<i64, Usage> = HashMap::new();
        let mut clients: HashSet<(i64, String, String)> = HashSet::new();
        for &pid in &alive {
            let known = self.processes.entry(pid).or_insert_with(|| Process {
                job: job_of(pid),
                start: None,
                ticks: None,
            });
            if known.job.is_none() {
                continue;
            }
            let Some((start, ticks)) = read_stat(pid) else {
                continue;
            };
            if known.start.is_some_and(|known| known != start) {
                // The pid now belongs to a process that started later.
                *known = Process {
                    job: job_of(pid),
                    start: None,
                    ticks: None,
                };
            }
            known.start = Some(start);
            let before = known.ticks.replace(ticks);
            let Some(job) = known.job else {
                continue;
            };
            let entry = usage.entry(job).or_default();
            if let (Some(elapsed), Some(before)) = (elapsed, before)
                && elapsed > 0.0
            {
                let seconds = ticks.saturating_sub(before) as f64 / TICKS_PER_SECOND;
                *entry.cpu.get_or_insert(0.0) += 100.0 * seconds / elapsed;
            }
            for client in drm_clients(pid) {
                if clients.insert((job, client.device, client.id)) {
                    *entry.vram.get_or_insert(0) += client.vram;
                }
            }
        }
        self.add_nvml(&mut usage);
        usage
    }

    fn add_nvml(&mut self, usage: &mut HashMap<i64, Usage>) {
        let nvml = self.nvml.get_or_insert_with(|| {
            nvml_wrapper::Nvml::init()
                .inspect_err(|error| eprintln!("no NVML, so no NVIDIA VRAM per job: {error}"))
                .ok()
        });
        let Some(nvml) = nvml else {
            return;
        };
        let Ok(count) = nvml.device_count() else {
            return;
        };
        for index in 0..count {
            let Ok(device) = nvml.device_by_index(index) else {
                continue;
            };
            // A process using a GPU for both shows up in both lists.
            let mut seen = HashSet::new();
            let processes = [
                device.running_compute_processes(),
                device.running_graphics_processes(),
            ];
            for process in processes.into_iter().flatten().flatten() {
                let nvml_wrapper::enums::device::UsedGpuMemory::Used(bytes) =
                    process.used_gpu_memory
                else {
                    continue;
                };
                let Some(job) = self.processes.get(&process.pid).and_then(|known| known.job) else {
                    continue;
                };
                if seen.insert(process.pid) {
                    *usage.entry(job).or_default().vram.get_or_insert(0) += bytes;
                }
            }
        }
    }
}

/// The job a process belongs to: `MLQ_JOB_ID` in its environment. Another
/// user's process cannot be read, which is fine: it is not one of our jobs.
fn job_of(pid: u32) -> Option<i64> {
    let environ = fs::read(format!("/proc/{pid}/environ")).ok()?;
    job_in(&environ)
}

fn job_in(environ: &[u8]) -> Option<i64> {
    environ
        .split(|byte| *byte == 0)
        .find_map(|entry| entry.strip_prefix(b"MLQ_JOB_ID="))
        .and_then(|id| std::str::from_utf8(id).ok()?.trim().parse().ok())
}

/// Start time and user plus system ticks, from `/proc/<pid>/stat`.
fn read_stat(pid: u32) -> Option<(u64, u64)> {
    parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

fn parse_stat(stat: &str) -> Option<(u64, u64)> {
    // The command name is in parentheses and may itself hold spaces and
    // parentheses, so fields are counted from the last `)`. What follows it
    // starts at field 3, `state`.
    let fields: Vec<&str> = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    let field = |number: usize| fields.get(number - 3)?.parse::<u64>().ok();
    Some((field(22)?, field(14)? + field(15)?))
}

/// One DRM client a process has open.
#[derive(Debug, PartialEq)]
struct Client {
    /// The device it is on (`drm-pdev`), since client ids are per device.
    device: String,
    id: String,
    vram: u64,
}

/// The DRM clients behind `pid`'s render and card node descriptors.
fn drm_clients(pid: u32) -> Vec<Client> {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let target = fs::read_link(entry.path()).ok()?;
            if !target.starts_with(Path::new("/dev/dri")) {
                return None;
            }
            let fd = entry.file_name();
            let info = fs::read_to_string(format!("/proc/{pid}/fdinfo/{}", fd.to_str()?)).ok()?;
            parse_fdinfo(&info)
        })
        .collect()
}

/// A DRM client's VRAM from its fdinfo. Kernels since 6.x name it
/// `drm-resident-vram`; older amdgpu said `drm-memory-vram`. NVIDIA's driver
/// reports no memory here, and NVML covers it instead.
fn parse_fdinfo(info: &str) -> Option<Client> {
    let mut fields: HashMap<&str, &str> = HashMap::new();
    for line in info.lines() {
        if let Some((key, value)) = line.split_once(':') {
            fields.insert(key.trim(), value.trim());
        }
    }
    if fields.get("drm-driver")?.starts_with("nvidia") {
        return None;
    }
    let vram = ["drm-resident-vram", "drm-memory-vram"]
        .iter()
        .find_map(|key| fields.get(key))
        .and_then(|value| bytes(value))?;
    Some(Client {
        device: fields.get("drm-pdev").copied().unwrap_or("").to_owned(),
        id: (*fields.get("drm-client-id")?).to_owned(),
        vram,
    })
}

/// `20042696 KiB` as bytes. The kernel prints memory stats in B, KiB or MiB.
fn bytes(value: &str) -> Option<u64> {
    let (number, unit) = value.split_once(' ').unwrap_or((value, "B"));
    let scale = match unit.trim() {
        "B" | "" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        _ => return None,
    };
    number.trim().parse::<u64>().ok()?.checked_mul(scale)
}

/// The sampler's thread. It sleeps on `want` while there is nothing to show:
/// `true` means the popup is open with a job running. While that holds it
/// samples at once, again shortly after, then every [`INTERVAL`], and hands
/// each sample to `send`. It ends when `want` is dropped or `send` fails.
pub fn run(want: Receiver<bool>, mut send: impl FnMut(HashMap<i64, Usage>) -> bool) {
    let mut sampler = Sampler::default();
    let mut wait: Option<Duration> = None;
    loop {
        let wanted = match wait {
            None => want.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(wait) => want.recv_timeout(wait),
        };
        match wanted {
            Ok(true) if wait.is_none() => {
                sampler.restart();
                wait = Some(FIRST_INTERVAL);
            }
            // Already sampling: carry on at the current pace.
            Ok(true) => continue,
            Ok(false) => {
                wait = None;
                continue;
            }
            Err(RecvTimeoutError::Timeout) => wait = Some(INTERVAL),
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if !send(sampler.sample()) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_job_comes_from_the_environment() {
        assert_eq!(
            job_in(b"HOME=/h\0MLQ_JOB_ID=107\0MLQ_ATTEMPT=1\0"),
            Some(107)
        );
        assert_eq!(job_in(b"MLQ_JOB_ID=107"), Some(107));
        assert_eq!(job_in(b"XMLQ_JOB_ID=3\0HOME=/h\0"), None);
        assert_eq!(job_in(b"MLQ_JOB_ID=\0"), None);
        assert_eq!(job_in(b""), None);
    }

    #[test]
    fn stat_fields_are_counted_from_the_last_parenthesis() {
        let stat = "881190 (py (worker) 1) S 1 2 3 4 5 6 7 8 9 10 250 50 0 0 20 0 9 0 777 0 0";
        assert_eq!(parse_stat(stat), Some((777, 300)));
        assert_eq!(parse_stat("1 (init) S"), None);
    }

    #[test]
    fn fdinfo_reports_resident_vram_per_client() {
        let amdgpu = "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-client-id:\t2055\n\
            drm-pdev:\t0000:03:00.0\ndrm-total-vram:\t20042696 KiB\ndrm-resident-vram:\t20042000 KiB\n";
        assert_eq!(
            parse_fdinfo(amdgpu),
            Some(Client {
                device: "0000:03:00.0".into(),
                id: "2055".into(),
                vram: 20042000 * 1024,
            })
        );
        let old = "drm-driver:\tamdgpu\ndrm-client-id:\t9\ndrm-memory-vram:\t3 MiB\n";
        assert_eq!(parse_fdinfo(old).map(|client| client.vram), Some(3 << 20));
        let nvidia = "drm-driver:\tnvidia-drm\ndrm-client-id:\t9\ndrm-resident-vram:\t3 MiB\n";
        assert_eq!(parse_fdinfo(nvidia), None);
        assert_eq!(parse_fdinfo("drm-driver:\ti915\ndrm-client-id:\t1\n"), None);
    }

    #[test]
    fn memory_units_are_the_kernels() {
        assert_eq!(bytes("12 KiB"), Some(12 << 10));
        assert_eq!(bytes("12"), Some(12));
        assert_eq!(bytes("2 GiB"), Some(2 << 30));
        assert_eq!(bytes("2 PiB"), None);
    }

    #[test]
    fn the_thread_samples_only_while_wanted() {
        let (want, wanted) = std::sync::mpsc::channel();
        let (samples, received) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || run(wanted, |usage| samples.send(usage).is_ok()));
        assert!(received.recv_timeout(Duration::from_millis(50)).is_err());
        want.send(true).unwrap();
        received
            .recv_timeout(FIRST_INTERVAL + Duration::from_secs(1))
            .expect("a sample soon after opening");
        want.send(false).unwrap();
        // Whatever was in flight drains; then nothing more comes.
        std::thread::sleep(Duration::from_millis(50));
        while received.try_recv().is_ok() {}
        assert!(
            received
                .recv_timeout(INTERVAL + Duration::from_millis(200))
                .is_err()
        );
        drop(want);
        thread.join().unwrap();
    }
}
