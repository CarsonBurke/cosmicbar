//! The NVIDIA backend: NVML, `dlopen`ed from the driver.
//!
//! The calls are driver ioctls that can block for milliseconds, which is why
//! the caller runs every one of them on a blocking thread. `Nvml` holds the
//! `dlopen`ed handle, and a `Device` borrows it, so the session keeps the
//! handle and looks GPU 0 up again per sample instead of storing the borrow.

use std::path::PathBuf;

use anyhow::Result;
use nvml_wrapper::Nvml;
use nvml_wrapper::enum_wrappers::device::{Clock, TemperatureSensor, TemperatureThreshold};
use nvml_wrapper::enums::device::UsedGpuMemory;

use super::sysfs::RuntimeStatus;
use super::{Depth, Detail, DeviceInfo, GpuProcess, Reading, Sample};

pub struct Session {
    nvml: Nvml,
    /// Model name and throttling point: fixed for the life of the device, so
    /// they are read once per session and carried, not re-queried.
    info: DeviceInfo,
    /// Checked before every call: an NVML query wakes a runtime-suspended
    /// (RTD3) card.
    status: Option<RuntimeStatus>,
}

impl Session {
    /// dlopen plus nvmlInit. It fails on a machine with no NVIDIA driver, which
    /// is the common case and must stay quiet.
    pub fn open() -> Result<Self> {
        let nvml = Nvml::init()?;
        let device = nvml.device_by_index(0)?;
        let info = DeviceInfo {
            name: device
                .name()
                .unwrap_or_else(|_| "GPU".into())
                .into_boxed_str()
                .into(),
            slowdown_c: device
                .temperature_threshold(TemperatureThreshold::Slowdown)
                .ok(),
        };
        let status = device
            .pci_info()
            .ok()
            .and_then(|pci| sysfs_path(&pci.bus_id))
            .and_then(|path| RuntimeStatus::open(&path));
        Ok(Self { nvml, info, status })
    }

    pub fn info(&self) -> &DeviceInfo {
        &self.info
    }

    /// The bar's numbers come from calls a live device always answers, so a
    /// failure here means the device is gone. Everything in `Detail` is
    /// optional: an unsupported query hides its row instead of dropping the
    /// sample.
    pub fn sample(&self, depth: Depth) -> Result<Reading> {
        if self.status.as_ref().is_some_and(RuntimeStatus::suspended) {
            return Ok(Reading::Asleep);
        }
        let device = self.nvml.device_by_index(0)?;
        let temp_c = device.temperature(TemperatureSensor::Gpu)?;
        let utilization = device.utilization_rates()?;
        let memory = device.memory_info()?;

        let detail = match depth {
            Depth::Cell => None,
            // A group's process table wants VRAM per process, and nothing else.
            Depth::Processes => Some(Detail {
                processes: processes(&device),
                ..Detail::default()
            }),
            Depth::Popup => Some(Detail {
            memory_percent: Some(utilization.memory),
            // NVML reports power in milliwatts.
            power_w: device.power_usage().ok().map(|mw| mw as f32 / 1000.0),
            power_limit_w: device
                .enforced_power_limit()
                .or_else(|_| device.power_management_limit())
                .ok()
                .map(|mw| mw as f32 / 1000.0),
            core_mhz: device.clock_info(Clock::SM).ok(),
            core_max_mhz: device.max_clock_info(Clock::SM).ok(),
            mem_mhz: device.clock_info(Clock::Memory).ok(),
            mem_max_mhz: device.max_clock_info(Clock::Memory).ok(),
            fan_percent: device.fan_speed(0).ok(),
            processes: processes(&device),
            ..Detail::default()
            }),
        };

        Ok(Reading::Active(Sample {
            device: self.info.clone(),
            temp_c,
            hotspot: None,
            mem_temp: None,
            gpu_percent: utilization.gpu,
            vram_used: memory.used,
            vram_total: memory.total,
            detail,
        }))
    }
}

/// NVML's bus id (`00000000:01:00.0`) as a sysfs PCI path, whose domain has
/// four digits and whose hex is lower case.
fn sysfs_path(bus_id: &str) -> Option<PathBuf> {
    let (domain, rest) = bus_id.split_once(':')?;
    let domain = u32::from_str_radix(domain, 16).ok()?;
    let path = PathBuf::from(format!(
        "/sys/bus/pci/devices/{domain:04x}:{}",
        rest.to_ascii_lowercase()
    ));
    path.exists().then_some(path)
}

/// Everything holding VRAM. `nvidia-smi`'s process table lists compute (CUDA)
/// and graphics (GL/Vulkan) contexts side by side, and on a Wayland desktop it
/// is the graphics contexts that account for the resident VRAM, so listing
/// only compute processes would contradict the vram row.
fn processes(device: &nvml_wrapper::Device<'_>) -> Vec<GpuProcess> {
    let compute = device.running_compute_processes().unwrap_or_default();
    let graphics = device.running_graphics_processes().unwrap_or_default();
    let mut processes: Vec<GpuProcess> = Vec::with_capacity(compute.len() + graphics.len());

    for process in compute.into_iter().chain(graphics) {
        let vram_bytes = match process.used_gpu_memory {
            UsedGpuMemory::Used(bytes) => Some(bytes),
            UsedGpuMemory::Unavailable => None,
        };
        // A process with both a compute and a graphics context appears in both
        // lists; keep the larger attribution rather than double-counting it.
        if let Some(existing) = processes.iter_mut().find(|held| held.pid == process.pid) {
            existing.vram_bytes = existing.vram_bytes.max(vram_bytes);
            continue;
        }
        processes.push(GpuProcess {
            pid: process.pid,
            // NVML only knows pids; the name comes from procfs, and is missing
            // for another user's process.
            name: std::fs::read_to_string(format!("/proc/{}/comm", process.pid))
                .map(|name| name.trim().to_string())
                .unwrap_or_else(|_| format!("[{}]", process.pid)),
            vram_bytes,
        });
    }
    processes
}
