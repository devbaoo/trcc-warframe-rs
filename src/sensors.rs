//! Lightweight Windows hardware telemetry for CPU, NVIDIA GPU, and RAM.
//!
//! Backends:
//! - CPU usage, frequency & RAM: `sysinfo` (no admin needed)
//! - NVIDIA GPU (temp, usage, VRAM, power, clock): dynamic `nvml.dll` (no admin needed)
//! - Intel CPU temp & package watts:
//!     1. Direct PawnIO IOCTL (`\\?\GLOBALROOT\Device\PawnIO` + `IntelMSR.bin`) when elevated
//!     2. HWiNFO64 shared memory (`Global\HWiNFO_SENS_SM2`) if running (no admin needed)

use libloading::Library;
use serde::Serialize;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Memory::{
    FILE_MAP_READ, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
};

#[derive(Debug, Clone, Serialize)]
pub struct SensorSnapshot {
    pub cpu_name: String,
    pub cpu_usage: f32,
    pub cpu_temp_c: Option<f32>,
    pub cpu_power_w: Option<f32>,
    pub cpu_freq_mhz: u64,
    pub cpu_temp_source: String,

    pub gpu_name: String,
    pub gpu_temp_c: Option<f32>,
    pub gpu_usage: Option<f32>,
    pub gpu_vram_used_gb: Option<f32>,
    pub gpu_vram_total_gb: Option<f32>,
    pub gpu_power_w: Option<f32>,
    pub gpu_clock_mhz: Option<u32>,

    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub ram_percent: f32,
}

impl Default for SensorSnapshot {
    fn default() -> Self {
        Self {
            cpu_name: "CPU".to_string(),
            cpu_usage: 0.0,
            cpu_temp_c: None,
            cpu_power_w: None,
            cpu_freq_mhz: 0,
            cpu_temp_source: "none".to_string(),
            gpu_name: "GPU".to_string(),
            gpu_temp_c: None,
            gpu_usage: None,
            gpu_vram_used_gb: None,
            gpu_vram_total_gb: None,
            gpu_power_w: None,
            gpu_clock_mhz: None,
            ram_used_gb: 0.0,
            ram_total_gb: 0.0,
            ram_percent: 0.0,
        }
    }
}

// ── Intel MSR math (verified byte-identical with rust-anything) ──────────

const INTEL_TEMPERATURE_TARGET: u64 = 0x1A2;
const INTEL_PACKAGE_THERM_STATUS: u64 = 0x1B1;
const INTEL_RAPL_POWER_UNIT: u64 = 0x606;
const INTEL_PKG_ENERGY_STATUS: u64 = 0x611;

fn intel_tjmax(temperature_target: u64) -> u32 {
    ((temperature_target >> 16) & 0xFF) as u32
}

fn intel_package_temp(package_therm_status: u64, tjmax: u32) -> Option<f32> {
    if ((package_therm_status >> 31) & 1) == 0 {
        return None;
    }
    let delta = ((package_therm_status >> 16) & 0x7F) as u32;
    Some((tjmax as i32 - delta as i32) as f32)
}

fn energy_unit(power_unit: u64) -> f64 {
    let shift = ((power_unit >> 8) & 0x1F) as u32;
    1.0 / ((1u64 << shift) as f64)
}

// ── Direct PawnIO Intel MSR reader (requires Admin) ──────────────────────

const PAWNIO_IOCTL_LOAD: u32 = (0xA1B2u32 << 16) | (0x821u32 << 2);
const PAWNIO_IOCTL_EXEC: u32 = (0xA1B2u32 << 16) | (0x841u32 << 2);

struct PawnIoIntel {
    handle: HANDLE,
    tjmax: u32,
    unit_j: f64,
    last_energy: Option<(u32, Instant)>,
}

unsafe impl Send for PawnIoIntel {}

impl PawnIoIntel {
    fn try_open() -> Option<Self> {
        let module_path = find_intel_msr_bin()?;
        let module_bytes = std::fs::read(&module_path).ok()?;

        let wide: Vec<u16> = "\\\\?\\GLOBALROOT\\Device\\PawnIO\0"
            .encode_utf16()
            .collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0xC000_0000, // GENERIC_READ | GENERIC_WRITE
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }

        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                PAWNIO_IOCTL_LOAD,
                module_bytes.as_ptr() as *const c_void,
                module_bytes.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            unsafe { CloseHandle(handle) };
            return None;
        }

        let mut reader = Self {
            handle,
            tjmax: 100,
            unit_j: 0.0,
            last_energy: None,
        };
        let tjmax_raw = reader.read_msr(INTEL_TEMPERATURE_TARGET)?;
        let tjmax = intel_tjmax(tjmax_raw);
        if tjmax == 0 {
            return None;
        }
        reader.tjmax = tjmax;
        if let Some(pu) = reader.read_msr(INTEL_RAPL_POWER_UNIT) {
            reader.unit_j = energy_unit(pu);
        }
        Some(reader)
    }

    fn read_msr(&self, msr: u64) -> Option<u64> {
        let mut input = [0u8; 40]; // 32B NUL-padded name + 8B u64 msr
        let name = b"ioctl_read_msr";
        input[..name.len()].copy_from_slice(name);
        input[32..40].copy_from_slice(&msr.to_le_bytes());

        let mut output = [0u8; 8];
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                PAWNIO_IOCTL_EXEC,
                input.as_ptr() as *const c_void,
                input.len() as u32,
                output.as_mut_ptr() as *mut c_void,
                output.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || returned < 8 {
            return None;
        }
        Some(u64::from_le_bytes(output))
    }

    fn sample(&mut self) -> (Option<f32>, Option<f32>) {
        let temp = self
            .read_msr(INTEL_PACKAGE_THERM_STATUS)
            .and_then(|v| intel_package_temp(v, self.tjmax));

        let power = if self.unit_j > 0.0 {
            self.read_msr(INTEL_PKG_ENERGY_STATUS).and_then(|raw| {
                let cnt = (raw & 0xFFFF_FFFF) as u32;
                let now = Instant::now();
                let watts = self.last_energy.and_then(|(prev, t)| {
                    let dt = now.duration_since(t).as_secs_f64();
                    if dt < 0.05 {
                        return None;
                    }
                    let delta = cnt.wrapping_sub(prev) as f64;
                    Some((delta * self.unit_j / dt) as f32)
                });
                self.last_energy = Some((cnt, now));
                watts
            })
        } else {
            None
        };

        (temp, power)
    }
}

impl Drop for PawnIoIntel {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

fn find_intel_msr_bin() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("pawnio").join("IntelMSR.bin"));
            candidates.push(dir.join("IntelMSR.bin"));
        }
    }
    candidates.push(PathBuf::from(r"C:\Program Files\TRCC\pawnio\IntelMSR.bin"));
    candidates.push(PathBuf::from(r"C:\Program Files\PawnIO\IntelMSR.bin"));
    candidates.into_iter().find(|p| p.exists())
}

// ── HWiNFO64 Shared Memory fallback (no Admin required) ──────────────────

#[repr(C, packed)]
struct HwinfoHeader {
    signature: u32,
    version: u32,
    revision: u32,
    poll_time: i64,
    sensor_offset: u32,
    sensor_size: u32,
    sensor_count: u32,
    reading_offset: u32,
    reading_size: u32,
    reading_count: u32,
}

#[repr(C, packed)]
struct HwinfoReading {
    reading_type: u32, // 1 = Temp, 5 = Power
    sensor_index: u32,
    reading_id: u32,
    label_orig: [u8; 128],
    label_user: [u8; 128],
    unit: [u8; 16],
    value: f64,
    value_min: f64,
    value_max: f64,
    value_avg: f64,
}

fn read_hwinfo_cpu() -> (Option<f32>, Option<f32>) {
    let wide: Vec<u16> = "Global\\HWiNFO_SENS_SM2\0".encode_utf16().collect();
    let mapping = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
    if mapping.is_null() {
        return (None, None);
    }
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
    if view.Value.is_null() {
        unsafe { CloseHandle(mapping) };
        return (None, None);
    }

    let mut cpu_temp: Option<f32> = None;
    let mut cpu_power: Option<f32> = None;

    unsafe {
        let hdr = &*(view.Value as *const HwinfoHeader);
        // Signature 'HWiS' = 0x53695748
        if hdr.signature == 0x5369_5748
            && hdr.reading_size as usize >= std::mem::size_of::<HwinfoReading>()
            && hdr.reading_count < 4096
        {
            let base = view.Value as *const u8;
            for i in 0..hdr.reading_count as usize {
                let off = hdr.reading_offset as usize + i * hdr.reading_size as usize;
                let r = &*(base.add(off) as *const HwinfoReading);
                let label_len = r
                    .label_orig
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(r.label_orig.len());
                let label = String::from_utf8_lossy(&r.label_orig[..label_len]);
                let lower = label.to_ascii_lowercase();
                if r.reading_type == 1 && cpu_temp.is_none() {
                    if lower.contains("cpu package")
                        || lower == "core max"
                        || lower.contains("cpu (tctl")
                    {
                        cpu_temp = Some(r.value as f32);
                    }
                } else if r.reading_type == 5
                    && cpu_power.is_none()
                    && lower.contains("cpu package power")
                {
                    cpu_power = Some(r.value as f32);
                }
            }
        }
        UnmapViewOfFile(view);
        CloseHandle(mapping);
    }
    (cpu_temp, cpu_power)
}

// ── Dynamic NVML loader for NVIDIA GPUs (no Admin required) ──────────────

#[repr(C)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}

#[repr(C)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

type NvmlDevice = *mut c_void;

struct NvmlReader {
    _lib: Library,
    device: NvmlDevice,
    name: String,
    fn_temp: unsafe extern "C" fn(NvmlDevice, u32, *mut u32) -> i32,
    fn_util: unsafe extern "C" fn(NvmlDevice, *mut NvmlUtilization) -> i32,
    fn_mem: unsafe extern "C" fn(NvmlDevice, *mut NvmlMemory) -> i32,
    fn_power: Option<unsafe extern "C" fn(NvmlDevice, *mut u32) -> i32>,
    fn_clock: Option<unsafe extern "C" fn(NvmlDevice, u32, *mut u32) -> i32>,
    fn_shutdown: unsafe extern "C" fn() -> i32,
}

unsafe impl Send for NvmlReader {}

impl NvmlReader {
    fn try_open() -> Option<Self> {
        let candidates = [
            "nvml.dll",
            r"C:\Windows\System32\nvml.dll",
            r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll",
        ];
        let lib = candidates
            .iter()
            .find_map(|p| unsafe { Library::new(p).ok() })?;

        unsafe {
            let fn_init: libloading::Symbol<unsafe extern "C" fn() -> i32> =
                lib.get(b"nvmlInit_v2\0").or_else(|_| lib.get(b"nvmlInit\0")).ok()?;
            let fn_shutdown: unsafe extern "C" fn() -> i32 =
                *lib.get(b"nvmlShutdown\0").ok()?;
            if fn_init() != 0 {
                return None;
            }
            let fn_get_handle: libloading::Symbol<
                unsafe extern "C" fn(u32, *mut NvmlDevice) -> i32,
            > = lib
                .get(b"nvmlDeviceGetHandleByIndex_v2\0")
                .or_else(|_| lib.get(b"nvmlDeviceGetHandleByIndex\0"))
                .ok()?;

            let mut device: NvmlDevice = std::ptr::null_mut();
            if fn_get_handle(0, &mut device) != 0 || device.is_null() {
                fn_shutdown();
                return None;
            }

            let mut name_buf = [0u8; 96];
            let name = if let Ok(fn_name) =
                lib.get::<unsafe extern "C" fn(NvmlDevice, *mut u8, u32) -> i32>(
                    b"nvmlDeviceGetName\0",
                ) {
                if fn_name(device, name_buf.as_mut_ptr(), name_buf.len() as u32) == 0 {
                    let len = name_buf
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(name_buf.len());
                    let raw = String::from_utf8_lossy(&name_buf[..len]).to_string();
                    raw.replace("NVIDIA GeForce ", "")
                } else {
                    "NVIDIA GPU".to_string()
                }
            } else {
                "NVIDIA GPU".to_string()
            };

            let fn_temp = *lib.get(b"nvmlDeviceGetTemperature\0").ok()?;
            let fn_util = *lib.get(b"nvmlDeviceGetUtilizationRates\0").ok()?;
            let fn_mem = *lib.get(b"nvmlDeviceGetMemoryInfo\0").ok()?;
            let fn_power = lib.get(b"nvmlDeviceGetPowerUsage\0").ok().map(|s| *s);
            let fn_clock = lib.get(b"nvmlDeviceGetClockInfo\0").ok().map(|s| *s);

            Some(Self {
                _lib: lib,
                device,
                name,
                fn_temp,
                fn_util,
                fn_mem,
                fn_power,
                fn_clock,
                fn_shutdown,
            })
        }
    }

    fn fill(&self, snap: &mut SensorSnapshot) {
        snap.gpu_name = self.name.clone();
        unsafe {
            let mut temp = 0u32;
            if (self.fn_temp)(self.device, 0, &mut temp) == 0 {
                snap.gpu_temp_c = Some(temp as f32);
            }
            let mut util = NvmlUtilization { gpu: 0, memory: 0 };
            if (self.fn_util)(self.device, &mut util) == 0 {
                snap.gpu_usage = Some(util.gpu as f32);
            }
            let mut mem = NvmlMemory {
                total: 0,
                free: 0,
                used: 0,
            };
            if (self.fn_mem)(self.device, &mut mem) == 0 && mem.total > 0 {
                snap.gpu_vram_used_gb = Some(mem.used as f32 / (1024.0 * 1024.0 * 1024.0));
                snap.gpu_vram_total_gb = Some(mem.total as f32 / (1024.0 * 1024.0 * 1024.0));
            }
            if let Some(f) = self.fn_power {
                let mut mw = 0u32;
                if f(self.device, &mut mw) == 0 {
                    snap.gpu_power_w = Some(mw as f32 / 1000.0);
                }
            }
            if let Some(f) = self.fn_clock {
                let mut mhz = 0u32;
                if f(self.device, 0, &mut mhz) == 0 {
                    snap.gpu_clock_mhz = Some(mhz);
                }
            }
        }
    }
}

impl Drop for NvmlReader {
    fn drop(&mut self) {
        unsafe {
            (self.fn_shutdown)();
        }
    }
}

// ── Background sensor poller ─────────────────────────────────────────────

pub fn spawn_sensor_thread(
    shared: Arc<RwLock<SensorSnapshot>>,
    interval_ms: Arc<std::sync::atomic::AtomicU64>,
    running: Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut sys = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::nothing().with_cpu_usage().with_frequency())
                .with_memory(MemoryRefreshKind::nothing().with_ram()),
        );
        let mut pawnio = PawnIoIntel::try_open();
        let nvml = NvmlReader::try_open();

        // Prime CPU delta measurement
        sys.refresh_cpu_usage();
        std::thread::sleep(Duration::from_millis(200));

        let cpu_brand = sys
            .cpus()
            .first()
            .map(|c| {
                let b = c.brand().trim();
                if b.is_empty() {
                    "CPU".to_string()
                } else {
                    b.replace("Intel(R) Core(TM) ", "")
                        .replace("12th Gen ", "")
                        .replace("13th Gen ", "")
                        .replace("14th Gen ", "")
                }
            })
            .unwrap_or_else(|| "CPU".to_string());

        while running.load(std::sync::atomic::Ordering::Relaxed) {
            sys.refresh_cpu_specifics(CpuRefreshKind::nothing().with_cpu_usage().with_frequency());
            sys.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());

            let mut snap = SensorSnapshot {
                cpu_name: cpu_brand.clone(),
                cpu_usage: sys.global_cpu_usage(),
                cpu_freq_mhz: sys
                    .cpus()
                    .iter()
                    .map(|c| c.frequency())
                    .max()
                    .unwrap_or(0),
                ram_used_gb: sys.used_memory() as f32 / (1024.0 * 1024.0 * 1024.0),
                ram_total_gb: sys.total_memory() as f32 / (1024.0 * 1024.0 * 1024.0),
                ram_percent: if sys.total_memory() > 0 {
                    (sys.used_memory() as f32 / sys.total_memory() as f32) * 100.0
                } else {
                    0.0
                },
                ..SensorSnapshot::default()
            };

            if let Some(ref mut pio) = pawnio {
                let (t, p) = pio.sample();
                snap.cpu_temp_c = t;
                snap.cpu_power_w = p;
                if t.is_some() {
                    snap.cpu_temp_source = "PawnIO".to_string();
                }
            }
            if snap.cpu_temp_c.is_none() {
                let (t, p) = read_hwinfo_cpu();
                if t.is_some() {
                    snap.cpu_temp_c = t;
                    snap.cpu_temp_source = "HWiNFO".to_string();
                }
                if snap.cpu_power_w.is_none() {
                    snap.cpu_power_w = p;
                }
            }

            if let Some(ref gpu) = nvml {
                gpu.fill(&mut snap);
            }

            if let Ok(mut guard) = shared.write() {
                *guard = snap;
            }

            let ms = interval_ms
                .load(std::sync::atomic::Ordering::Relaxed)
                .clamp(250, 10_000);
            let mut slept = 0u64;
            while slept < ms && running.load(std::sync::atomic::Ordering::Relaxed) {
                let step = (ms - slept).min(100);
                std::thread::sleep(Duration::from_millis(step));
                slept += step;
            }
        }
    })
}
