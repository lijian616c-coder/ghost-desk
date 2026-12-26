use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, FILETIME, FreeLibrary, HMODULE, WIN32_ERROR,
};
use windows::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, EnableTraceEx2, OpenTraceW, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_REAL_TIME, PROCESSTRACE_HANDLE, ProcessTrace, StartTraceW,
    TRACE_LEVEL_VERBOSE, WNODE_FLAG_TRACED_GUID,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::{
    FILE_MAP_READ, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetSystemTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::{GUID, PCWSTR, PWSTR, s, w};

/// Live telemetry snapshot displayed by the HUD and printed by `ghost-desk stats`.
#[derive(Debug, Clone, Default)]
pub struct HardwareStats {
    pub fps: Option<u32>,
    pub fps_process: Option<String>,
    pub fps_needs_admin: bool,

    pub cpu_percent: f32,
    pub cpu_temp_c: Option<f32>,
    pub cpu_temp_source: Option<&'static str>,

    pub gpu_name: Option<String>,
    pub gpu_percent: Option<u32>,
    pub gpu_temp_c: Option<u32>,
    pub gpu_vram_used_gb: Option<f32>,
    pub gpu_vram_total_gb: Option<f32>,
    pub gpu_power_w: Option<f32>,

    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
}

pub struct HardwareMonitor {
    nvml: Option<NvmlReader>,
    prev_cpu: Option<(u64, u64, u64)>,
    fps_tracker: Option<EtwFpsTracker>,
    etw_needs_admin: bool,
}

impl HardwareMonitor {
    pub fn new(enable_etw_fps: bool) -> Self {
        let nvml = NvmlReader::try_load();
        let prev_cpu = read_cpu_times();

        let (fps_tracker, etw_needs_admin) = if enable_etw_fps {
            match EtwFpsTracker::start() {
                Ok(t) => (Some(t), false),
                Err(EtwStartError::AccessDenied) => (None, true),
                Err(EtwStartError::Other) => (None, false),
            }
        } else {
            (None, false)
        };

        Self {
            nvml,
            prev_cpu,
            fps_tracker,
            etw_needs_admin,
        }
    }

    pub fn sample(&mut self) -> HardwareStats {
        let mut stats = HardwareStats {
            fps_needs_admin: self.etw_needs_admin,
            ..Default::default()
        };

        // 1. CPU usage
        if let Some(cur) = read_cpu_times() {
            if let Some(prev) = self.prev_cpu {
                let idle_delta = cur.0.saturating_sub(prev.0);
                let kernel_delta = cur.1.saturating_sub(prev.1);
                let user_delta = cur.2.saturating_sub(prev.2);
                let total = kernel_delta.saturating_add(user_delta);
                if total > 0 {
                    let busy = total.saturating_sub(idle_delta);
                    stats.cpu_percent = ((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32;
                }
            }
            self.prev_cpu = Some(cur);
        }

        // 2. RAM usage
        if let Some((used, total)) = read_ram_gb() {
            stats.ram_used_gb = used;
            stats.ram_total_gb = total;
        }

        // 3. GPU (NVIDIA NVML native)
        if let Some(nvml) = &self.nvml {
            if let Some(g) = nvml.sample() {
                stats.gpu_name = Some(g.name);
                stats.gpu_percent = g.util_gpu;
                stats.gpu_temp_c = g.temp_c;
                stats.gpu_vram_used_gb = g.vram_used_gb;
                stats.gpu_vram_total_gb = g.vram_total_gb;
                stats.gpu_power_w = g.power_w;
            }
        }

        // 4. CPU Temperature (honest multi-source shared memory: HWiNFO64 -> CoreTemp)
        if let Some((temp, src)) = read_cpu_temp_safe() {
            stats.cpu_temp_c = Some(temp);
            stats.cpu_temp_source = Some(src);
        }

        // 5. Real-time zero-injection ETW FPS
        if let Some(tracker) = &self.fps_tracker {
            let (fps, proc_name) = tracker.current_fps();
            stats.fps = fps;
            stats.fps_process = proc_name;
        }

        stats
    }
}

// ---------------------------------------------------------------------------
// CPU & RAM (Win32 native, zero dependency)
// ---------------------------------------------------------------------------

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn read_cpu_times() -> Option<(u64, u64, u64)> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()?;
    }
    Some((
        filetime_to_u64(idle),
        filetime_to_u64(kernel),
        filetime_to_u64(user),
    ))
}

fn read_ram_gb() -> Option<(f32, f32)> {
    let mut ms = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe {
        GlobalMemoryStatusEx(&mut ms).ok()?;
    }
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let total = ms.ullTotalPhys as f64 / GB;
    let used = ms.ullTotalPhys.saturating_sub(ms.ullAvailPhys) as f64 / GB;
    Some((used as f32, total as f32))
}

// ---------------------------------------------------------------------------
// NVIDIA NVML Dynamic Loader (Zero static deps, uses driver's nvml.dll)
// ---------------------------------------------------------------------------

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

type FnNvmlInitV2 = unsafe extern "C" fn() -> i32;
type FnNvmlShutdown = unsafe extern "C" fn() -> i32;
type FnNvmlDeviceGetHandleByIndexV2 = unsafe extern "C" fn(u32, *mut *mut c_void) -> i32;
type FnNvmlDeviceGetName = unsafe extern "C" fn(*mut c_void, *mut u8, u32) -> i32;
type FnNvmlDeviceGetTemperature = unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> i32;
type FnNvmlDeviceGetUtilizationRates =
    unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> i32;
type FnNvmlDeviceGetMemoryInfo = unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> i32;
type FnNvmlDeviceGetPowerUsage = unsafe extern "C" fn(*mut c_void, *mut u32) -> i32;

struct GpuSample {
    name: String,
    util_gpu: Option<u32>,
    temp_c: Option<u32>,
    vram_used_gb: Option<f32>,
    vram_total_gb: Option<f32>,
    power_w: Option<f32>,
}

struct NvmlReader {
    module: HMODULE,
    device: *mut c_void,
    name: String,
    shutdown: FnNvmlShutdown,
    get_temp: Option<FnNvmlDeviceGetTemperature>,
    get_util: Option<FnNvmlDeviceGetUtilizationRates>,
    get_mem: Option<FnNvmlDeviceGetMemoryInfo>,
    get_power: Option<FnNvmlDeviceGetPowerUsage>,
}

// NVML handle is safe to use from the owning monitor thread.
unsafe impl Send for NvmlReader {}

impl NvmlReader {
    fn try_load() -> Option<Self> {
        unsafe {
            let module = LoadLibraryW(w!("nvml.dll"))
                .or_else(|_| {
                    LoadLibraryW(w!(
                        "C:\\Program Files\\NVIDIA Corporation\\NVSMI\\nvml.dll"
                    ))
                })
                .ok()?;

            let init: FnNvmlInitV2 =
                std::mem::transmute(GetProcAddress(module, s!("nvmlInit_v2"))?);
            let shutdown: FnNvmlShutdown =
                std::mem::transmute(GetProcAddress(module, s!("nvmlShutdown"))?);
            let get_handle: FnNvmlDeviceGetHandleByIndexV2 = std::mem::transmute(
                GetProcAddress(module, s!("nvmlDeviceGetHandleByIndex_v2"))?,
            );

            if init() != 0 {
                let _ = FreeLibrary(module);
                return None;
            }

            let mut device: *mut c_void = std::ptr::null_mut();
            if get_handle(0, &mut device) != 0 || device.is_null() {
                shutdown();
                let _ = FreeLibrary(module);
                return None;
            }

            let name = if let Some(p) = GetProcAddress(module, s!("nvmlDeviceGetName")) {
                let get_name: FnNvmlDeviceGetName = std::mem::transmute(p);
                let mut buf = [0u8; 96];
                if get_name(device, buf.as_mut_ptr(), buf.len() as u32) == 0 {
                    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                    let full = String::from_utf8_lossy(&buf[..end]).trim().to_string();
                    shorten_gpu_name(&full)
                } else {
                    "NVIDIA GPU".to_string()
                }
            } else {
                "NVIDIA GPU".to_string()
            };

            let get_temp = GetProcAddress(module, s!("nvmlDeviceGetTemperature"))
                .map(|p| std::mem::transmute(p));
            let get_util = GetProcAddress(module, s!("nvmlDeviceGetUtilizationRates"))
                .map(|p| std::mem::transmute(p));
            let get_mem = GetProcAddress(module, s!("nvmlDeviceGetMemoryInfo"))
                .map(|p| std::mem::transmute(p));
            let get_power = GetProcAddress(module, s!("nvmlDeviceGetPowerUsage"))
                .map(|p| std::mem::transmute(p));

            Some(Self {
                module,
                device,
                name,
                shutdown,
                get_temp,
                get_util,
                get_mem,
                get_power,
            })
        }
    }

    fn sample(&self) -> Option<GpuSample> {
        unsafe {
            let temp_c = self.get_temp.and_then(|f| {
                let mut t = 0u32;
                (f(self.device, 0, &mut t) == 0).then_some(t)
            });

            let util_gpu = self.get_util.and_then(|f| {
                let mut u = NvmlUtilization { gpu: 0, memory: 0 };
                (f(self.device, &mut u) == 0).then_some(u.gpu)
            });

            let (vram_used_gb, vram_total_gb) = self
                .get_mem
                .and_then(|f| {
                    let mut m = NvmlMemory {
                        total: 0,
                        free: 0,
                        used: 0,
                    };
                    (f(self.device, &mut m) == 0).then_some((
                        Some((m.used as f64 / (1024.0 * 1024.0 * 1024.0)) as f32),
                        Some((m.total as f64 / (1024.0 * 1024.0 * 1024.0)) as f32),
                    ))
                })
                .unwrap_or((None, None));

            let power_w = self.get_power.and_then(|f| {
                let mut mw = 0u32;
                (f(self.device, &mut mw) == 0).then_some(mw as f32 / 1000.0)
            });

            Some(GpuSample {
                name: self.name.clone(),
                util_gpu,
                temp_c,
                vram_used_gb,
                vram_total_gb,
                power_w,
            })
        }
    }
}

impl Drop for NvmlReader {
    fn drop(&mut self) {
        unsafe {
            (self.shutdown)();
            let _ = FreeLibrary(self.module);
        }
    }
}

fn shorten_gpu_name(full: &str) -> String {
    full.replace("NVIDIA GeForce ", "")
        .replace("NVIDIA ", "")
        .trim()
        .to_string()
}

// ---------------------------------------------------------------------------
// Safe CPU Temperature Shared-Memory Readers (HWiNFO64 + CoreTemp)
// Zero kernel drivers, zero anti-cheat conflict.
// ---------------------------------------------------------------------------

fn read_cpu_temp_safe() -> Option<(f32, &'static str)> {
    if let Some(t) = read_hwinfo_cpu_temp() {
        return Some((t, "HWiNFO"));
    }
    if let Some(t) = read_coretemp_cpu_temp() {
        return Some((t, "CoreTemp"));
    }
    None
}

#[repr(C, packed)]
struct HwInfoHeader {
    signature: u32,
    version: u32,
    revision: u32,
    poll_time: i64,
    sensor_section_offset: u32,
    sensor_element_size: u32,
    sensor_element_count: u32,
    reading_section_offset: u32,
    reading_element_size: u32,
    reading_element_count: u32,
}

#[repr(C, packed)]
struct HwInfoReading {
    reading_type: u32,
    sensor_index: u32,
    reading_id: u32,
    label_orig: [u8; 128],
    label_user: [u8; 128],
    unit: [u8; 16],
    value: f64,
}

fn read_hwinfo_cpu_temp() -> Option<f32> {
    unsafe {
        let handle = OpenFileMappingW(FILE_MAP_READ.0, false, w!("Global\\HWiNFO_SENS_SM2")).ok()?;
        let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, 0);
        if view.Value.is_null() {
            let _ = CloseHandle(handle);
            return None;
        }

        let base = view.Value as *const u8;
        let hdr = std::ptr::read_unaligned(base as *const HwInfoHeader);
        let sig = hdr.signature;
        let offset = hdr.reading_section_offset as usize;
        let elem_size = hdr.reading_element_size as usize;
        let count = hdr.reading_element_count as usize;

        let mut best: Option<(u8, f32)> = None;

        // Signature "HWiS" = 0x53695748
        if sig == 0x5369_5748
            && elem_size >= std::mem::size_of::<HwInfoReading>()
            && count <= 8192
        {
            for i in 0..count {
                let ptr = base.add(offset + i * elem_size) as *const HwInfoReading;
                let r = std::ptr::read_unaligned(ptr);
                // SENSOR_TYPE_TEMP = 1
                if r.reading_type != 1 {
                    continue;
                }
                let val = r.value as f32;
                if !(5.0..=125.0).contains(&val) {
                    continue;
                }
                let label = cstr_lossy(&r.label_orig).to_ascii_lowercase();
                let prio = if label.contains("cpu package") {
                    Some(0u8)
                } else if label.contains("core max") {
                    Some(1u8)
                } else if label.contains("tctl/tdie") || label.contains("cpu die") {
                    Some(2u8)
                } else if label == "cpu" {
                    Some(3u8)
                } else {
                    None
                };
                if let Some(p) = prio {
                    if best.is_none_or(|(bp, _)| p < bp) {
                        best = Some((p, val));
                    }
                }
            }
        }

        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(handle);
        best.map(|(_, v)| v)
    }
}

#[repr(C)]
struct CoreTempSharedData {
    load: [u32; 256],
    tj_max: [u32; 128],
    core_cnt: u32,
    cpu_cnt: u32,
    temp: [f32; 256],
    vid: f32,
    cpu_speed: f32,
    fsb_speed: f32,
    multiplier: f32,
    cpu_name: [u8; 100],
    fahrenheit: u8,
    delta_to_tj_max: u8,
}

fn read_coretemp_cpu_temp() -> Option<f32> {
    unsafe {
        let handle =
            OpenFileMappingW(FILE_MAP_READ.0, false, w!("CoreTempMappingObject")).ok()?;
        let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, std::mem::size_of::<CoreTempSharedData>());
        if view.Value.is_null() {
            let _ = CloseHandle(handle);
            return None;
        }
        let data = std::ptr::read_unaligned(view.Value as *const CoreTempSharedData);
        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(handle);

        let n = (data.core_cnt as usize).min(256);
        if n == 0 {
            return None;
        }

        let mut max_c: Option<f32> = None;
        for i in 0..n {
            let mut t = data.temp[i];
            if data.delta_to_tj_max != 0 {
                let tj = data.tj_max.first().copied().unwrap_or(100) as f32;
                t = tj - t;
            }
            if data.fahrenheit != 0 {
                t = (t - 32.0) * 5.0 / 9.0;
            }
            if (5.0..=125.0).contains(&t) {
                max_c = Some(max_c.map_or(t, |m| m.max(t)));
            }
        }
        max_c
    }
}

fn cstr_lossy(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).to_string()
}

// ---------------------------------------------------------------------------
// Zero-Injection Windows ETW FPS Tracker (PresentMon DXGI + D3D9 Events)
// ---------------------------------------------------------------------------

// Microsoft-Windows-DXGI {CA11C036-0102-4A2D-A6AD-F03CFED5D3C9}
const DXGI_PROVIDER_GUID: GUID = GUID::from_u128(0xCA11C036_0102_4A2D_A6AD_F03CFED5D3C9);
// Microsoft-Windows-D3D9 {783ACA0A-790E-4D7F-8451-AA850511C6B9}
const D3D9_PROVIDER_GUID: GUID = GUID::from_u128(0x783ACA0A_790E_4D7F_8451_AA850511C6B9);
// Microsoft-Windows-DxgKrnl {802EC45A-1E99-4B83-9920-87C98277BA9D} (Vulkan/OpenGL/Win11 flips)
const DXGKRNL_PROVIDER_GUID: GUID = GUID::from_u128(0x802EC45A_1E99_4B83_9920_87C98277BA9D);

const ETW_SESSION_NAME: &str = "GhostDeskFpsTrace";

enum EtwStartError {
    AccessDenied,
    Other,
}

#[derive(Default)]
struct FpsBuckets {
    dx_frames: HashMap<u32, VecDeque<Instant>>,
    krnl_frames: HashMap<u32, VecDeque<Instant>>,
}

static FPS_TIMESTAMPS: OnceLock<Arc<Mutex<FpsBuckets>>> = OnceLock::new();

fn fps_store() -> &'static Arc<Mutex<FpsBuckets>> {
    FPS_TIMESTAMPS.get_or_init(|| Arc::new(Mutex::new(FpsBuckets::default())))
}

unsafe extern "system" fn etw_event_callback(record: *mut EVENT_RECORD) {
    if record.is_null() {
        return;
    }
    let rec = unsafe { &*record };
    let provider = rec.EventHeader.ProviderId;
    let id = rec.EventHeader.EventDescriptor.Id;

    let is_dx = (provider == DXGI_PROVIDER_GUID && (id == 42 || id == 55))
        || (provider == D3D9_PROVIDER_GUID && id == 1);
    let is_krnl = provider == DXGKRNL_PROVIDER_GUID && id == 184;
    if !is_dx && !is_krnl {
        return;
    }

    let pid = rec.EventHeader.ProcessId;
    let now = Instant::now();
    if let Ok(mut buckets) = fps_store().lock() {
        let map = if is_dx {
            &mut buckets.dx_frames
        } else {
            &mut buckets.krnl_frames
        };
        let q = map.entry(pid).or_insert_with(|| VecDeque::with_capacity(256));
        q.push_back(now);
        while q
            .front()
            .is_some_and(|t| now.duration_since(*t) > Duration::from_millis(1200))
        {
            q.pop_front();
        }
    }
}

struct EtwFpsTracker {
    session_handle: CONTROLTRACE_HANDLE,
    running: Arc<AtomicBool>,
}

impl EtwFpsTracker {
    fn start() -> Result<Self, EtwStartError> {
        let session_w: Vec<u16> = ETW_SESSION_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        // Stop any stale session left over from a previous run.
        stop_etw_session_by_name(&session_w);

        let mut buf = build_etw_properties(&session_w);
        let props = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;

        let mut session_handle = CONTROLTRACE_HANDLE::default();
        let err = unsafe { StartTraceW(&mut session_handle, PCWSTR(session_w.as_ptr()), props) };

        if err == WIN32_ERROR(5) {
            return Err(EtwStartError::AccessDenied);
        }
        if err != WIN32_ERROR(0) && err != ERROR_ALREADY_EXISTS {
            return Err(EtwStartError::Other);
        }

        unsafe {
            let _ = EnableTraceEx2(
                session_handle,
                &DXGI_PROVIDER_GUID,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                TRACE_LEVEL_VERBOSE as u8,
                u64::MAX,
                0,
                0,
                None,
            );
            let _ = EnableTraceEx2(
                session_handle,
                &D3D9_PROVIDER_GUID,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                TRACE_LEVEL_VERBOSE as u8,
                u64::MAX,
                0,
                0,
                None,
            );
            let _ = EnableTraceEx2(
                session_handle,
                &DXGKRNL_PROVIDER_GUID,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                TRACE_LEVEL_VERBOSE as u8,
                0x40,
                0,
                0,
                None,
            );
        }

        let running = Arc::new(AtomicBool::new(true));
        let running_bg = running.clone();

        std::thread::spawn(move || {
            let mut session_name_mut = session_w;
            let mut logfile = EVENT_TRACE_LOGFILEW::default();
            logfile.LoggerName = PWSTR(session_name_mut.as_mut_ptr());
            logfile.Anonymous1.ProcessTraceMode =
                PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
            logfile.Anonymous2.EventRecordCallback = Some(etw_event_callback);

            let trace_handle: PROCESSTRACE_HANDLE = unsafe { OpenTraceW(&mut logfile) };
            if trace_handle.Value != u64::MAX {
                let handles = [trace_handle];
                let _ = unsafe { ProcessTrace(&handles, None, None) };
                let _ = unsafe { CloseTrace(trace_handle) };
            }
            running_bg.store(false, Ordering::Relaxed);
        });

        Ok(Self {
            session_handle,
            running,
        })
    }

    fn current_fps(&self) -> (Option<u32>, Option<String>) {
        let now = Instant::now();
        let cutoff = Duration::from_secs(1);

        let fg_pid = unsafe {
            let hwnd = GetForegroundWindow();
            let mut pid = 0u32;
            if !hwnd.0.is_null() {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            pid
        };

        let Ok(mut buckets) = fps_store().lock() else {
            return (None, None);
        };

        let b = &mut *buckets;
        for map in [&mut b.dx_frames, &mut b.krnl_frames] {
            map.retain(|_, q| {
                while q.front().is_some_and(|t| now.duration_since(*t) > cutoff) {
                    q.pop_front();
                }
                !q.is_empty()
            });
        }

        let pick_from = |map: &HashMap<u32, VecDeque<Instant>>| -> Option<(u32, Option<String>)> {
            if fg_pid != 0 {
                if let Some(q) = map.get(&fg_pid) {
                    if !q.is_empty() {
                        return Some((q.len() as u32, process_name_by_pid(fg_pid)));
                    }
                }
            }
            let mut best: Option<(u32, Option<String>)> = None;
            for (&pid, q) in map {
                let fps = q.len() as u32;
                if fps == 0 {
                    continue;
                }
                let pname = process_name_by_pid(pid);
                let is_dwm = pname
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case("dwm.exe"));
                if !is_dwm && best.as_ref().is_none_or(|b| fps > b.0) {
                    best = Some((fps, pname));
                }
            }
            if best.is_some() {
                return best;
            }
            map.iter()
                .max_by_key(|(_, q)| q.len())
                .map(|(&pid, q)| (q.len() as u32, process_name_by_pid(pid)))
        };

        if let Some((fps, pname)) = pick_from(&buckets.dx_frames) {
            return (Some(fps), pname);
        }
        if let Some((fps, pname)) = pick_from(&buckets.krnl_frames) {
            return (Some(fps), pname);
        }

        (Some(0), None)
    }
}

impl Drop for EtwFpsTracker {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        let session_w: Vec<u16> = ETW_SESSION_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut buf = build_etw_properties(&session_w);
        let props = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
        unsafe {
            let _ = ControlTraceW(
                self.session_handle,
                PCWSTR::null(),
                props,
                EVENT_TRACE_CONTROL_STOP,
            );
        }
    }
}

fn stop_etw_session_by_name(session_w: &[u16]) {
    let mut buf = build_etw_properties(session_w);
    let props = buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
    unsafe {
        let _ = ControlTraceW(
            CONTROLTRACE_HANDLE::default(),
            PCWSTR(session_w.as_ptr()),
            props,
            EVENT_TRACE_CONTROL_STOP,
        );
    }
}

fn build_etw_properties(session_w: &[u16]) -> Vec<u8> {
    let header_size = std::mem::size_of::<EVENT_TRACE_PROPERTIES>();
    let name_bytes = session_w.len() * std::mem::size_of::<u16>();
    let total_size = header_size + name_bytes + 64;
    let mut buf = vec![0u8; total_size];

    let props = unsafe { &mut *(buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES) };
    props.Wnode.BufferSize = total_size as u32;
    props.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
    props.Wnode.ClientContext = 1; // QPC high-resolution timer
    props.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
    props.BufferSize = 64;
    props.MinimumBuffers = 4;
    props.MaximumBuffers = 16;
    props.FlushTimer = 1;
    props.LoggerNameOffset = header_size as u32;
    buf
}

fn process_name_by_pid(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Some(
            full.rsplit('\\')
                .next()
                .unwrap_or(&full)
                .to_string(),
        )
    }
}
