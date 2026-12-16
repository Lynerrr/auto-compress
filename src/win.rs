//! Windows versions of the Linux /proc, /sys, statvfs and SIGSTOP bits in main.rs.
//! Raw kernel32/ntdll/pdh/bcrypt calls: stable ABI, no extra crate.
use std::{ffi::c_void, sync::OnceLock};

type H = *mut c_void;

#[repr(C)]
struct ProcEntry {
    size: u32,
    usage: u32,
    pid: u32,
    heap: usize,
    module: u32,
    threads: u32,
    ppid: u32,
    pri: i32,
    flags: u32,
    exe: [u16; 260],
}

#[repr(C)]
struct PdhItem {
    name: *mut u16,
    status: u32,
    value: f64,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetSystemTimes(idle: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    fn GetProcessTimes(h: H, create: *mut u64, exit: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> H;
    fn QueryFullProcessImageNameW(h: H, flags: u32, buf: *mut u16, size: *mut u32) -> i32;
    fn CloseHandle(h: H) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> H;
    fn Process32FirstW(h: H, e: *mut ProcEntry) -> i32;
    fn Process32NextW(h: H, e: *mut ProcEntry) -> i32;
    fn GetDiskFreeSpaceExW(path: *const u16, avail: *mut u64, total: *mut u64, free: *mut u64) -> i32;
}
#[repr(C)]
#[derive(Default)]
struct Rect {
    l: i32,
    t: i32,
    r: i32,
    b: i32,
}

#[repr(C)]
#[derive(Default)]
struct MonitorInfo {
    size: u32,
    monitor: Rect,
    work: Rect,
    flags: u32,
}

#[link(name = "user32")]
extern "system" {
    fn GetForegroundWindow() -> H;
    fn GetShellWindow() -> H;
    fn GetWindowRect(h: H, r: *mut Rect) -> i32;
    fn MonitorFromWindow(h: H, flags: u32) -> H;
    fn GetMonitorInfoW(m: H, i: *mut MonitorInfo) -> i32;
    fn GetWindowThreadProcessId(h: H, pid: *mut u32) -> u32;
    fn GetClassNameW(h: H, buf: *mut u16, n: i32) -> i32;
    fn SetProcessDPIAware() -> i32;
}
#[link(name = "advapi32")]
extern "system" {
    fn RegGetValueW(key: H, sub: *const u16, val: *const u16, flags: u32, ty: *mut u32, data: *mut c_void, size: *mut u32) -> i32;
}
#[link(name = "ntdll")]
extern "system" {
    fn NtSuspendProcess(h: H) -> i32;
    fn NtResumeProcess(h: H) -> i32;
}
#[link(name = "pdh")]
extern "system" {
    fn PdhOpenQueryW(src: *const u16, user: usize, q: *mut H) -> u32;
    fn PdhAddEnglishCounterW(q: H, path: *const u16, user: usize, c: *mut H) -> u32;
    fn PdhCollectQueryData(q: H) -> u32;
    fn PdhGetFormattedCounterArrayW(c: H, fmt: u32, size: *mut u32, count: *mut u32, items: *mut PdhItem) -> u32;
}
#[link(name = "bcrypt")]
extern "system" {
    fn BCryptGenRandom(alg: H, buf: *mut u8, len: u32, flags: u32) -> i32;
}

const QUERY_LIMITED: u32 = 0x1000; // PROCESS_QUERY_LIMITED_INFORMATION

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// (busy, total) in 100ns units summed over all cores, same shape as /proc/stat.
pub fn cpu_ticks() -> (u64, u64) {
    let (mut i, mut k, mut u) = (0, 0, 0);
    unsafe { GetSystemTimes(&mut i, &mut k, &mut u) };
    (k + u - i, k + u) // kernel time includes idle
}

pub fn pid_ticks(pid: u32) -> u64 {
    unsafe {
        let h = OpenProcess(QUERY_LIMITED, 0, pid);
        if h.is_null() {
            return 0;
        }
        let (mut c, mut e, mut k, mut u) = (0, 0, 0, 0);
        GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u);
        CloseHandle(h);
        k + u
    }
}

/// Sum of 3D engine utilization, the same counter Task Manager shows as "3D".
pub fn gpu_busy() -> f32 {
    // query + counter handles, kept across calls: a rate counter needs the previous sample
    static Q: OnceLock<Option<(usize, usize)>> = OnceLock::new();
    let Some((q, c)) = *Q.get_or_init(|| unsafe {
        let (mut q, mut c): (H, H) = (std::ptr::null_mut(), std::ptr::null_mut());
        let path = wide(r"\GPU Engine(*engtype_3D)\Utilization Percentage");
        (PdhOpenQueryW(std::ptr::null(), 0, &mut q) == 0 && PdhAddEnglishCounterW(q, path.as_ptr(), 0, &mut c) == 0)
            .then_some((q as usize, c as usize))
    }) else {
        return 0.0;
    };
    unsafe {
        PdhCollectQueryData(q as H);
        let (mut size, mut n) = (0u32, 0u32);
        PdhGetFormattedCounterArrayW(c as H, 0x200, &mut size, &mut n, std::ptr::null_mut()); // PDH_FMT_DOUBLE, ask for the size
        if size == 0 {
            return 0.0;
        }
        let mut buf = vec![0u64; (size as usize).div_ceil(8)]; // u64 keeps the f64s aligned
        if PdhGetFormattedCounterArrayW(c as H, 0x200, &mut size, &mut n, buf.as_mut_ptr().cast()) != 0 {
            return 0.0;
        }
        let items = std::slice::from_raw_parts(buf.as_ptr().cast::<PdhItem>(), n as usize);
        let vals = items.iter().filter(|i| i.status == 0 && !i.name.is_null()).map(|i| {
            let len = (0..).take_while(|&k| *i.name.add(k) != 0).count();
            (String::from_utf16_lossy(std::slice::from_raw_parts(i.name, len)), i.value)
        });
        busiest_engine(vals) as f32
    }
}

/// Instances are per process: "pid_123_luid_0x0_0xD1B5_phys_0_eng_0_engtype_3D". Sum per engine (as Task Manager
/// does), then take the busiest, so an iGPU + dGPU pair can't add up past 100%.
fn busiest_engine(vals: impl Iterator<Item = (String, f64)>) -> f64 {
    let mut per: std::collections::HashMap<String, f64> = Default::default();
    for (name, v) in vals {
        let engine = name.split_once("_luid_").map_or(name.clone(), |x| x.1.to_string());
        *per.entry(engine).or_default() += v;
    }
    per.into_values().fold(0.0, f64::max).min(100.0)
}

fn reg_dword(sub: &str, val: &str) -> Option<u32> {
    let (mut d, mut n) = (0u32, 4u32);
    // HKEY_CURRENT_USER, RRF_RT_REG_DWORD
    let r = unsafe { RegGetValueW(0x8000_0001usize as H, wide(sub).as_ptr(), wide(val).as_ptr(), 0x10, std::ptr::null_mut(), (&mut d as *mut u32).cast(), &mut n) };
    (r == 0).then_some(d)
}

fn reg_string(sub: &str, val: &str) -> Option<String> {
    let mut buf = [0u16; 512];
    let mut n = (buf.len() * 2) as u32;
    // HKEY_CURRENT_USER, RRF_RT_REG_SZ
    let r = unsafe { RegGetValueW(0x8000_0001usize as H, wide(sub).as_ptr(), wide(val).as_ptr(), 0x2, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut n) };
    let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
    (r == 0 && len > 0).then(|| String::from_utf16_lossy(&buf[..len]))
}

/// Steam sets RunningAppID while any game (or app) it launched is running.
fn steam_app() -> Option<String> {
    let id = reg_dword(r"Software\Valve\Steam", "RunningAppID").filter(|&id| id != 0)?;
    Some(reg_string(&format!(r"Software\Valve\Steam\Apps\{id}"), "Name").unwrap_or_else(|| format!("steam app {id}")))
}

/// Exe name of the foreground window if it covers its whole monitor (exclusive or borderless fullscreen).
fn fullscreen_app() -> Option<String> {
    unsafe {
        SetProcessDPIAware(); // real pixels, so window and monitor rects compare correctly
        let w = GetForegroundWindow();
        if w.is_null() || w == GetShellWindow() {
            return None;
        }
        let mut cls = [0u16; 64];
        let n = GetClassNameW(w, cls.as_mut_ptr(), 64).max(0) as usize;
        if matches!(String::from_utf16_lossy(&cls[..n]).as_str(), "WorkerW" | "Progman") {
            return None; // the desktop
        }
        let (mut r, mut mi) = (Rect::default(), MonitorInfo { size: std::mem::size_of::<MonitorInfo>() as u32, ..Default::default() });
        if GetWindowRect(w, &mut r) == 0 || GetMonitorInfoW(MonitorFromWindow(w, 2), &mut mi) == 0 {
            return None;
        }
        let m = &mi.monitor;
        if !(r.l <= m.l && r.t <= m.t && r.r >= m.r && r.b >= m.b) {
            return None;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(w, &mut pid);
        let path = image_path(pid);
        Some(path.rsplit(['\\', '/']).next().unwrap_or("fullscreen app").to_string())
    }
}

fn processes() -> Vec<(u32, String)> {
    let mut out = vec![];
    unsafe {
        let snap = CreateToolhelp32Snapshot(2, 0); // TH32CS_SNAPPROCESS
        if snap as isize == -1 {
            return out;
        }
        let mut e: ProcEntry = std::mem::zeroed();
        e.size = std::mem::size_of::<ProcEntry>() as u32;
        let mut ok = Process32FirstW(snap, &mut e);
        while ok != 0 {
            let len = e.exe.iter().position(|&x| x == 0).unwrap_or(260);
            out.push((e.pid, String::from_utf16_lossy(&e.exe[..len])));
            ok = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
    }
    out
}

fn image_path(pid: u32) -> String {
    unsafe {
        let h = OpenProcess(QUERY_LIMITED, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n);
        CloseHandle(h);
        if ok == 0 { String::new() } else { String::from_utf16_lossy(&buf[..n as usize]) }
    }
}

/// (label for the UI, key to put in the ignore list): a Steam game, a fullscreen window, or a process matching
/// the user's patterns (paths use '/' so the Linux patterns apply).
pub fn game_running(pats: &[String], ignore: &[String]) -> Option<(String, String)> {
    let skip = |k: &str| ignore.iter().any(|i| k.contains(i.as_str()));
    if let Some(name) = steam_app().filter(|n| !skip(n)) {
        return Some((format!("{name} (steam)"), name));
    }
    if let Some(exe) = fullscreen_app().filter(|n| !skip(n)) {
        return Some((format!("{exe} (fullscreen)"), exe));
    }
    if pats.is_empty() {
        return None;
    }
    let me = std::process::id();
    for (pid, name) in processes() {
        if pid == me || pid == 0 {
            continue;
        }
        let exe = image_path(pid).replace('\\', "/");
        let hay = format!("{name} {exe}");
        if ignore.iter().any(|i| hay.contains(i.as_str())) {
            continue;
        }
        if let Some(p) = pats.iter().find(|p| hay.contains(p.as_str())) {
            // a Steam game is named by its folder, which also covers its helper exes in the ignore list
            let key = if exe.contains("steamapps/common/") { super::steam_game_name(&exe) } else { name };
            return Some((format!("{key} ({p})"), key));
        }
    }
    None
}

/// (free for us, total) bytes.
pub fn disk(p: &str) -> (u64, u64) {
    let (mut avail, mut total, mut free) = (0, 0, 0);
    if unsafe { GetDiskFreeSpaceExW(wide(p).as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
        return (0, 0);
    }
    (avail, total)
}

pub fn freeze(h: H, stop: bool) {
    unsafe {
        if stop { NtSuspendProcess(h) } else { NtResumeProcess(h) };
    }
}

pub fn random(b: &mut [u8]) {
    let r = unsafe { BCryptGenRandom(std::ptr::null_mut(), b.as_mut_ptr(), b.len() as u32, 2) }; // BCRYPT_USE_SYSTEM_PREFERRED_RNG
    assert_eq!(r, 0, "BCryptGenRandom failed");
}

#[cfg(test)]
mod tests {
    #[test]
    fn gpu_engines() {
        let v = [
            ("pid_1_luid_0x0_0xA_phys_0_eng_0_engtype_3D", 30.0),
            ("pid_2_luid_0x0_0xA_phys_0_eng_0_engtype_3D", 25.0), // same engine: adds up
            ("pid_3_luid_0x0_0xB_phys_0_eng_0_engtype_3D", 40.0), // other GPU: separate
        ];
        assert_eq!(super::busiest_engine(v.iter().map(|(n, x)| (n.to_string(), *x))), 55.0);
        assert_eq!(super::busiest_engine(std::iter::empty()), 0.0);
    }
}
