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
        items.iter().filter(|i| i.status == 0).map(|i| i.value).sum::<f64>().min(100.0) as f32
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

/// (label for the UI, key to put in the ignore list); paths use '/' so the Linux patterns apply.
pub fn game_running(pats: &[String], ignore: &[String]) -> Option<(String, String)> {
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
