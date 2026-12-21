//! nrec: command-line test tool for the newrecord recording core.
//!
//!   nrec gpu                             the graphics card and the formats it records
//!   nrec windows                         list windows (title, pid, size)
//!   nrec record [--title TEXT | --pid N] [--icons] [--seconds N] [--out FILE] [--hevc | --av1] [--compact] [--bitrate KBPS] [--cq Q]
//!               [--preset 1-7] [--bframes N] [--bref] [--lookahead N] [--no-saq] [--taq] [--multipass 0-2]
//!               [--keyframe-secs N] [--calm-cq Q] [--10bit | --8bit]
//!               [--fps N] [--height H] [--no-mic] [--no-mix] [--hud-at S [--snapshot FILE] [--hud-wait]]
//!               [--perf [--perf-every S]]
//!       Records the League game window (or the first window whose title contains TEXT, or of process N).
//!       --icons also watches the ability and item icons every frame, as a game does. --cq switches to
//!       constant quality with --bitrate as the peak cap. --compact starts from EncoderConfig::compact
//!       (CQ 35, P2, 3 B-frames as references, temporal AQ, 2 s keyframes, AV1 10-bit, CQ +3 between
//!       Arena rounds); later flags still override it. --calm-cq 0 turns the between-rounds step off.
//!   nrec encode-raw OUT [encoder flags] [--quality-at FILE] < NV12 frames
//!       Encodes raw 1080p NV12 frames with the recorder's encoder; FILE lines "FRAME CQ" change the
//!       constant-quality target at FRAME (as the recorder does between Arena rounds).
//!       --perf prints this process's CPU, memory and context switches every S (60) seconds
//!       from the 10th second on, and per-thread CPU at the end.
//!   nrec recover FILE                    finish a recording that was cut short
//!   nrec library [--root DIR]           list recorded matches and storage use
//!   nrec probe FILE                      track names and lengths
//!   nrec cut SRC FROM TO DST             copy FROM..TO seconds into a new file (no re-encoding)
//!   nrec arenas FOLDER...                name Arena rounds' arenas from the League client's match timeline
//!   nrec hud-test FILE [SECONDS]         open the replay HUD on an MP4 and print this process's RAM and CPU
//!   nrec bench-taps FRAME.bgra [N]       time the HUD-area taps on a 1920x1080 BGRA frame
//!   nrec ult-replay FOLDER... [--ffmpeg PATH] [--fps N]
//!       Runs the ultimate detector over recorded games: the R icon tap from match.mp4 (decoded by
//!       ffmpeg) and the R presses saved in match.json. Prints each cast (press and cooldown start,
//!       "shop" for Arena casts between rounds) and each R cooldown without a press.
//!   nrec bench-api PORT [N]              CPU per HTTPS request to a local stand-in of the Live Client API

use anyhow::{anyhow, bail, Result};
use newrecord_core::league;
use newrecord_core::nvenc::{Codec, EncoderConfig, RateControl};
use newrecord_core::recorder::{AudioConfig, RecordConfig, Recording};
use std::path::PathBuf;
use std::time::{Duration, Instant};

mod perf;

struct Logger;
static LOG_FILE: std::sync::OnceLock<std::sync::Mutex<std::fs::File>> = std::sync::OnceLock::new();

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!("[{}] {}", r.level(), r.args());
            if let Some(f) = LOG_FILE.get() {
                use std::io::Write;
                let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                let _ = writeln!(f.lock().unwrap(), "{unix} [{}] {}", r.level(), r.args());
            }
        }
    }
    fn flush(&self) {}
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn main() -> Result<()> {
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    log::set_logger(&Logger).ok();
    log::set_max_level(log::LevelFilter::Info);
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(p) = arg(&args, "--log") {
        if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = LOG_FILE.set(std::sync::Mutex::new(f));
        }
    }
    match args.first().map(|s| s.as_str()) {
        Some("gpu") => {
            let t = Instant::now();
            println!("{:?} (checked in {} ms)", newrecord_core::encoder::support(), t.elapsed().as_millis());
        }
        Some("windows") => {
            for w in league::list_windows() {
                println!("{:>6}  {:>5}x{:<5} {}", w.pid, w.width, w.height, w.title);
            }
        }
        Some("recover") => {
            let f = args.get(1).ok_or_else(|| anyhow!("file?"))?;
            newrecord_core::mp4::recover(&PathBuf::from(f))?;
            println!("recovered {f}");
        }
        Some("record") => record(&args)?,
        Some("decode-check") => {
            // nrec decode-check FILE [N]: decodes the first N frames through Windows (as the replay HUD does).
            let f = PathBuf::from(args.get(1).ok_or_else(|| anyhow!("file?"))?);
            let n: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(120);
            println!("AV1 playable by Windows: {}", newrecord_core::hud::can_play_av1());
            println!("decoded {} of {n} frames of {}", newrecord_core::hud::decode_check(&f, n)?, f.display());
        }
        Some("encode-raw") => {
            // Encoder tuning: nrec encode-raw OUT [--width W --height H --fps N] [encoder flags] < raw NV12 frames
            let out = PathBuf::from(args.get(1).ok_or_else(|| anyhow!("output file?"))?);
            let mut enc = encoder_args(&args);
            enc.width = arg(&args, "--width").and_then(|s| s.parse().ok()).unwrap_or(enc.width);
            enc.height = arg(&args, "--height").and_then(|s| s.parse().ok()).unwrap_or(enc.height);
            // --quality-at FILE: lines "FRAME CQ" switch the constant-quality target at FRAME.
            let mut quality: Vec<(i64, u8)> = Vec::new();
            if let Some(f) = arg(&args, "--quality-at") {
                for line in std::fs::read_to_string(f)?.lines() {
                    let mut it = line.split_whitespace().map(|x| x.parse::<i64>());
                    if let (Some(Ok(fr)), Some(Ok(q))) = (it.next(), it.next()) {
                        quality.push((fr, q.clamp(1, 63) as u8));
                    }
                }
                quality.sort();
            }
            let t = Instant::now();
            let n = newrecord_core::recorder::encode_raw(&mut std::io::stdin().lock(), enc, &out, &quality)?;
            println!("{n} frames in {:.1} s -> {}", t.elapsed().as_secs_f64(), out.display());
        }
        Some("library") => {
            let root = PathBuf::from(arg(&args, "--root").unwrap_or_else(|| r"E:\videos\League".into()));
            let cfg = newrecord_core::library::StorageConfig::default();
            let entries = newrecord_core::library::list(&root);
            for e in &entries {
                let i = &e.info;
                println!("{}{}  {:.2} GB  {} rounds  {} events  {} clips", if i.favorite { "* " } else { "  " }, e.folder.file_name().unwrap().to_string_lossy(), e.video_bytes as f64 / 1e9, i.rounds.len(), i.events.len(), e.clips.len());
            }
            println!("quota use {:.2} of {:.2} GB", newrecord_core::library::quota_usage(&entries) as f64 / 1e9, cfg.quota_bytes as f64 / 1e9);
            for e in newrecord_core::library::list_deleted(&root, &cfg) {
                println!("  deleted: {}", e.folder.file_name().unwrap().to_string_lossy());
            }
        }
        Some("overlay-test") => {
            // Records ArenaSweats Desktop's overlay state for N seconds into DIR.
            let secs: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
            let dir = PathBuf::from(args.get(2).cloned().unwrap_or_else(|| r"E:\videos\League\_tests".into()));
            let stats = std::sync::Arc::new(newrecord_core::recorder::Stats::default());
            stats.start_hns.store(newrecord_core::util::now_hns(), std::sync::atomic::Ordering::SeqCst);
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let s2 = stop.clone();
            let (d1, d2) = (dir.clone(), dir.join("_overlay"));
            let h = std::thread::spawn(move || newrecord_core::overlay::record(d1, d2, stats, s2));
            std::thread::sleep(Duration::from_secs(secs));
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = h.join();
            println!("done");
        }
        Some("hotkeys") => {
            for k in &args[1..] {
                println!("{k:<16} {}", if newrecord_core::hotkeys::is_free(k)? { "free" } else { "TAKEN" });
            }
        }
        Some("hotkey-test") => {
            // nrec hotkey-test SECONDS KEY...  prints each press (both routes, counted once).
            let secs: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(10);
            let keys: Vec<String> = args[2..].to_vec();
            let names = keys.clone();
            let t0 = Instant::now();
            newrecord_core::hotkeys::spawn(keys, move |id| println!("{:>6} ms  pressed {}", t0.elapsed().as_millis(), names[id]))?;
            // Raw Input is normally on only during a game; on here so both routes are tested.
            let _raw = newrecord_core::hotkeys::raw_input_on()?;
            println!("listening {secs} s");
            std::thread::sleep(Duration::from_secs(secs));
        }
        Some("probe") => {
            let f = args.get(1).ok_or_else(|| anyhow!("file?"))?;
            for (name, d) in newrecord_core::mp4::probe(&PathBuf::from(f))? {
                println!("{name:<10} {d:.3} s");
            }
        }
        Some("arenas") => {
            for f in &args[1..] {
                match newrecord_core::lcu::label_arenas(&PathBuf::from(f)) {
                    Ok(n) => println!("{f}: {n} rounds named"),
                    Err(e) => println!("{f}: {e:#}"),
                }
            }
        }
        Some("cut") => {
            // nrec cut SRC FROM TO DST [--keys ART.json]  (seconds; the art is what the player draws, core/src/clip.rs)
            let get = |i: usize| args.get(i).cloned().ok_or_else(|| anyhow!("usage: nrec cut SRC FROM TO DST"));
            let (src, from, to, dst) = (get(1)?, get(2)?.parse::<f64>()?, get(3)?.parse::<f64>()?, get(4)?);
            let t = Instant::now();
            let (src, out) = (PathBuf::from(src), PathBuf::from(&dst));
            let d = match arg(&args, "--keys") {
                Some(k) => newrecord_core::clip::cut_with_keys(&src, &out, from, to, &newrecord_core::clip::KeyArt::from_file(&PathBuf::from(k))?)?,
                None => newrecord_core::mp4::cut(&src, &out, from, to)?,
            };
            println!("clip {dst}: {d:.3} s in {} ms", t.elapsed().as_millis());
        }
        Some("auto") => {
            // Records every League game until Ctrl+C.
            let mut cfg = newrecord_core::session::SessionConfig::default();
            if let Some(r) = arg(&args, "--root") {
                cfg.root = PathBuf::from(r);
            }
            let status = std::sync::Arc::new(std::sync::Mutex::new(newrecord_core::session::LiveStatus::default()));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let controls = std::sync::Arc::new(newrecord_core::session::Controls::new());
            let c2 = controls.clone();
            let keys = vec![arg(&args, "--hud-key").unwrap_or_else(|| "Ctrl+F6".into()), arg(&args, "--bookmark-key").unwrap_or_else(|| "Ctrl+F3".into())];
            eprintln!("hotkeys: replay HUD {}, bookmark {}", keys[0], keys[1]);
            newrecord_core::hotkeys::spawn(keys, move |id| match id {
                0 => c2.toggle_hud.store(true, std::sync::atomic::Ordering::SeqCst),
                _ => c2.bookmark.store(true, std::sync::atomic::Ordering::SeqCst),
            })?;
            newrecord_core::session::spawn_perf_log(cfg.root.clone(), status.clone());
            eprintln!("waiting for a League game (Ctrl+C to quit)");
            newrecord_core::session::run(cfg, stop, status, controls);
        }
        Some("hud-test") => hud_test(&args)?,
        Some("bench-taps") => bench_taps(&args)?,
        Some("ult-replay") => ult_replay(&args)?,
        Some("bench-api") => {
            // nrec bench-api PORT N: HTTPS GETs over WinHTTP as the Live Client API polls make them
            // (against a local stand-in server); this process's CPU per request.
            let port: u16 = args.get(1).and_then(|s| s.parse().ok()).ok_or_else(|| anyhow!("port?"))?;
            let n: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(100);
            let api = newrecord_core::live::LocalApi::league_client(port, "test")?;
            api.get_raw("liveclientdata/gamestats")?;
            let (k0, t0) = (process_cycles(), Instant::now());
            let mut ok = 0;
            for _ in 0..n {
                ok += api.get_raw("liveclientdata/gamestats").is_ok() as u32;
                std::thread::sleep(Duration::from_millis(20));
            }
            let k = (process_cycles() - k0) as f64 / n as f64;
            println!("{ok}/{n} ok, {:.0} kcycles per request ({:.2} ms wall each incl. 20 ms pause)", k / 1e3, t0.elapsed().as_secs_f64() * 1e3 / n as f64);
        }
        Some("api") => {
            // Prints what the Live Client Data API answers right now.
            let api = newrecord_core::live::LocalApi::new()?;
            for p in ["gamestats", "activeplayername", "eventdata"] {
                match api.get(p) {
                    Ok(v) => println!("{p}: {}", v.to_string().chars().take(400).collect::<String>()),
                    Err(e) => println!("{p}: error {e:#}"),
                }
            }
        }
        _ => {
            println!("usage: nrec windows | nrec record [--title TEXT] [--seconds N] [--out FILE] [--hevc | --av1] [--compact] [--bitrate KBPS] [--cq Q] [--preset 1-7] [--bframes N] [--bref] [--lookahead N] [--no-saq] [--taq] [--multipass 0-2] [--keyframe-secs N] [--calm-cq Q] [--10bit | --8bit] [--fps N] [--height H] [--no-mic] [--no-mix] | nrec recover FILE");
        }
    }
    Ok(())
}

/// Encoder settings from command-line flags (defaults: the app's recording settings).
fn encoder_args(args: &[String]) -> EncoderConfig {
    let flag = |name: &str| args.iter().any(|a| a == name);
    let num = |name: &str| arg(args, name).and_then(|s| s.parse::<u32>().ok());
    let codec = if flag("--av1") { Codec::Av1 } else if flag("--hevc") { Codec::Hevc } else { Codec::H264 };
    let mut enc = if flag("--compact") { EncoderConfig::compact(codec, newrecord_core::nvenc::AV1_CQ) } else { EncoderConfig { codec, ..EncoderConfig::default() } };
    if let Some(b) = num("--bitrate") {
        enc.bitrate_kbps = b;
    }
    if let Some(q) = num("--cq") {
        let q = q.clamp(1, 63) as u8;
        // The between-rounds step follows a new fight target.
        if let (Some(c), RateControl::ConstQuality(old)) = (enc.calm_quality, enc.rate) {
            enc.calm_quality = Some((c as i32 - old as i32 + q as i32).clamp(1, 63) as u8);
        }
        enc.rate = RateControl::ConstQuality(q);
    }
    if let Some(p) = num("--preset") {
        enc.preset = p.clamp(1, 7) as u8;
    }
    if let Some(b) = num("--bframes") {
        enc.bframes = b.min(4);
    }
    if let Some(l) = num("--lookahead") {
        enc.lookahead = l.min(32);
    }
    if let Some(m) = num("--multipass") {
        enc.multipass = m.min(2) as u8;
    }
    if let Some(g) = num("--keyframe-secs") {
        enc.keyframe_secs = g.clamp(1, 10);
    }
    if let Some(q) = num("--calm-cq") {
        enc.calm_quality = (q > 0).then_some(q.clamp(1, 63) as u8);
    }
    enc.bframe_ref |= flag("--bref");
    enc.temporal_aq |= flag("--taq");
    enc.spatial_aq &= !flag("--no-saq");
    enc.ten_bit = (enc.ten_bit || flag("--10bit")) && !flag("--8bit");
    if let Some(f) = arg(args, "--fps").and_then(|s| s.parse().ok()) {
        enc.fps = f;
    }
    if let Some(h) = arg(args, "--height").and_then(|s| s.parse::<u32>().ok()) {
        enc.height = h & !1;
        enc.width = ((h as u64 * 16 / 9) as u32) & !1;
    }
    enc
}

fn record(args: &[String]) -> Result<()> {
    let pid = arg(args, "--pid").and_then(|s| s.parse::<u32>().ok());
    let window = match arg(args, "--title") {
        None if pid.is_some() => league::list_windows().into_iter().find(|w| Some(w.pid) == pid).ok_or_else(|| anyhow!("no window of that process"))?,
        Some(t) => league::find_window_by_title(&t).ok_or_else(|| anyhow!("no window with title containing {t:?}"))?,
        None => league::find_game_window().ok_or_else(|| anyhow!("League game window not found (use --title)"))?,
    };
    let seconds: u64 = arg(args, "--seconds").and_then(|s| s.parse().ok()).unwrap_or(20);
    let out = arg(args, "--out").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"E:\videos\League\nrec-test.mp4"));
    let enc = encoder_args(args);
    let audio = AudioConfig { mic: !args.iter().any(|a| a == "--no-mic"), mix: !args.iter().any(|a| a == "--no-mix"), ..Default::default() };
    eprintln!("recording {:?} (pid {}, {}x{}) for {seconds} s -> {}", window.title, window.pid, window.width, window.height, out.display());
    let hud_at: Option<u64> = arg(args, "--hud-at").and_then(|s| s.parse().ok());
    let hud_capturable = args.iter().any(|a| a == "--hud-capturable");
    let game_rect = {
        let mut r = windows::Win32::Foundation::RECT::default();
        unsafe { let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(window.hwnd(), &mut r); }
        r
    };
    let rec = Recording::start(RecordConfig { out, window, encoder: enc, cursor: true, audio })?;
    let icons = args.iter().any(|a| a == "--icons");
    rec.stats.watch_icons.store(icons, std::sync::atomic::Ordering::SeqCst);
    let (mut last_jump, mut jumps, mut used) = (0i64, 0usize, 0usize);
    let mut hud: Option<newrecord_core::hud::Hud> = None;
    let started = Instant::now();
    let mut last = Instant::now();
    let perf_on = args.iter().any(|a| a == "--perf");
    let perf_every: u64 = arg(args, "--perf-every").and_then(|s| s.parse().ok()).unwrap_or(60);
    let mut perf_first: Option<perf::Snap> = None;
    let mut perf_last: Option<perf::Snap> = None;
    while started.elapsed() < Duration::from_secs(seconds) && rec.is_running() {
        std::thread::sleep(Duration::from_millis(100));
        if perf_on {
            let el = started.elapsed().as_secs();
            match &perf_last {
                None if el >= 10.min(seconds / 2) => {
                    let s = perf::snap();
                    perf_first = Some(s.clone());
                    perf_last = Some(s);
                }
                Some(p) if newrecord_core::util::now_hns() - p.at >= perf_every as i64 * 10_000_000 => {
                    let s = perf::snap();
                    eprintln!("  {:5.1} s  {}", rec.elapsed(), perf::line(p, &s));
                    perf_last = Some(s);
                }
                _ => {}
            }
        }
        if hud.is_none() && hud_at.map(|s| started.elapsed() >= Duration::from_secs(s)).unwrap_or(false) {
            let t = Instant::now();
            let snap = rec.snapshot(60.0)?;
            eprintln!("  snapshot: {:.1} MB ({} parts), {:.1} s from {:.1} s, built in {} ms", snap.len as f64 / 1e6, snap.parts.len(), snap.duration, snap.start_secs, t.elapsed().as_millis());
            if let Some(f) = arg(args, "--snapshot") {
                std::fs::write(f, snap.to_vec()?)?;
            }
            let mut o = newrecord_core::hud::HudOptions::over_window(game_rect);
            o.hide_from_capture = !hud_capturable;
            eprintln!("  HUD at {},{} size {}x{}", o.x, o.y, o.width, o.height);
            hud = Some(newrecord_core::hud::Hud::open(snap, o)?);
            eprintln!("  HUD open after {} ms", t.elapsed().as_millis());
        }
        if last.elapsed() >= Duration::from_secs(2) {
            last = Instant::now();
            let s = &rec.stats;
            for j in s.jumps.since(last_jump) {
                (last_jump, jumps, used) = (j.t, jumps + 1, used + j.used as usize);
            }
            if icons {
                eprintln!("  icon changes {jumps}, {used} of them an ability or item being used");
            }
            eprintln!(
                "  {:5.1} s  frames {} (repeated {}, late {})  audio blocks {}  {:.1} MB  peaks {:.2} {:.2} {:.2} {:.2}",
                rec.elapsed(),
                s.frames.load(std::sync::atomic::Ordering::Relaxed),
                s.repeated_frames.load(std::sync::atomic::Ordering::Relaxed),
                s.late_frames.load(std::sync::atomic::Ordering::Relaxed),
                s.audio_blocks.load(std::sync::atomic::Ordering::Relaxed),
                s.bytes.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6,
                s.peak(0),
                s.peak(1),
                s.peak(2),
                s.peak(3)
            );
        }
    }
    if let Some(a) = &perf_first {
        let b = perf::snap();
        eprintln!("whole run: {}", perf::line(a, &b));
        eprint!("{}", perf::threads(a, &b));
    }
    let err = rec.stats.error.lock().unwrap().clone();
    let path = rec.stop()?;
    if let Some(h) = hud {
        if args.iter().any(|a| a == "--hud-wait") {
            eprintln!("recording saved; close the HUD to exit");
            h.wait();
        } else {
            h.close();
        }
    }
    if let Some(e) = err {
        bail!("recording error: {e}");
    }
    println!("saved {}", path.display());
    Ok(())
}

/// This process's CPU time (ms), private bytes (MB).
fn usage() -> (f64, f64) {
    let (cpu, _, _, private) = newrecord_core::session::proc_usage();
    (cpu as f64 / 1e4, private as f64 / 1e6)
}

/// Opens the replay HUD on FILE (as if it were the last minute of a recording) and prints RAM and
/// CPU while it plays, then after it closes.
fn hud_test(args: &[String]) -> Result<()> {
    let f = PathBuf::from(args.get(1).ok_or_else(|| anyhow!("file?"))?);
    let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(10);
    let (c0, m0) = usage();
    println!("start: private {m0:.1} MB");
    let t = Instant::now();
    let snap = hud_snapshot(&f)?;
    let (_, m1) = usage();
    println!("snapshot ready in {} ms: private {m1:.1} MB", t.elapsed().as_millis());
    let rect = windows::Win32::Foundation::RECT { left: 1200, top: 600, right: 2480, bottom: 1320 };
    let mut o = newrecord_core::hud::HudOptions::over_window(rect);
    o.hide_from_capture = true;
    let hud = newrecord_core::hud::Hud::open(snap, o)?;
    let (c2, m2) = usage();
    println!("HUD open after {} ms: private {m2:.1} MB", t.elapsed().as_millis());
    let mut peak = m2;
    let t2 = Instant::now();
    let k0 = process_cycles();
    while t2.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_millis(500));
        peak = peak.max(usage().1);
    }
    let (c3, m3) = usage();
    let k = (process_cycles() - k0) as f64 / 1e6;
    println!("playing {secs} s: private {m3:.1} MB (peak {peak:.1}), CPU {:.1} ms = {:.2}% of one core, {k:.0} Mcycles = {:.1} Mcycles/s", c3 - c2, (c3 - c2) / (secs as f64 * 10.0), k / secs as f64);
    hud.close();
    std::thread::sleep(Duration::from_millis(500));
    let (c4, m4) = usage();
    println!("closed: private {m4:.1} MB; CPU total {:.1} ms", c4 - c0);
    Ok(())
}

fn hud_snapshot(f: &std::path::Path) -> Result<newrecord_core::mp4::Snapshot> {
    let duration = newrecord_core::mp4::probe(f)?.first().map(|t| t.1).unwrap_or(60.0);
    newrecord_core::mp4::Snapshot::from_file(f, 0.0, duration)
}

/// The ultimate detector (newrecord_core::ult) over recorded games, as the recorder runs it live: the
/// R icon and R key label taps measured on match.mp4's frames, fed in one-second pieces, and the
/// saved R presses. Lines: "cast PRESS COOLDOWN", "cooldown START none|same" (video seconds), then a
/// summary. The same for the summoner spell icons (newrecord_core::flash) and the saved D and F
/// presses: "spell D|F COOLDOWN PRESS|none fill|hourglass".
fn ult_replay(args: &[String]) -> Result<()> {
    use newrecord_core::tap::{measure, Region};
    use newrecord_core::ult::{Cast, CastMatcher, CooldownTracker, ReadyRuns};
    use std::io::Read;
    let ffmpeg = arg(args, "--ffmpeg").unwrap_or_else(|| "ffmpeg".into());
    let fps: i64 = arg(args, "--fps").and_then(|s| s.parse().ok()).unwrap_or(30);
    let mut folders = Vec::new();
    let mut i = 1;
    while i < args.len() {
        if args[i].starts_with("--") {
            i += 2;
        } else {
            folders.push(PathBuf::from(&args[i]));
            i += 1;
        }
    }
    for folder in folders {
        let info = newrecord_core::session::read_match(&folder)?;
        let video = folder.join(&info.video);
        let (w, h) = newrecord_core::mp4::video_size(&video)?;
        // One crop holding every region's square, at even places and sizes (ffmpeg rounds those of
        // 4:2:0 video down to even numbers).
        let rects: Vec<(u32, u32, u32)> = [Region::R_ICON, Region::R_KEY, Region::D_ICON, Region::F_ICON].iter().map(|r| r.rect(w, h, 96)).collect();
        let left = rects.iter().map(|r| r.0).min().unwrap() & !1;
        let top = rects.iter().map(|r| r.1).min().unwrap() & !1;
        let cw = (rects.iter().map(|r| r.0 + r.2).max().unwrap() - left + 1) & !1;
        let ch = (rects.iter().map(|r| r.1 + r.2).max().unwrap() - top + 1) & !1;
        let mut child = std::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-threads", "4", "-hwaccel", "auto", "-i"])
            .arg(&video)
            .args(["-an", "-vf", &format!("fps={fps},crop={cw}:{ch}:{left}:{top}"), "-f", "rawvideo", "-pix_fmt", "bgra", "pipe:1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| anyhow!("{ffmpeg}: {e}"))?;
        let mut out = child.stdout.take().ok_or_else(|| anyhow!("no ffmpeg output"))?;
        let stride = cw as usize * 4;
        let mut frame = vec![0u8; stride * ch as usize];
        let at = |r: &(u32, u32, u32)| (r.1 - top) as usize * stride + (r.0 - left) as usize * 4;
        let mut presses: Vec<i64> = info.ult_checks.iter().map(|u| (u.t * 1e7).round() as i64).collect();
        presses.sort();
        let secs = |q: i64| q as f64 / 1e7;
        let (mut tracker, mut ready, mut matcher) = (CooldownTracker::default(), ReadyRuns::default(), CastMatcher::default());
        let (mut starts, mut casts, mut icon, mut key) = (0, 0, Vec::new(), Vec::new());
        // Summoner spells: per key, its presses, tracker, matcher and new samples.
        let spell_keys = ["D", "F"];
        let spell_presses: Vec<Vec<i64>> = spell_keys.iter().map(|k| info.spell_checks.iter().filter(|c| c.key == *k).map(|c| (c.t * 1e7).round() as i64).collect()).collect();
        let mut spells: Vec<([CooldownTracker; 2], CastMatcher, Vec<(i64, newrecord_core::tap::Measure)>)> =
            (0..2).map(|_| ([CooldownTracker::new(newrecord_core::flash::FLASH_FILL), CooldownTracker::new(newrecord_core::flash::HOURGLASS)], CastMatcher::with_max_delay(10_000_000), Vec::new())).collect();
        let mut spell_lines = Vec::new();
        let mut k: i64 = 0;
        loop {
            let more = out.read_exact(&mut frame).is_ok();
            if more {
                // Video time in 100 ns (+1: the trackers skip times not after their last one, which starts at 0).
                let t = k * 10_000_000 / fps + 1;
                icon.push((t, measure(&frame, at(&rects[0]), stride, rects[0].2 as usize)));
                key.push((t, measure(&frame, at(&rects[1]), stride, rects[1].2 as usize)));
                for (i, s) in spells.iter_mut().enumerate() {
                    s.2.push((t, measure(&frame, at(&rects[2 + i]), stride, rects[2 + i].2 as usize)));
                }
                k += 1;
            }
            if icon.len() as i64 == fps || !more {
                ready.feed(&key);
                for s in tracker.feed(&icon) {
                    starts += 1;
                    match matcher.cast(&presses, s, &ready) {
                        Cast::Press(p) => {
                            casts += 1;
                            // Arena: outside every round is the shop between rounds (no marker there).
                            let shop = !info.rounds.is_empty() && !info.rounds.iter().any(|r| r.start <= secs(p) && secs(p) <= r.end);
                            println!("cast {:.2} {:.2}{}", secs(p), secs(s), if shop { " shop" } else { "" });
                        }
                        Cast::Same => println!("cooldown {:.2} same", secs(s)),
                        Cast::NoPress => println!("cooldown {:.2} none", secs(s)),
                    }
                }
                icon.clear();
                key.clear();
                for (i, (trackers, matcher, piece)) in spells.iter_mut().enumerate() {
                    let mut found: Vec<(i64, &str)> = trackers.iter_mut().zip(["fill", "hourglass"]).flat_map(|(k, look)| k.feed(piece).into_iter().map(move |s| (s, look))).collect();
                    found.sort();
                    for (s, look) in found {
                        let p = match matcher.cast(&spell_presses[i], s, &ReadyRuns::default()) {
                            Cast::Press(p) => format!("{:.2}", secs(p)),
                            _ => "none".into(),
                        };
                        spell_lines.push(format!("spell {} {:.2} {p} {look}", spell_keys[i], secs(s)));
                    }
                    piece.clear();
                }
            }
            if !more {
                break;
            }
        }
        child.wait()?;
        for l in &spell_lines {
            println!("{l}");
        }
        let saved = info.ult_checks.iter().filter(|u| u.ult).count();
        println!("{}: {}, {:.0} s of video, {} R presses: {casts} ultimates, {} R cooldowns ({saved} by the saved verdicts)", folder.display(), info.champion, secs(k * 10_000_000 / fps), presses.len(), starts);
    }
    Ok(())
}

/// Times the HUD taps (R icon, Arena phase, R key, D and F icons; every 2nd frame) on a real 1920x1080 frame, CPU side only
/// (the GPU copy is queued; the read waits a frame like the recorder).
fn bench_taps(args: &[String]) -> Result<()> {
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    let frame = std::fs::read(args.get(1).ok_or_else(|| anyhow!("frame?"))?)?;
    let n: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(600);
    let (w, h) = (1920u32, 1080u32);
    if frame.len() < (w * h * 4) as usize {
        bail!("need a 1920x1080 BGRA frame");
    }
    let gpu = newrecord_core::d3d::Gpu::new()?;
    let desc = D3D11_TEXTURE2D_DESC { Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32, CPUAccessFlags: 0, MiscFlags: 0 };
    let init = D3D11_SUBRESOURCE_DATA { pSysMem: frame.as_ptr() as *const _, SysMemPitch: w * 4, SysMemSlicePitch: 0 };
    let mut tex = None;
    unsafe { gpu.device.CreateTexture2D(&desc, Some(&init), Some(&mut tex))? };
    let tex = tex.unwrap();
    bench_taps_run(&gpu, &tex, w, h, n)
}

fn process_cycles() -> u64 {
    let mut c = 0u64;
    unsafe {
        let _ = windows::Win32::System::WindowsProgramming::QueryProcessCycleTime(windows::Win32::System::Threading::GetCurrentProcess(), &mut c);
    }
    c
}

fn thread_cycles() -> u64 {
    let mut c = 0u64;
    unsafe {
        let _ = windows::Win32::System::WindowsProgramming::QueryThreadCycleTime(windows::Win32::System::Threading::GetCurrentThread(), &mut c);
    }
    c
}

/// (median µs, mean µs, mean cycles) of `n` calls of `f`, each followed by a wait for the GPU so the
/// previous copy is ready when the next call reads it (as one frame later in the recorder).
fn time_calls(gpu: &newrecord_core::d3d::Gpu, n: u32, mut f: impl FnMut(i64)) -> (f64, f64, f64) {
    use windows::Win32::Graphics::Direct3D11::*;
    let mut us = Vec::with_capacity(n as usize);
    let mut cycles = 0u64;
    let qd = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
    let mut q = None;
    unsafe { gpu.device.CreateQuery(&qd, Some(&mut q)).expect("query") };
    let q = q.unwrap();
    for i in 0..n {
        let (t, c) = (Instant::now(), thread_cycles());
        f(i as i64 * 166_666 + 1);
        cycles += thread_cycles() - c;
        us.push(t.elapsed().as_secs_f64() * 1e6);
        // Wait until the GPU finished the copies (as a frame later in the recorder), so the next
        // call's read succeeds; not timed.
        unsafe {
            gpu.context.End(&q);
            gpu.context.Flush();
            let mut done = 0i32;
            while gpu.context.GetData(&q, Some(&mut done as *mut i32 as *mut _), 4, 0).is_err() || done == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let mean = us.iter().sum::<f64>() / n as f64;
    us.sort_by(|a, b| a.total_cmp(b));
    (us[us.len() / 2], mean, cycles as f64 / n as f64)
}

fn bench_taps_run(gpu: &newrecord_core::d3d::Gpu, tex: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D, w: u32, h: u32, n: u32) -> Result<()> {
    use newrecord_core::tap::{Region, Samples, Tap};
    let samples: [Samples; 5] = Default::default();
    let mut tap = Tap::new(gpu, &[Region::R_ICON, Region::ARENA_PHASE, Region::R_KEY, Region::D_ICON, Region::F_ICON])?;
    let (med, mean, cyc) = time_calls(gpu, n, |t| tap.sample(gpu, tex, w, h, t, &samples));
    let got = samples[0].0.lock().unwrap().len();
    println!("R icon + phase taps: median {med:.1} us, mean {mean:.1} us, {cyc:.0} cycles per call ({got} of {n} read back); every 2nd frame at 60 fps = {:.2} ms/s", mean * 30.0 / 1000.0);
    Ok(())
}
