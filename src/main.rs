#![cfg_attr(windows, windows_subsystem = "windows")] // no console window at login

use axum::{extract::State, response::Html, routing::get, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{atomic::{AtomicU32, Ordering}, Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const TAG: &str = "auto-compress";
const PART: &str = ".ac-part.mp4";
#[cfg(unix)]
const ENCODERS: &[&str] = &["libsvtav1", "libx265", "av1_vaapi", "hevc_vaapi"];
#[cfg(windows)]
const ENCODERS: &[&str] = &["libsvtav1", "libx265"];

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct Config {
    dirs: Vec<String>,
    prefix: String, // "*" = every .mp4
    recursive: bool, // also look inside subfolders of dirs
    encoder: String,
    quality: u32,
    preset: String,
    max_cpu: f32,      // % CPU used by everything except our ffmpeg
    max_gpu: f32,      // % from amdgpu gpu_busy_percent
    games: Vec<String>, // substrings of a process name or exe path that mean "game running"
    ignore: Vec<String>, // ...unless it also contains one of these (Steam runtime / Wine plumbing)
    resume_after: u64, // seconds of calm before (re)starting
    min_age: u64,      // skip files modified more recently than this (still being written)
    paused: bool,
    port: u16,
    bind: String,  // 0.0.0.0 to reach the UI from other devices; then a token is required
    token: String, // when set, every request needs it (?token=… once, then a cookie)
}

impl Default for Config {
    fn default() -> Self {
        let h = home();
        Config {
            dirs: vec![format!("{h}/Videos")], // gpu-screen-recorder's default; install.sh asks for the real ones
            prefix: if cfg!(windows) { "Replay" } else { "Replay_" }.into(), // OBS: "Replay 2026-…", gsr: "Replay_…"
            recursive: false,
            encoder: "libsvtav1".into(),
            quality: 38, // benchmarked on CS2 1440p60: ~10 Mbps, VMAF ~95.5 (vs 30 Mbps source)
            preset: "6".into(),
            max_cpu: 40.0,
            max_gpu: 40.0,
            // Windows finds games via Steam's RunningAppID and fullscreen windows; these patterns are extra (paths use '/')
            games: if cfg!(windows) { vec![] } else { vec!["steamapps/common".into(), ".exe".into()] },
            // always-on Steam apps that would otherwise count as a running game
            ignore: if cfg!(windows) { ["Wallpaper Engine", "OBS Studio", "Lossless Scaling"].map(String::from).to_vec() } else { [
                "SteamLinuxRuntime", "srt-bwrap", "pressure-vessel", "steam.exe", "services.exe", "winedevice.exe",
                "plugplay.exe", "svchost.exe", "lsass.exe", "explorer.exe", "rpcss.exe", "tabtip.exe", "xalia.exe",
                "rundll32.exe", "conhost.exe", "start.exe", "winedbg.exe", "steamwebhelper.exe",
            ]
            .map(String::from)
            .to_vec() },
            resume_after: 30,
            min_age: 120,
            paused: true, // first run waits for the user to check settings before touching originals
            port: 8787,
            bind: "127.0.0.1".into(),
            token: String::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Entry {
    path: String,
    ok: bool,
    orig: u64,
    new: u64,
    secs: u64,
    at: u64,
    msg: String,
}

#[derive(Serialize, Clone, Default)]
struct Job {
    file: String,
    size: u64,
    duration: f64,
    done: f64,
    speed: String,
    out_size: u64,
    started: u64,
}

#[derive(Serialize)]
struct Disk {
    dirs: Vec<String>,
    free: u64,
    total: u64,
}

#[derive(Serialize, Default)]
struct Status {
    state: String,
    reason: String,
    busy: Option<String>,
    job: Option<Job>,
    cpu_other: f32,
    gpu: f32,
    game: Option<String>,
    game_key: Option<String>, // what the UI's "not a game" button adds to the ignore list
    disks: Vec<Disk>,
    queue_count: usize,
    queue_bytes: u64,
}

struct App {
    cfg: Mutex<Config>,
    st: Mutex<Status>,
    hist: Mutex<Vec<Entry>>,
    ff_pid: AtomicU32,
}

fn home() -> String {
    std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_else(|_| "/".into())
}
fn cfg_path() -> PathBuf {
    PathBuf::from(home()).join(".config/auto-compress/config.json")
}
fn hist_path() -> PathBuf {
    PathBuf::from(home()).join(".local/state/auto-compress/history.json")
}
fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn load<T: for<'a> Deserialize<'a> + Default>(p: &Path) -> T {
    fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}
fn save<T: Serialize>(p: &Path, v: &T) {
    let _ = fs::create_dir_all(p.parent().unwrap());
    let tmp = p.with_extension("tmp");
    if fs::write(&tmp, serde_json::to_vec_pretty(v).unwrap()).is_ok() {
        let _ = fs::rename(tmp, p);
    }
}

// ---------- system load ----------

#[cfg(unix)]
fn cpu_ticks() -> (u64, u64) {
    let s = fs::read_to_string("/proc/stat").unwrap_or_default();
    let v: Vec<u64> = s.lines().next().unwrap_or("").split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    let total: u64 = v.iter().take(8).sum();
    let idle = v.get(3).unwrap_or(&0) + v.get(4).unwrap_or(&0);
    (total - idle, total)
}

#[cfg(unix)]
fn pid_ticks(pid: u32) -> u64 {
    parse_pid_ticks(&fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default())
}

/// utime+stime from /proc/<pid>/stat; comm may contain spaces/parens so split after the last ')'.
#[cfg(unix)]
fn parse_pid_ticks(stat: &str) -> u64 {
    let rest = stat.rsplit_once(')').map(|x| x.1).unwrap_or("");
    let f: Vec<&str> = rest.split_whitespace().collect();
    f.get(11).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0) + f.get(12).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0)
}

#[cfg(unix)]
fn gpu_busy() -> f32 {
    let mut m = 0f32;
    if let Ok(rd) = fs::read_dir("/sys/class/drm") {
        for e in rd.flatten() {
            if let Ok(s) = fs::read_to_string(e.path().join("device/gpu_busy_percent")) {
                m = m.max(s.trim().parse().unwrap_or(0.0));
            }
        }
    }
    m
}

/// (label for the UI, key to put in the ignore list)
#[cfg(unix)]
fn game_running(pats: &[String], ignore: &[String]) -> Option<(String, String)> {
    let me = std::process::id().to_string();
    for e in fs::read_dir("/proc").ok()?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.bytes().all(|b| b.is_ascii_digit()) || name == me {
            continue;
        }
        let comm = fs::read_to_string(e.path().join("comm")).unwrap_or_default();
        // Steam keeps `reaper SteamLaunch AppId=..` alive for exactly as long as any game (native or Proton) runs
        if comm.trim() == "reaper" {
            let cmd = fs::read(e.path().join("cmdline")).map(|b| String::from_utf8_lossy(&b).replace('\0', " ")).unwrap_or_default();
            let name = steam_game_name(&cmd);
            if cmd.contains("SteamLaunch") && !ignore.contains(&name) {
                return Some((format!("{name} (steam)"), name));
            }
        }
        let exe = fs::read_link(e.path().join("exe")).map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
        let hay = format!("{} {}", comm.trim(), exe);
        if ignore.iter().any(|i| hay.contains(i.as_str())) {
            continue;
        }
        if let Some(p) = pats.iter().find(|p| hay.contains(p.as_str())) {
            // an excluded Steam game's own processes carry its folder name in their cmdline
            let cmd = fs::read(e.path().join("cmdline")).map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
            if ignore.iter().any(|i| cmd.contains(i.as_str())) {
                continue;
            }
            return Some((format!("{} ({p})", comm.trim()), comm.trim().to_string()));
        }
    }
    None
}

/// "Antimatter Dimensions" out of the reaper cmdline, skipping Steam runtime / Proton folders.
fn steam_game_name(cmd: &str) -> String {
    cmd.split("steamapps/common/")
        .skip(1)
        .filter_map(|s| s.split('/').next())
        .find(|n| !n.starts_with("SteamLinuxRuntime") && !n.starts_with("Proton"))
        .map(String::from)
        .unwrap_or_else(|| "steam game".into())
}

#[cfg(unix)]
fn disk(p: &str) -> (u64, u64) {
    let Ok(c) = std::ffi::CString::new(p) else { return (0, 0) };
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return (0, 0);
    }
    (s.f_bavail as u64 * s.f_frsize as u64, s.f_blocks as u64 * s.f_frsize as u64)
}

fn monitor(app: Arc<App>) {
    let (mut pb, mut pt) = cpu_ticks();
    let mut last_pid = 0;
    let mut pf = 0;
    let mut calm_since = Instant::now();
    loop {
        thread::sleep(Duration::from_secs(2));
        let cfg = app.cfg.lock().unwrap().clone();
        let (b, t) = cpu_ticks();
        let pid = app.ff_pid.load(Ordering::Relaxed);
        let f = if pid == 0 { 0 } else { pid_ticks(pid) };
        if pid != last_pid {
            pf = f;
            last_pid = pid;
        }
        let dt = (t - pt).max(1) as f32;
        let other = ((b - pb) as f32 - f.saturating_sub(pf) as f32).max(0.0) / dt * 100.0;
        (pb, pt, pf) = (b, t, f);
        // shortcut: with a *_vaapi encoder our own encode may show up in gpu_busy_percent; only an issue if it self-throttles
        let gpu = gpu_busy();
        let (game, game_key) = game_running(&cfg.games, &cfg.ignore).unzip();
        let reason = if let Some(g) = &game {
            Some(format!("game running: {g}"))
        } else if other > cfg.max_cpu {
            Some(format!("cpu {other:.0}% > {:.0}%", cfg.max_cpu))
        } else if gpu > cfg.max_gpu {
            Some(format!("gpu {gpu:.0}% > {:.0}%", cfg.max_gpu))
        } else {
            None
        };
        let busy = match reason {
            Some(r) => {
                calm_since = Instant::now();
                Some(r)
            }
            None => {
                let left = cfg.resume_after.saturating_sub(calm_since.elapsed().as_secs());
                (left > 0).then(|| format!("cooling down, {left}s"))
            }
        };
        // one entry per filesystem the watched folders live on
        let mut disks: Vec<(u64, Disk)> = vec![];
        for d in &cfg.dirs {
            #[cfg(unix)]
            let Ok(dev) = fs::metadata(d).map(|m| std::os::unix::fs::MetadataExt::dev(&m)) else { continue };
            #[cfg(windows)] // shortcut: groups by drive letter, UNC shares all land in one bucket
            let Some(dev) = fs::metadata(d).ok().and(d.chars().next()).map(|c| c.to_ascii_uppercase() as u64) else { continue };
            let short = d.replacen(&home(), "~", 1);
            match disks.iter_mut().find(|x| x.0 == dev) {
                Some(x) => x.1.dirs.push(short),
                None => {
                    let (free, total) = disk(d);
                    disks.push((dev, Disk { dirs: vec![short], free, total }));
                }
            }
        }
        let mut st = app.st.lock().unwrap();
        (st.cpu_other, st.gpu, st.game, st.game_key, st.busy) = (other, gpu, game, game_key, busy);
        st.disks = disks.into_iter().map(|x| x.1).collect();
    }
}

// ---------- files ----------

/// Files in dirs, and in their subfolders when recursive (symlinked folders are not followed, so no loops).
fn walk(dirs: &[String], recursive: bool) -> Vec<fs::DirEntry> {
    let mut todo: Vec<PathBuf> = dirs.iter().map(PathBuf::from).collect();
    let mut out = vec![];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => {
                    if recursive {
                        todo.push(e.path())
                    }
                }
                Ok(_) => out.push(e),
                Err(_) => {}
            }
        }
    }
    out
}

fn candidates(cfg: &Config, hist: &[Entry]) -> Vec<(PathBuf, u64)> {
    let mut out = vec![];
    for e in walk(&cfg.dirs, cfg.recursive) {
        let name = e.file_name().to_string_lossy().to_string();
        if !(cfg.prefix == "*" || name.starts_with(&cfg.prefix)) || !name.to_lowercase().ends_with(".mp4") {
            continue;
        }
        let Ok(m) = e.metadata() else { continue };
        let age = m.modified().ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()).unwrap_or(0);
        if !m.is_file() || age < cfg.min_age {
            continue;
        }
        let p = e.path();
        let ps = p.to_string_lossy();
        // done once ok; a failure is retried only if the file changed size
        if hist.iter().any(|h| h.path == ps && (h.ok || h.orig == m.len())) {
            continue;
        }
        out.push((p, m.len()));
    }
    out.sort_by_key(|(p, _)| fs::metadata(p).and_then(|m| m.modified()).ok());
    out
}

/// (duration seconds, already tagged by us)
fn probe(p: &Path) -> Result<(f64, bool), String> {
    let o = hidden("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration:format_tags=comment", "-of", "json"])
        .arg(p)
        .output()
        .map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_slice(&o.stdout).map_err(|_| String::from_utf8_lossy(&o.stderr).to_string())?;
    let d = v["format"]["duration"].as_str().and_then(|s| s.parse().ok()).ok_or("no duration")?;
    Ok((d, v["format"]["tags"]["comment"].as_str() == Some(TAG)))
}

fn verify(src_dur: f64, out_dur: f64, src_size: u64, out_size: u64) -> Result<(), String> {
    if (src_dur - out_dur).abs() > (src_dur * 0.01).max(1.0) {
        return Err(format!("duration mismatch {src_dur:.1}s vs {out_dur:.1}s"));
    }
    if out_size == 0 || out_size >= src_size {
        return Err(format!("not smaller ({out_size} >= {src_size} bytes)"));
    }
    Ok(())
}

fn vaapi_device() -> String {
    // prefer the AMD card, else any render node
    (128..136)
        .map(|n| format!("/dev/dri/renderD{n}"))
        .filter(|d| Path::new(d).exists())
        .max_by_key(|d| fs::read_to_string(format!("/sys/class/drm/{}/device/vendor", &d[9..])).map(|v| v.trim() == "0x1002").unwrap_or(false))
        .unwrap_or_else(|| "/dev/dri/renderD128".into())
}

#[cfg(unix)]
/// ananicy-cpp (CachyOS) forces processes named "ffmpeg" to nice 9; a differently named symlink keeps our nice 19.
fn ffmpeg_link() -> String {
    let link = hist_path().with_file_name("ac-ffmpeg");
    let real = std::env::var("PATH").unwrap_or_default().split(':').map(|d| Path::new(d).join("ffmpeg")).find(|p| p.exists());
    if let Some(real) = real {
        let _ = fs::create_dir_all(link.parent().unwrap());
        let _ = fs::remove_file(&link);
        let _ = std::os::unix::fs::symlink(real, &link);
    }
    if link.exists() { link.to_string_lossy().into() } else { "ffmpeg".into() }
}

fn ffmpeg_args(cfg: &Config, src: &Path, out: &Path) -> Vec<String> {
    let q = cfg.quality.to_string();
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-progress", "pipe:1", "-nostats"]
        .map(String::from)
        .to_vec();
    let vaapi = cfg.encoder.ends_with("_vaapi");
    if vaapi {
        a.extend(["-vaapi_device".into(), vaapi_device()]);
    }
    a.extend(["-i".into(), src.to_string_lossy().into()]);
    // passthrough: replays are VFR; letting the mp4 muxer force CFR dup/drops frames
    a.extend(["-map", "0:v:0", "-map", "0:a?", "-map_metadata", "0", "-fps_mode", "passthrough", "-g", "300", "-c:a", "copy", "-c:v"].map(String::from));
    a.push(cfg.encoder.clone());
    if vaapi {
        a.extend(["-vf", "format=nv12,hwupload", "-rc_mode", "CQP", "-global_quality", &q].map(String::from));
    } else {
        a.extend(["-preset", &cfg.preset, "-crf", &q, "-pix_fmt", "yuv420p10le"].map(String::from));
    }
    if cfg.encoder.starts_with("hevc") || cfg.encoder == "libx265" {
        a.extend(["-tag:v", "hvc1"].map(String::from));
    }
    if cfg.encoder == "libx265" {
        a.extend(["-x265-params", "log-level=error"].map(String::from));
    }
    a.extend(["-metadata".into(), format!("comment={TAG}"), "-movflags".into(), "+faststart".into(), out.to_string_lossy().into()]);
    a
}

/// A command that never flashes a console window on Windows.
fn hidden(name: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(name);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000); // CREATE_NO_WINDOW
    c
}

/// ffmpeg at the lowest CPU (and on Linux IO) priority; the encoder args are appended by the caller.
fn ff_command() -> Command {
    #[cfg(unix)]
    {
        let mut c = Command::new("nice");
        c.args(["-n", "19", "ionice", "-c3", "chrt", "-i", "0", &ffmpeg_link()]);
        c
    }
    #[cfg(windows)]
    {
        let mut c = Command::new("ffmpeg");
        std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000 | 0x40); // CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS
        c
    }
}

fn freeze(child: &std::process::Child, stop: bool) {
    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as i32, if stop { libc::SIGSTOP } else { libc::SIGCONT });
    }
    #[cfg(windows)]
    win::freeze(std::os::windows::io::AsRawHandle::as_raw_handle(child), stop);
}

fn random_hex() -> String {
    let mut b = [0u8; 16];
    #[cfg(unix)]
    fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).expect("urandom");
    #[cfg(windows)]
    win::random(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn record(app: &App, e: Entry) {
    let mut h = app.hist.lock().unwrap();
    h.push(e);
    save(&hist_path(), &*h);
}

fn set_state(app: &App, state: &str, reason: &str) {
    let mut st = app.st.lock().unwrap();
    st.state = state.into();
    st.reason = reason.into();
}

fn encode(app: &Arc<App>, cfg: &Config, src: &Path, size: u64, dur: f64) -> Result<(u64, u64), String> {
    let name = src.file_name().unwrap().to_string_lossy().to_string();
    let tmp = src.with_file_name(format!(".{name}{PART}"));
    let mut child = ff_command()
        .args(ffmpeg_args(cfg, src, &tmp))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let pid = child.id();
    app.ff_pid.store(pid, Ordering::Relaxed);
    app.st.lock().unwrap().job = Some(Job { file: src.to_string_lossy().into(), size, duration: dur, started: now(), ..Default::default() });

    let out = child.stdout.take().unwrap();
    let a2 = app.clone();
    let reader = thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let Some((k, v)) = line.split_once('=') else { continue };
            let mut st = a2.st.lock().unwrap();
            let Some(j) = st.job.as_mut() else { continue };
            match k {
                "out_time_us" => j.done = v.parse::<f64>().unwrap_or(0.0).max(0.0) / 1e6,
                "speed" => j.speed = v.trim().into(),
                "total_size" => j.out_size = v.parse().unwrap_or(0),
                _ => {}
            }
        }
    });
    let mut err = child.stderr.take().unwrap();
    let err_reader = thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });

    let mut stopped = false;
    let mut active = Duration::ZERO; // time actually encoding, not frozen, so queue ETA isn't skewed by gaming sessions
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        let paused = app.cfg.lock().unwrap().paused;
        let busy = app.st.lock().unwrap().busy.clone();
        let want_stop = paused || busy.is_some();
        if want_stop != stopped {
            freeze(&child, want_stop);
            stopped = want_stop;
        }
        match (paused, busy) {
            (true, _) => set_state(app, "paused", "paused by you, encode frozen"),
            (_, Some(b)) => set_state(app, "throttled", &b),
            _ => set_state(app, "encoding", ""),
        }
        thread::sleep(Duration::from_millis(500));
        if !stopped {
            active += Duration::from_millis(500);
        }
    };
    app.ff_pid.store(0, Ordering::Relaxed);
    let _ = reader.join();
    let stderr = err_reader.join().unwrap_or_default();
    app.st.lock().unwrap().job = None;

    let result = (|| {
        if !status.success() {
            return Err(format!("ffmpeg failed: {}", stderr.lines().rev().take(3).collect::<Vec<_>>().join(" | ")));
        }
        let (odur, _) = probe(&tmp)?;
        let osize = fs::metadata(&tmp).map_err(|e| e.to_string())?.len();
        verify(dur, odur, size, osize)?;
        // source must be untouched since we started
        if fs::metadata(src).map(|m| m.len()).unwrap_or(0) != size {
            return Err("source changed during encode".into());
        }
        let mtime = fs::metadata(src).and_then(|m| m.modified()).map_err(|e| e.to_string())?;
        let f = fs::File::options().write(true).open(&tmp).map_err(|e| e.to_string())?;
        let _ = f.set_modified(mtime); // keep the original date so folders still sort right
        fs::rename(&tmp, src).map_err(|e| e.to_string())?; // atomic replace = original deleted only now
        Ok((osize, active.as_secs()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn worker(app: Arc<App>) {
    // leftovers from a crash / shutdown mid-encode
    let cfg = app.cfg.lock().unwrap().clone();
    for e in walk(&cfg.dirs, cfg.recursive) {
        if e.file_name().to_string_lossy().ends_with(PART) {
            let _ = fs::remove_file(e.path());
        }
    }
    loop {
        let cfg = app.cfg.lock().unwrap().clone();
        let cands = candidates(&cfg, &app.hist.lock().unwrap());
        {
            let mut st = app.st.lock().unwrap();
            st.queue_count = cands.len();
            st.queue_bytes = cands.iter().map(|c| c.1).sum();
        }
        if cfg.paused {
            set_state(&app, "paused", "press START");
            thread::sleep(Duration::from_secs(1));
            continue;
        }
        let Some((src, size)) = cands.into_iter().next() else {
            set_state(&app, "idle", "nothing to compress");
            thread::sleep(Duration::from_secs(5));
            continue;
        };
        let busy = app.st.lock().unwrap().busy.clone(); // own statement: an if-let scrutinee would hold the lock into set_state
        if let Some(b) = busy {
            set_state(&app, "waiting", &b);
            thread::sleep(Duration::from_secs(1));
            continue;
        }
        let ps = src.to_string_lossy().to_string();
        let fail = |msg: String| record(&app, Entry { path: ps.clone(), ok: false, orig: size, new: 0, secs: 0, at: now(), msg });
        let dur = match probe(&src) {
            Err(e) => {
                fail(format!("probe: {e}"));
                continue;
            }
            Ok((_, true)) => {
                record(&app, Entry { path: ps, ok: true, orig: size, new: size, secs: 0, at: now(), msg: "already compressed".into() });
                continue;
            }
            Ok((d, false)) => d,
        };
        if disk(&src.parent().unwrap().to_string_lossy()).0 < size + (1 << 30) {
            set_state(&app, "waiting", "not enough free disk for a temp copy");
            thread::sleep(Duration::from_secs(30));
            continue;
        }
        set_state(&app, "encoding", "");
        match encode(&app, &cfg, &src, size, dur) {
            Ok((new, secs)) => record(&app, Entry { path: ps, ok: true, orig: size, new, secs, at: now(), msg: cfg.encoder.clone() }),
            Err(e) => fail(e),
        }
    }
}

// ---------- web ----------

async fn status(State(app): State<Arc<App>>) -> Json<Value> {
    let cfg = app.cfg.lock().unwrap().clone();
    let h = app.hist.lock().unwrap();
    let done: Vec<_> = h.iter().filter(|e| e.ok && e.new < e.orig).collect();
    let saved: u64 = done.iter().map(|e| e.orig - e.new).sum();
    let recent: Vec<_> = h.iter().rev().take(100).cloned().collect();
    let st = app.st.lock().unwrap();
    Json(json!({ "status": &*st, "config": cfg, "history": recent, "done": done.len(), "saved": saved, "encoders": ENCODERS }))
}

async fn set_config(State(app): State<Arc<App>>, Json(mut c): Json<Config>) -> Result<Json<Value>, (axum::http::StatusCode, String)> {
    let bad = |m: &str| Err((axum::http::StatusCode::BAD_REQUEST, m.to_string()));
    if !ENCODERS.contains(&c.encoder.as_str()) {
        return bad("unknown encoder");
    }
    if c.quality > 255 || c.prefix.is_empty() || c.dirs.is_empty() {
        return bad("quality must be 0-255, prefix and dirs must be set");
    }
    if !c.preset.chars().all(|ch| ch.is_ascii_alphanumeric()) {
        return bad("preset must be alphanumeric");
    }
    c.games.retain(|g| !g.trim().is_empty());
    c.ignore.retain(|g| !g.trim().is_empty());
    c.dirs.retain(|d| !d.trim().is_empty());
    let old = app.cfg.lock().unwrap().clone();
    // network settings need a restart and the UI must not be able to drop its own auth
    (c.port, c.bind, c.token) = (old.port, old.bind, old.token);
    save(&cfg_path(), &c);
    *app.cfg.lock().unwrap() = c;
    Ok(Json(json!({"ok": true})))
}

fn token_ok(want: &str, req: &axum::extract::Request) -> (bool, bool) {
    let eq = |got: &str| got.len() == want.len() && got.bytes().zip(want.bytes()).fold(0, |a, (x, y)| a | (x ^ y)) == 0;
    let q = req.uri().query().unwrap_or("").split('&').any(|kv| kv.strip_prefix("token=").is_some_and(eq));
    let c = req.headers().get_all("cookie").iter().filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';')).any(|kv| kv.trim().strip_prefix("ac_token=").is_some_and(eq));
    (q || c, q)
}

async fn auth(State(app): State<Arc<App>>, req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    use axum::response::IntoResponse;
    let want = app.cfg.lock().unwrap().token.clone();
    if want.is_empty() {
        return next.run(req).await;
    }
    match token_ok(&want, &req) {
        (false, _) => (axum::http::StatusCode::UNAUTHORIZED, "open the link with ?token=… from the config / journal").into_response(),
        (true, false) => next.run(req).await,
        (true, true) => {
            let mut r = next.run(req).await;
            let c = format!("ac_token={want}; Max-Age=31536000; Path=/; HttpOnly; SameSite=Strict");
            r.headers_mut().insert("set-cookie", c.parse().unwrap());
            r
        }
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let mut cfg: Config = if cfg_path().exists() { load(&cfg_path()) } else { Config::default() };
    // the first Windows build defaulted to this, which matches always-on Steam apps (Wallpaper Engine…) and blocked everything
    if cfg!(windows) && cfg.games == ["steamapps/common"] {
        cfg.games.clear();
    }
    let remote = cfg.bind.parse::<std::net::IpAddr>().map_or(true, |ip| !ip.is_loopback());
    if remote && cfg.token.is_empty() {
        cfg.token = random_hex();
    }
    save(&cfg_path(), &cfg);
    let (port, bind) = (cfg.port, cfg.bind.clone());
    let tq = if cfg.token.is_empty() { String::new() } else { format!("/?token={}", cfg.token) };
    let app = Arc::new(App {
        cfg: Mutex::new(cfg),
        st: Mutex::new(Status::default()),
        hist: Mutex::new(load(&hist_path())),
        ff_pid: AtomicU32::new(0),
    });
    let (a1, a2) = (app.clone(), app.clone());
    thread::spawn(move || monitor(a1));
    thread::spawn(move || worker(a2));
    let r = Router::new()
        .route("/", get(|| async { Html(include_str!("index.html")) }))
        .route("/api/status", get(status))
        .route("/api/config", axum::routing::post(set_config))
        .layer(axum::middleware::from_fn_with_state(app.clone(), auth))
        .with_state(app);
    let l = tokio::net::TcpListener::bind((bind.as_str(), port)).await.expect("bind port");
    println!("auto-compress UI on http://{bind}:{port}{tq}");
    axum::serve(l, r).await.unwrap();
}

#[cfg(windows)]
use win::{cpu_ticks, disk, game_running, gpu_busy, pid_ticks};

#[cfg(windows)]
mod win;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn pid_ticks_with_weird_comm() {
        let s = "123 (my (game) x) S 1 2 3 4 5 6 7 8 9 10 111 222 0 0 20 0";
        assert_eq!(parse_pid_ticks(s), 333);
    }

    #[test]
    fn steam_name() {
        let c = "reaper SteamLaunch AppId=1 -- /x/steamapps/common/SteamLinuxRuntime_4/_v2-entry-point -- /y/steamapps/common/Antimatter Dimensions/AD.exe";
        assert_eq!(steam_game_name(c), "Antimatter Dimensions");
        assert_eq!(steam_game_name("reaper SteamLaunch AppId=1"), "steam game");
        assert_eq!(steam_game_name(&r"D:\SteamLibrary\steamapps\common\Hades II\Ship\Hades2.exe".replace('\\', "/")), "Hades II");
    }

    #[test]
    fn token_check() {
        let req = |uri: &str, cookie: &str| axum::http::Request::builder().uri(uri).header("cookie", cookie).body(axum::body::Body::empty()).unwrap();
        assert_eq!(token_ok("abc", &req("/?token=abc", "")), (true, true));
        assert_eq!(token_ok("abc", &req("/api/status", "x=1; ac_token=abc")), (true, false));
        assert_eq!(token_ok("abc", &req("/?token=abd", "ac_token=ab")), (false, false));
        assert_eq!(token_ok("abc", &req("/?token=", "")), (false, false));
    }

    #[test]
    fn walk_subfolders() {
        let root = std::env::temp_dir().join(format!("ac-walk-{}", std::process::id()));
        fs::create_dir_all(root.join("Game/clips")).unwrap();
        fs::write(root.join("a.mp4"), "").unwrap();
        fs::write(root.join("Game/clips/b.mp4"), "").unwrap();
        let names = |r| {
            let mut v: Vec<String> = walk(&[root.to_string_lossy().into()], r).iter().map(|e| e.file_name().to_string_lossy().into()).collect();
            v.sort();
            v
        };
        assert_eq!(names(false), ["a.mp4"]);
        assert_eq!(names(true), ["a.mp4", "b.mp4"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_rules() {
        assert!(verify(61.0, 61.3, 1000, 200).is_ok());
        assert!(verify(61.0, 55.0, 1000, 200).is_err());
        assert!(verify(61.0, 61.0, 1000, 1000).is_err());
        assert!(verify(61.0, 61.0, 1000, 0).is_err());
    }
}
