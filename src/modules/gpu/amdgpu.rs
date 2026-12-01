//! The amdgpu backend: sysfs, hwmon and DRM fdinfo, no library and no fork.
//!
//! amdgpu publishes what NVML answers through ioctls as plain files under the
//! PCI device: `gpu_busy_percent`, `mem_info_vram_*`, the `pp_dpm_*` clock
//! tables, and an hwmon directory with temperatures, power and the fan. Every
//! one is opened once per session and re-read in place, so a bar tick is a
//! handful of `pread`s. The per-process table comes from `/proc/<pid>/fdinfo`,
//! where the DRM core reports each open client's resident memory per region,
//! keyed by the PCI slot it belongs to — the same source `nvtop` and
//! `amdgpu_top` use.
//!
//! A runtime-suspended device (a hybrid laptop's idle dGPU, or a desktop card
//! with nothing on it) is checked for before anything else is read: depending
//! on the kernel, reading its sensors either fails or wakes it.
//!
//! Sensor reads are not free on an awake device either. The first one in a
//! tick makes the driver fetch a metrics table from the SMU firmware, about
//! half a millisecond of CPU spent waiting on a mailbox (the rest of the tick
//! reads that cached table in microseconds), and every sensor read restarts
//! the autosuspend timer, so a 2s poll would hold an idle card awake forever.
//! An idle device therefore rests: it is read again only after `IDLE_REST`, or
//! a second past its autosuspend delay if that is longer, so runtime PM can
//! actually suspend it. In between, each tick checks `mem_info_vram_used`,
//! which neither talks to the SMU nor touches runtime PM; work starting on the
//! GPU allocates VRAM, and a change ends the rest at once.

use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::sysfs::{Attr, RuntimeStatus, read_u64};
use super::{Depth, Detail, DeviceInfo, GpuProcess, Reading, Sample, Temp};

const DRM: &str = "/sys/class/drm";
/// libdrm's marketing-name table, keyed by device and revision id: the name
/// Mesa and `amdgpu_top` show.
const AMDGPU_IDS: &str = "/usr/share/libdrm/amdgpu.ids";
/// The PCI id database, for a device libdrm does not list yet.
const PCI_IDS: [&str; 2] = ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"];
const AMD_VENDOR: &str = "1002";
/// The shortest rest for an idle device. See the module docs.
const IDLE_REST: Duration = Duration::from_secs(6);
/// Consecutive polls a read may fail with a transient error (a GPU reset, a
/// resume in progress) before the device counts as gone. At the 2s poll this
/// is ten seconds of the last reading standing.
const TRANSIENT_POLLS: u32 = 5;

/// One amdgpu device and its attributes, held open. They stay valid while the
/// driver stays bound; an unbind makes every read fail, and the caller
/// rediscovers.
pub struct Device {
    info: DeviceInfo,
    /// The PCI slot (`0000:03:00.0`), which is how fdinfo names the device.
    slot: Box<str>,
    /// This device's nodes (`/dev/dri/card1`, `/dev/dri/renderD128`), so the
    /// process scan opens only fdinfo that can belong to it.
    nodes: Box<[PathBuf]>,
    /// `/sys/class/drm/cardN/device` and its hwmon directory, kept to open
    /// the popup's attributes on first use.
    root: PathBuf,
    hwmon: Option<PathBuf>,
    status: Option<RuntimeStatus>,
    /// How long an idle device rests between reads.
    rest_for: Duration,
    /// Set while the device is resting after an idle reading.
    rest: Option<Rest>,
    /// Consecutive polls that failed transiently.
    transient: u32,
    busy: Attr,
    vram_used: Attr,
    /// The VRAM size is fixed for the life of the binding.
    vram_total: u64,
    edge: Sensor,
    hotspot: Option<Sensor>,
    mem_temp: Option<Sensor>,
    /// Opened by the first popup read, so the bar alone holds only what it
    /// reads.
    popup: Option<PopupAttrs>,
}

struct Rest {
    until: Instant,
    /// VRAM in use at the idle reading; a change means work has started.
    vram_used: u64,
}

/// An hwmon temperature input and the threshold the device publishes for it.
struct Sensor {
    input: Attr,
    limit_c: Option<u32>,
}

/// Attributes only the popup reads. Which exist depends on the ASIC: APUs have
/// no fan, RDNA3+ report `power1_input` instead of `power1_average`.
#[derive(Default)]
struct PopupAttrs {
    mem_busy: Option<Attr>,
    gtt_used: Option<Attr>,
    gtt_total: Option<u64>,
    sclk_table: Option<Attr>,
    mclk_table: Option<Attr>,
    power: Option<Attr>,
    power_cap: Option<Attr>,
    /// Maxima are read alongside their inputs rather than at open: some are
    /// gated on the device being awake, and opening must not wake it.
    pwm: Option<Attr>,
    pwm_max: Option<Attr>,
    fan_rpm: Option<Attr>,
    fan_max: Option<Attr>,
    sclk: Option<Attr>,
    mclk: Option<Attr>,
}

impl Device {
    /// The discrete card if there is one, else the APU. amdgpu publishes
    /// `mem_info_vram_vendor` only for a device with its own memory chips,
    /// which tells a dGPU from an APU even when the APU's carve-out is the
    /// larger of the two; most VRAM breaks ties between cards.
    pub fn discover() -> Result<Self> {
        let mut best: Option<((bool, u64), PathBuf)> = None;
        for entry in fs::read_dir(DRM)
            .context("reading /sys/class/drm")?
            .flatten()
        {
            let name = entry.file_name();
            let Some(index) = name.to_str().and_then(|name| name.strip_prefix("card")) else {
                continue;
            };
            // `card1-DP-1` is a connector, not a device.
            if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            let root = entry.path().join("device");
            if driver(&root).as_deref() != Some("amdgpu") {
                continue;
            }
            let Ok(vram) = read_u64(&root.join("mem_info_vram_total")) else {
                continue;
            };
            let rank = (root.join("mem_info_vram_vendor").exists(), vram);
            // `read_dir` order is arbitrary; on a full tie the lower card wins.
            let better = best.as_ref().is_none_or(|(top, held)| {
                rank > *top || (rank == *top && card_index(&root) < card_index(held))
            });
            if better {
                best = Some((rank, root));
            }
        }
        let Some((_, root)) = best else {
            bail!("no amdgpu device");
        };
        Self::open(&root)
    }

    fn open(root: &Path) -> Result<Self> {
        let uevent = fs::read_to_string(root.join("uevent")).context("reading uevent")?;
        let slot = uevent_field(&uevent, "PCI_SLOT_NAME")
            .context("uevent has no PCI_SLOT_NAME")?
            .into();
        let hwmon = hwmon_dir(root);
        let mut temps = hwmon.as_deref().map(temperatures).unwrap_or_default();
        let hotspot = take_sensor(&mut temps, "junction");
        let mem_temp = take_sensor(&mut temps, "mem");
        // `edge` is what every other tool calls the GPU temperature; an ASIC
        // that labels nothing gets its first sensor instead.
        let edge = take_sensor(&mut temps, "edge")
            .or_else(|| (!temps.is_empty()).then(|| temps.remove(0).1))
            .context("amdgpu exposes no temperature sensor")?;
        let attr =
            |name: &str| Attr::open(&root.join(name)).with_context(|| format!("opening {name}"));

        Ok(Self {
            info: DeviceInfo {
                name: product_name(&uevent, root).into(),
                slowdown_c: edge.limit_c,
            },
            slot,
            nodes: nodes(root),
            status: RuntimeStatus::open(root),
            rest_for: autosuspend_gap(root).map_or(IDLE_REST, |gap| gap.max(IDLE_REST)),
            rest: None,
            transient: 0,
            busy: attr("gpu_busy_percent")?,
            vram_used: attr("mem_info_vram_used")?,
            vram_total: read_u64(&root.join("mem_info_vram_total"))
                .context("reading mem_info_vram_total")?,
            edge,
            hotspot,
            mem_temp,
            popup: None,
            root: root.to_path_buf(),
            hwmon,
        })
    }

    pub fn info(&self) -> &DeviceInfo {
        &self.info
    }

    pub fn sample(&mut self, depth: Depth) -> Result<Reading> {
        if self.suspended() {
            self.rest = None;
            self.transient = 0;
            return Ok(Reading::Asleep);
        }
        // The popup never rests: someone is looking at it.
        if depth == Depth::Cell && self.resting() {
            return Ok(Reading::Unchanged);
        }
        match self.read(depth) {
            Ok(sample) => {
                self.transient = 0;
                self.rest = (sample.gpu_percent == 0).then(|| Rest {
                    until: Instant::now() + self.rest_for,
                    vram_used: sample.vram_used,
                });
                Ok(Reading::Active(sample))
            }
            // The device can suspend between the check and the reads; that is
            // not the device going away.
            Err(_) if self.suspended() => Ok(Reading::Asleep),
            Err(error) if is_transient(&error) && self.transient < TRANSIENT_POLLS => {
                self.transient += 1;
                log::debug!("amdgpu read deferred: {error:#}");
                Ok(Reading::Unchanged)
            }
            Err(error) => Err(error),
        }
    }

    /// Whether an idle device is still inside its rest with its VRAM use
    /// unchanged. A failed check ends the rest, so the full read reports it.
    fn resting(&self) -> bool {
        self.rest.as_ref().is_some_and(|rest| {
            Instant::now() < rest.until
                && self
                    .vram_used
                    .u64()
                    .is_ok_and(|used| used == rest.vram_used)
        })
    }

    fn suspended(&self) -> bool {
        self.status.as_ref().is_some_and(RuntimeStatus::suspended)
    }

    fn read(&mut self, depth: Depth) -> Result<Sample> {
        let gpu_percent = self.busy.u64().context("reading gpu_busy_percent")?;
        let vram_used = self.vram_used.u64().context("reading mem_info_vram_used")?;
        let temp_c = self
            .edge
            .input
            .millidegrees()
            .context("reading the edge temperature")?;

        Ok(Sample {
            device: self.info.clone(),
            temp_c,
            hotspot: self.hotspot.as_ref().and_then(Sensor::read),
            mem_temp: self.mem_temp.as_ref().and_then(Sensor::read),
            gpu_percent: gpu_percent.min(100) as u32,
            vram_used,
            vram_total: self.vram_total,
            detail: match depth {
                Depth::Cell => None,
                // A group's process table wants VRAM per process only.
                Depth::Processes => Some(Detail {
                    processes: processes(&self.slot, &self.nodes),
                    ..Detail::default()
                }),
                Depth::Popup => Some(self.detail()),
            },
        })
    }

    /// Popup-only reads. Every one is optional: an attribute this ASIC does not
    /// have, or that fails, hides its row.
    fn detail(&mut self) -> Detail {
        let attrs = self
            .popup
            .get_or_insert_with(|| PopupAttrs::open(&self.root, self.hwmon.as_deref()));
        let read = |attr: &Option<Attr>| attr.as_ref().and_then(|attr| attr.u64().ok());
        let table = |attr: &Option<Attr>| {
            attr.as_ref()
                .and_then(|attr| attr.with_text(parse_dpm).ok())
                .unwrap_or_default()
        };
        let (sclk_now, sclk_max) = table(&attrs.sclk_table);
        let (mclk_now, mclk_max) = table(&attrs.mclk_table);
        // hwmon reports the clock the firmware is running right now; the DPM
        // table only marks the nearest level.
        let hz_to_mhz = |hz: u64| (hz / 1_000_000) as u32;
        let rpm = read(&attrs.fan_rpm);
        let ratio = |value: Option<u64>, max: &Option<Attr>| {
            Some(percent(value?, read(max).filter(|max| *max > 0)?))
        };
        let fan_percent =
            ratio(read(&attrs.pwm), &attrs.pwm_max).or_else(|| ratio(rpm, &attrs.fan_max));

        Detail {
            memory_percent: read(&attrs.mem_busy).map(|busy| busy.min(100) as u32),
            gtt: read(&attrs.gtt_used).zip(attrs.gtt_total),
            // hwmon power is in microwatts.
            power_w: read(&attrs.power).map(|uw| uw as f32 / 1_000_000.0),
            power_limit_w: read(&attrs.power_cap).map(|uw| uw as f32 / 1_000_000.0),
            core_mhz: read(&attrs.sclk).map(hz_to_mhz).or(sclk_now),
            core_max_mhz: sclk_max,
            mem_mhz: read(&attrs.mclk).map(hz_to_mhz).or(mclk_now),
            mem_max_mhz: mclk_max,
            fan_percent,
            fan_rpm: rpm.map(|rpm| rpm as u32),
            processes: processes(&self.slot, &self.nodes),
        }
    }
}

impl Sensor {
    fn read(&self) -> Option<Temp> {
        Some(Temp {
            temp_c: self.input.millidegrees().ok()?,
            limit_c: self.limit_c,
        })
    }
}

impl PopupAttrs {
    fn open(root: &Path, hwmon: Option<&Path>) -> Self {
        let device = |name: &str| Attr::optional(&root.join(name));
        let mut attrs = Self {
            mem_busy: device("mem_busy_percent"),
            gtt_used: device("mem_info_gtt_used"),
            gtt_total: read_u64(&root.join("mem_info_gtt_total")).ok(),
            sclk_table: device("pp_dpm_sclk"),
            mclk_table: device("pp_dpm_mclk"),
            ..Self::default()
        };
        let Some(dir) = hwmon else {
            return attrs;
        };
        let file = |name: &str| Attr::optional(&dir.join(name));
        let freq = |label: &str| {
            (1..=4).find_map(|index| {
                let found = fs::read_to_string(dir.join(format!("freq{index}_label")))
                    .is_ok_and(|text| text.trim() == label);
                found.then(|| file(&format!("freq{index}_input"))).flatten()
            })
        };
        attrs.power = file("power1_average").or_else(|| file("power1_input"));
        attrs.power_cap = file("power1_cap");
        attrs.pwm = file("pwm1");
        attrs.pwm_max = file("pwm1_max");
        attrs.fan_rpm = file("fan1_input");
        attrs.fan_max = file("fan1_max");
        attrs.sclk = freq("sclk");
        attrs.mclk = freq("mclk");
        attrs
    }
}

fn take_sensor(temps: &mut Vec<(String, Sensor)>, label: &str) -> Option<Sensor> {
    let index = temps.iter().position(|(name, _)| name == label)?;
    Some(temps.remove(index).1)
}

/// Every hwmon temperature in index order, as `(label, sensor)`.
fn temperatures(dir: &Path) -> Vec<(String, Sensor)> {
    let Ok(files) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut temps: Vec<(u32, String, Sensor)> = files
        .flatten()
        .filter_map(|file| {
            let name = file.file_name();
            let index: u32 = name
                .to_str()?
                .strip_prefix("temp")?
                .strip_suffix("_input")?
                .parse()
                .ok()?;
            let label = fs::read_to_string(dir.join(format!("temp{index}_label")))
                .map(|label| label.trim().to_string())
                .unwrap_or_default();
            // `_crit` is where the firmware starts throttling; `_emergency` is
            // shutdown, which is too late to warn at.
            let limit_c = read_u64(&dir.join(format!("temp{index}_crit")))
                .ok()
                .filter(|milli| *milli > 0)
                .map(|milli| (milli / 1000) as u32);
            let input = Attr::optional(&file.path())?;
            Some((index, label, Sensor { input, limit_c }))
        })
        .collect();
    temps.sort_unstable_by_key(|(index, ..)| *index);
    temps
        .into_iter()
        .map(|(_, label, sensor)| (label, sensor))
        .collect()
}

/// A failure that says "not now" rather than "gone": amdgpu answers EBUSY
/// during a GPU reset or an unfinished init, and EPERM while the device is not
/// fully active, which includes the `resuming` state.
fn is_transient(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<io::Error>())
        .any(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::ResourceBusy
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::Interrupted
            )
        })
}

/// A second past the autosuspend delay, if runtime PM is allowed to suspend
/// the device at all.
fn autosuspend_gap(root: &Path) -> Option<Duration> {
    let power = root.join("power");
    let control = fs::read_to_string(power.join("control")).ok()?;
    if control.trim() != "auto" {
        return None;
    }
    let delay = read_u64(&power.join("autosuspend_delay_ms")).ok()?;
    Some(Duration::from_millis(delay) + Duration::from_secs(1))
}

/// The `/dev/dri` nodes the kernel created for this device.
fn nodes(root: &Path) -> Box<[PathBuf]> {
    let Ok(entries) = fs::read_dir(root.join("drm")) else {
        return Box::default();
    };
    entries
        .flatten()
        .map(|entry| Path::new("/dev/dri").join(entry.file_name()))
        .collect()
}

fn card_index(root: &Path) -> Option<u32> {
    let card = root.parent()?.file_name()?.to_str()?;
    card.strip_prefix("card")?.parse().ok()
}

fn hwmon_dir(root: &Path) -> Option<PathBuf> {
    fs::read_dir(root.join("hwmon"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.join("name").exists())
}

fn driver(root: &Path) -> Option<String> {
    let link = fs::read_link(root.join("driver")).ok()?;
    Some(link.file_name()?.to_str()?.to_string())
}

fn uevent_field<'a>(uevent: &'a str, key: &str) -> Option<&'a str> {
    uevent
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
}

/// The marketing name: libdrm's table first (it distinguishes revisions of one
/// die, an R9700 from an R9600D), then the PCI database's bracketed name, then
/// a generic label.
fn product_name(uevent: &str, root: &Path) -> String {
    let device = uevent_field(uevent, "PCI_ID")
        .and_then(|id| id.split_once(':'))
        .map(|(_, device)| device.to_ascii_uppercase());
    let Some(device) = device else {
        return "AMD Radeon".to_string();
    };
    let revision = fs::read_to_string(root.join("revision"))
        .ok()
        .and_then(|text| u8::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok());

    revision
        .and_then(|revision| libdrm_name(&device, revision))
        .or_else(|| pci_name(&device))
        .unwrap_or_else(|| "AMD Radeon".to_string())
}

fn libdrm_name(device: &str, revision: u8) -> Option<String> {
    let table = fs::read_to_string(AMDGPU_IDS).ok()?;
    libdrm_lookup(&table, device, revision).map(str::to_string)
}

fn libdrm_lookup<'a>(table: &'a str, device: &str, revision: u8) -> Option<&'a str> {
    table.lines().find_map(|line| {
        let mut fields = line.splitn(3, ',').map(str::trim);
        let id = fields.next()?;
        let rev = u8::from_str_radix(fields.next()?, 16).ok()?;
        (id.eq_ignore_ascii_case(device) && rev == revision).then_some(fields.next()?)
    })
}

/// Streamed line by line: the database is over a megabyte, and the lookup
/// stops at the end of AMD's section.
fn pci_name(device: &str) -> Option<String> {
    let file = PCI_IDS.iter().find_map(|path| fs::File::open(path).ok())?;
    pci_lookup(BufReader::new(file).lines().map_while(Result::ok), device)
}

/// `pci.ids` nests devices under their vendor with one tab, and subsystems
/// under the device with two. AMD's names read `Navi 48 [Radeon AI PRO R9700]`:
/// the bracket is the product, the prefix the die.
fn pci_lookup(lines: impl Iterator<Item = String>, device: &str) -> Option<String> {
    let name = lines
        .skip_while(|line| !line.starts_with(AMD_VENDOR))
        .skip(1)
        .take_while(|line| line.starts_with('\t') || line.starts_with('#') || line.is_empty())
        .find_map(|line| {
            let entry = line.strip_prefix('\t')?;
            if entry.starts_with('\t') {
                return None;
            }
            let (id, name) = entry.split_once(char::is_whitespace)?;
            id.eq_ignore_ascii_case(device)
                .then(|| name.trim().to_string())
        })?;
    let product = name
        .rsplit_once('[')
        .and_then(|(_, rest)| rest.strip_suffix(']'))
        .unwrap_or(&name);
    Some(if product.starts_with("Radeon") {
        format!("AMD {product}")
    } else {
        product.to_string()
    })
}

/// The current and highest level of a `pp_dpm_*` table, lines like
/// `1: 2350Mhz *` with `*` on the active one, or `S: 0Mhz *` for the
/// sleep state.
fn parse_dpm(text: &str) -> (Option<u32>, Option<u32>) {
    let mut current = None;
    let mut max = None;
    for line in text.lines() {
        let Some((_, rest)) = line.split_once(':') else {
            continue;
        };
        let rest = rest.trim();
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let Ok(mhz) = rest[..end].parse::<u32>() else {
            continue;
        };
        if rest.ends_with('*') {
            current = Some(mhz);
        }
        max = max.max(Some(mhz));
    }
    (current, max)
}

/// Every process with a DRM client open on this device, with the VRAM its
/// clients hold resident. A process can open several clients (one per Vulkan
/// device, say), duplicate an fd, or pass one to a child, and client ids are
/// global, so each client is counted once, for the first process seen holding
/// it. Resident memory includes buffers imported from other clients, so a
/// compositor's row overlaps its clients' and the rows can sum past the vram
/// total; that is what the kernel attributes, and `nvtop` shows the same.
///
/// Popup-only, and a few milliseconds on a busy desktop: nearly all of it is
/// one `readlink` per open fd. Caching which fds are nodes between polls would
/// save about half, but the kernel hands a closed fd's number to the next
/// open, so a cache would miss a process that starts using the GPU on a reused
/// number until it was refreshed.
fn processes(slot: &str, nodes: &[PathBuf]) -> Vec<GpuProcess> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut processes = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        let dir = entry.path();
        // Another user's fds are unreadable, so their processes are simply
        // absent rather than listed without numbers.
        let Ok(fds) = fs::read_dir(dir.join("fd")) else {
            continue;
        };
        let mut holds = false;
        let mut vram = 0u64;
        for fd in fds.flatten() {
            // One readlink tells a socket, file or another GPU's node apart
            // without opening fdinfo, which takes the client's VM lock.
            if !fs::read_link(fd.path()).is_ok_and(|target| nodes.contains(&target)) {
                continue;
            }
            let Ok(info) = fs::read_to_string(dir.join("fdinfo").join(fd.file_name())) else {
                continue;
            };
            let Some(client) = parse_fdinfo(&info, slot) else {
                continue;
            };
            holds = true;
            if seen.insert(client.id) {
                vram += client.vram_bytes;
            }
        }
        if holds {
            processes.push(GpuProcess {
                pid,
                name: fs::read_to_string(dir.join("comm"))
                    .map(|name| name.trim().to_string())
                    .unwrap_or_else(|_| format!("[{pid}]")),
                vram_bytes: Some(vram),
            });
        }
    }
    processes
}

struct Client {
    id: u64,
    vram_bytes: u64,
}

/// One fd's DRM client, if it belongs to this device. `drm-resident-vram` is
/// the current key; `drm-memory-vram` is its older name, still emitted.
fn parse_fdinfo(info: &str, slot: &str) -> Option<Client> {
    let mut id = None;
    let mut pdev = None;
    let mut resident = None;
    let mut legacy = None;
    for line in info.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key {
            "drm-client-id" => id = value.parse().ok(),
            "drm-pdev" => pdev = Some(value),
            "drm-resident-vram" => resident = memory(value),
            "drm-memory-vram" => legacy = memory(value),
            _ => {}
        }
    }
    (pdev? == slot).then_some(Client {
        id: id?,
        vram_bytes: resident.or(legacy).unwrap_or(0),
    })
}

/// A DRM memory value: a number with an optional `KiB`/`MiB`/`GiB` unit.
fn memory(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let amount: u64 = parts.next()?.parse().ok()?;
    let scale = match parts.next() {
        None => 1,
        Some("KiB") => 1 << 10,
        Some("MiB") => 1 << 20,
        Some("GiB") => 1 << 30,
        Some(_) => return None,
    };
    Some(amount.saturating_mul(scale))
}

fn percent(value: u64, max: u64) -> u32 {
    (value.saturating_mul(100) / max.max(1)).min(100) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_and_denied_reads_are_transient_but_a_missing_device_is_not() {
        let read =
            |kind| anyhow::Error::from(io::Error::from(kind)).context("reading gpu_busy_percent");
        assert!(is_transient(&read(io::ErrorKind::ResourceBusy)));
        assert!(is_transient(&read(io::ErrorKind::PermissionDenied)));
        assert!(!is_transient(&read(io::ErrorKind::NotFound)));
        assert!(!is_transient(&anyhow::anyhow!("parse failure")));
    }

    #[test]
    fn dpm_tables_give_the_active_and_top_level() {
        assert_eq!(
            parse_dpm("S: 0Mhz *\n1: 500Mhz \n2: 2350Mhz \n"),
            (Some(0), Some(2350))
        );
        assert_eq!(
            parse_dpm("0: 96Mhz \n1: 456Mhz *\n2: 1258Mhz\n"),
            (Some(456), Some(1258))
        );
        assert_eq!(parse_dpm(""), (None, None));
    }

    #[test]
    fn fdinfo_is_matched_by_slot_and_prefers_the_resident_key() {
        let info = "drm-driver:\tamdgpu\ndrm-client-id:\t19\ndrm-pdev:\t0000:03:00.0\n\
                    drm-resident-vram:\t10752 KiB\ndrm-memory-vram:\t1 KiB\n";
        let client = parse_fdinfo(info, "0000:03:00.0").unwrap();
        assert_eq!((client.id, client.vram_bytes), (19, 10752 * 1024));
        assert!(parse_fdinfo(info, "0000:73:00.0").is_none());

        let legacy = "drm-client-id:\t3\ndrm-pdev:\t0000:03:00.0\ndrm-memory-vram:\t2 MiB\n";
        assert_eq!(
            parse_fdinfo(legacy, "0000:03:00.0").unwrap().vram_bytes,
            2 << 20
        );
    }

    #[test]
    fn memory_values_honour_their_unit() {
        assert_eq!(memory("0"), Some(0));
        assert_eq!(memory("4100 KiB"), Some(4100 * 1024));
        assert_eq!(memory("3 GiB"), Some(3 << 30));
        assert_eq!(memory("3 TiB"), None);
    }

    #[test]
    fn libdrm_names_distinguish_revisions() {
        let table = "# comment\n1.0.0\n7551,\tC0,\tAMD Radeon AI PRO R9700\n\
                     7551,\tC8,\tAMD Radeon AI PRO R9600D\n";
        assert_eq!(
            libdrm_lookup(table, "7551", 0xc0),
            Some("AMD Radeon AI PRO R9700")
        );
        assert_eq!(
            libdrm_lookup(table, "7551", 0xc8),
            Some("AMD Radeon AI PRO R9600D")
        );
        assert_eq!(libdrm_lookup(table, "7551", 0x01), None);
    }

    #[test]
    fn pci_names_take_the_bracketed_product() {
        let table = "1000  LSI\n\t7551  Not AMD\n1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\
                     \t13c0  Granite Ridge [Radeon 610M]\n\t\t1849 364e  Subsystem\n\
                     \t7551  Navi 48 [Radeon AI PRO R9700]\n1003  Next vendor\n";
        assert_eq!(
            pci_lookup(table.lines().map(String::from), "7551").as_deref(),
            Some("AMD Radeon AI PRO R9700")
        );
        assert_eq!(
            pci_lookup(table.lines().map(String::from), "13C0").as_deref(),
            Some("AMD Radeon 610M")
        );
        assert_eq!(pci_lookup(table.lines().map(String::from), "ffff"), None);
    }
}
