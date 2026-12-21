//! One recording session: a video thread (capture + encode), an audio thread (capture + mix + AAC)
//! and a writer thread (MP4), all on one QPC clock.

use crate::aac::{self, AacEncoder};
use crate::audio::{self, Source, SourceKind};
use crate::capture::WindowCapture;
use crate::d3d::{Converter, Gpu};
use crate::league::WindowInfo;
use crate::mp4::{aac_lc_asc, Mp4Writer, Snapshot, TrackDef, TrackKind};
use crate::encoder::Encoder;
use crate::nvenc::{Codec, EncoderConfig, Packet, RateControl};
use crate::util::now_hns;
use anyhow::{anyhow, Context, Result};
use log::{info, warn};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering::*};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

pub const VIDEO_TIMESCALE: u32 = 90_000;

#[derive(Clone, Debug)]
pub struct AudioConfig {
    pub mic: bool,
    pub game: bool,
    pub desktop: bool,
    /// Extra first track with every enabled source mixed, so any player plays all sound by default.
    pub mix: bool,
    pub mic_gain: f32,
    /// AAC bitrate of the stereo tracks (Mix, Game, Desktop), bits per second.
    pub bitrate: u32,
    /// Encode the Mic track in mono (microphones are mono; Windows only duplicates the channel).
    pub mic_mono: bool,
    /// AAC bitrate of the Mic track when mono.
    pub mic_bitrate: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self { mic: true, game: true, desktop: true, mix: true, mic_gain: 1.0, bitrate: 160_000, mic_mono: true, mic_bitrate: 128_000 }
    }
}

impl AudioConfig {
    /// (channels, bitrate) of one track.
    fn format(&self, t: Track) -> (u32, u32) {
        match t {
            Track::Mic if self.mic_mono => (1, self.mic_bitrate),
            _ => (audio::CHANNELS, self.bitrate),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RecordConfig {
    pub out: PathBuf,
    pub window: WindowInfo,
    pub encoder: EncoderConfig,
    pub cursor: bool,
    pub audio: AudioConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Track {
    Mix,
    Game,
    Desktop,
    Mic,
}

impl Track {
    fn name(self) -> &'static str {
        match self {
            Track::Mix => "Mix",
            Track::Game => "Game",
            Track::Desktop => "Desktop",
            Track::Mic => "Mic",
        }
    }
}

fn audio_tracks(a: &AudioConfig) -> Vec<Track> {
    let mut v = Vec::new();
    if a.mix {
        v.push(Track::Mix);
    }
    if a.game {
        v.push(Track::Game);
    }
    if a.desktop {
        v.push(Track::Desktop);
    }
    if a.mic {
        v.push(Track::Mic);
    }
    v
}

#[derive(Default)]
pub struct Stats {
    pub frames: AtomicU64,
    pub repeated_frames: AtomicU64,
    pub late_frames: AtomicU64,
    pub audio_blocks: AtomicU64,
    pub bytes: AtomicU64,
    /// QPC time (100 ns) of video frame 0; 0 until the first frame arrived.
    pub start_hns: AtomicI64,
    /// QPC time where the recording ends; set when stopping.
    pub end_hns: AtomicI64,
    pub window_closed: AtomicBool,
    /// Peak levels per audio track (f32 bits), for meters.
    pub peaks: [AtomicU32; 4],
    pub error: Mutex<Option<String>>,
    /// Measurements of HUD areas over time: [0] the R ability icon, [1] the Arena phase icon,
    /// [2] the R key label, [3] and [4] the D and F summoner spell icons.
    pub taps: [crate::tap::Samples; 5],
    /// Changes of the ability and item icons, every frame (crate::keys), while `watch_icons` is set.
    pub jumps: crate::tap::Jumps,
    pub watch_icons: AtomicBool,
    /// Set by the session between Arena rounds: the encoder switches to `calm_quality`.
    pub calm: AtomicBool,
}

impl Stats {
    fn fail(&self, e: &anyhow::Error) {
        let mut g = self.error.lock().unwrap();
        if g.is_none() {
            *g = Some(format!("{e:#}"));
        }
    }
    pub fn peak(&self, i: usize) -> f32 {
        f32::from_bits(self.peaks[i].load(Relaxed))
    }
}

enum Msg {
    VideoReady { codec_private: Vec<u8>, codec: Codec, width: u32, height: u32, bframes: u32, fps: u32 },
    Video { data: Vec<u8>, dts: i64, cts: i32, key: bool },
    /// AAC frames of all tracks from one audio wakeup, back to back in `data`.
    Audio { data: Vec<u8>, frames: Vec<AudioFrame> },
    VideoDone,
    AudioDone,
    Snapshot { secs: f64, reply: Sender<Result<Snapshot>> },
}

struct AudioFrame {
    track: u8,
    len: u32,
    dts: i64,
}

pub struct Recording {
    pub stats: Arc<Stats>,
    stop: Arc<AtomicBool>,
    video: Option<JoinHandle<()>>,
    audio: Option<JoinHandle<()>>,
    mux: Option<JoinHandle<Result<PathBuf>>>,
    /// The writer thread, to wake it for a snapshot or at the end (it otherwise wakes a few times a second).
    mux_thread: std::thread::Thread,
    pub out: PathBuf,
    fps: u32,
    tx: Sender<Msg>,
}

impl Recording {
    pub fn start(cfg: RecordConfig) -> Result<Self> {
        let stats = Arc::new(Stats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel::<Msg>();
        let tracks = audio_tracks(&cfg.audio);

        let mux = {
            let cfg = cfg.clone();
            let stats = stats.clone();
            let tracks = tracks.clone();
            std::thread::Builder::new().name("nr-mux".into()).spawn(move || mux_thread(cfg, tracks, rx, stats))?
        };
        let mux_thread = mux.thread().clone();
        let tx_keep = tx.clone();
        let video = {
            let cfg = cfg.clone();
            let (stats, stop, tx) = (stats.clone(), stop.clone(), tx.clone());
            std::thread::Builder::new().name("nr-video".into()).spawn(move || {
                if let Err(e) = video_thread(&cfg, &stats, &stop, &tx) {
                    warn!("video: {e:#}");
                    stats.fail(&e);
                    stop.store(true, SeqCst);
                    if stats.end_hns.load(SeqCst) == 0 {
                        stats.end_hns.store(now_hns().max(1), SeqCst);
                    }
                }
                let _ = tx.send(Msg::VideoDone);
            })?
        };
        let audio = {
            let (stats, stop) = (stats.clone(), stop.clone());
            let acfg = cfg.audio.clone();
            let pid = cfg.window.pid;
            std::thread::Builder::new().name("nr-audio".into()).spawn(move || {
                if let Err(e) = audio_thread(&acfg, &tracks, pid, &stats, &stop, &tx) {
                    warn!("audio: {e:#}");
                    stats.fail(&e);
                }
                let _ = tx.send(Msg::AudioDone);
            })?
        };
        Ok(Self { stats, stop, video: Some(video), audio: Some(audio), mux: Some(mux), mux_thread, fps: cfg.encoder.fps, out: cfg.out, tx: tx_keep })
    }

    /// False once the game window closed or a thread failed.
    pub fn is_running(&self) -> bool {
        !self.stop.load(SeqCst) && !self.stats.window_closed.load(SeqCst)
    }

    /// Seconds recorded so far.
    pub fn elapsed(&self) -> f64 {
        self.stats.frames.load(Relaxed) as f64 / self.fps.max(1) as f64
    }

    /// The last `secs` seconds as a small MP4 (video + the first audio track), for the replay HUD.
    pub fn snapshot(&self, secs: f64) -> Result<Snapshot> {
        let (reply, rx) = channel();
        self.tx.send(Msg::Snapshot { secs, reply }).map_err(|_| anyhow!("recording has ended"))?;
        self.mux_thread.unpark();
        rx.recv_timeout(std::time::Duration::from_secs(5)).map_err(|_| anyhow!("snapshot timed out"))?
    }

    pub fn stop(mut self) -> Result<PathBuf> {
        self.stop.store(true, SeqCst);
        if let Some(h) = self.video.take() {
            let _ = h.join();
        }
        if let Some(h) = self.audio.take() {
            let _ = h.join();
        }
        self.mux_thread.unpark();
        let r = self.mux.take().unwrap().join().map_err(|_| anyhow!("writer thread panicked"))?;
        if let Some(e) = self.stats.error.lock().unwrap().clone() {
            warn!("recording finished with error: {e}");
        }
        r
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
    }
}

fn video_thread(cfg: &RecordConfig, stats: &Stats, stop: &AtomicBool, tx: &Sender<Msg>) -> Result<()> {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    let gpu = Gpu::new()?;
    info!("GPU: {}", gpu.adapter_name);
    let ec = cfg.encoder.clone();
    let mut cap = WindowCapture::new(&gpu, cfg.window.hwnd(), cfg.cursor, ec.fps)?;

    // Wait for the first frame so the video starts with a real picture.
    let deadline = now_hns() + 50_000_000;
    let first = loop {
        if let Some(f) = cap.latest()? {
            break f;
        }
        if stop.load(SeqCst) || cap.is_closed() || now_hns() > deadline {
            return Err(anyhow!("no frames from the game window"));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    let mut conv = Converter::new(&gpu, first.width, first.height, ec.width, ec.height)?;
    let mut enc = Encoder::new(&gpu, ec)?;
    let ec = enc.config().clone();
    enc.attach_views(&gpu, &conv)?;
    let mut tap = crate::tap::Tap::new(&gpu, &[crate::tap::Region::R_ICON, crate::tap::Region::ARENA_PHASE, crate::tap::Region::R_KEY, crate::tap::Region::D_ICON, crate::tap::Region::F_ICON]).ok();
    let mut icons = None;
    tx.send(Msg::VideoReady {
        codec_private: enc.codec_private().to_vec(),
        codec: ec.codec,
        width: ec.width,
        height: ec.height,
        bframes: ec.reorder_delay(),
        fps: ec.fps,
    })
    .ok();

    let timer = FrameTimer::new();
    let period = 10_000_000.0 / ec.fps as f64;
    let dur = (VIDEO_TIMESCALE / ec.fps) as i64;
    let b = ec.reorder_delay() as i64;
    let t0 = now_hns();
    stats.start_hns.store(t0, SeqCst);
    let mut pending_frame = Some(first);
    let mut k: i64 = 0; // presentation index
    let mut j: i64 = 0; // decode index
    let mut pkts: Vec<Packet> = Vec::new();
    let mut have_frame = false;
    let mut calm = false;
    let send = |pkts: &mut Vec<Packet>, j: &mut i64| {
        for p in pkts.drain(..) {
            let cts = ((p.pts + b - *j) * dur) as i32;
            stats.bytes.fetch_add(p.data.len() as u64, Relaxed);
            let _ = tx.send(Msg::Video { data: p.data, dts: *j * dur, cts: cts.max(0), key: p.key });
            *j += 1;
        }
    };
    loop {
        let tick = t0 + (k as f64 * period) as i64;
        let end = stats.end_hns.load(SeqCst);
        if stop.load(SeqCst) && end == 0 {
            stats.end_hns.store(tick, SeqCst);
            break;
        }
        if cap.is_closed() {
            stats.window_closed.store(true, SeqCst);
            stats.end_hns.store(tick, SeqCst);
            break;
        }
        let now = now_hns();
        if now < tick {
            timer.sleep(tick - now);
        } else if now - tick > period as i64 * 2 {
            stats.late_frames.fetch_add(1, Relaxed);
        }

        let frame = match pending_frame.take() {
            Some(f) => Some(f),
            None => cap.latest()?,
        };
        if cap.recreated {
            cap.recreated = false;
            conv.reset_views();
        }
        let (tex, view) = enc.next_input();
        let (tex, view) = (tex.clone(), view.clone());
        if let Some(f) = frame {
            conv.convert(&gpu, &f.texture, f.width, f.height, &view)?;
            have_frame = true;
            let shot = if f.time_hns > 0 { f.time_hns } else { now_hns() };
            if stats.watch_icons.load(Relaxed) && f.width >= 64 && f.height >= 64 {
                let regions = &crate::keys::ICONS;
                let icons = icons.get_or_insert_with(|| crate::tap::Tap::new(&gpu, regions).ok().map(|t| (t, crate::tap::Looks::new(regions.len()))));
                if let Some((tap, looks)) = icons.as_mut() {
                    tap.changes(&gpu, &f.texture, f.width, f.height, shot, looks, &stats.jumps);
                }
            }
            if k % 2 == 0 && f.width >= 64 && f.height >= 64 {
                if let Some(tap) = tap.as_mut() {
                    tap.sample(&gpu, &f.texture, f.width, f.height, shot, &stats.taps);
                }
            }
        } else if have_frame {
            if let Some(prev) = enc.previous_input() {
                unsafe { gpu.context.CopyResource(&tex, prev) };
            }
            stats.repeated_frames.fetch_add(1, Relaxed);
        }
        if let (Some(cq), RateControl::ConstQuality(q)) = (ec.calm_quality, ec.rate) {
            let c = stats.calm.load(Relaxed);
            if c != calm {
                calm = c;
                if let Err(e) = enc.set_quality(if c { cq } else { q }) {
                    warn!("calm quality: {e:#}");
                }
            }
        }
        enc.encode(k, &mut pkts)?;
        send(&mut pkts, &mut j);
        k += 1;
        stats.frames.store(k as u64, Relaxed);
    }
    enc.flush(&mut pkts)?;
    send(&mut pkts, &mut j);
    Ok(())
}

/// Sleeps with one high-resolution waitable timer kept for the whole recording (std's sleep makes
/// and closes a new timer every call: two more system calls per frame).
struct FrameTimer(Option<windows::Win32::Foundation::HANDLE>);

impl FrameTimer {
    fn new() -> Self {
        use windows::Win32::System::Threading::{CreateWaitableTimerExW, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS};
        Self(unsafe { CreateWaitableTimerExW(None, windows::core::PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0).ok() })
    }

    /// Sleeps `hns` (100 ns units).
    fn sleep(&self, hns: i64) {
        use windows::Win32::System::Threading::{SetWaitableTimer, WaitForSingleObject, INFINITE};
        if let Some(h) = self.0 {
            let due = -hns; // negative: relative time
            if unsafe { SetWaitableTimer(h, &due, 0, None, None, false) }.is_ok() {
                unsafe { WaitForSingleObject(h, INFINITE) };
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_micros((hns / 10) as u64));
    }
}

impl Drop for FrameTimer {
    fn drop(&mut self) {
        if let Some(h) = self.0 {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
        }
    }
}

fn audio_thread(cfg: &AudioConfig, tracks: &[Track], pid: u32, stats: &Stats, stop: &AtomicBool, tx: &Sender<Msg>) -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    }
    aac::mf_startup()?;
    let mut sources: Vec<Source> = Vec::new();
    // A source that is off in the settings is not captured at all, so it is not in the Mix either
    // (turning the microphone off must keep it out of every track).
    let mut want = Vec::new();
    if cfg.game {
        want.push(SourceKind::ProcessOnly(pid));
    }
    if cfg.desktop {
        want.push(SourceKind::AllExcept(pid));
    }
    if cfg.mic {
        want.push(SourceKind::Mic);
    }
    for k in want {
        match Source::open(k) {
            Ok(mut s) => {
                if k == SourceKind::Mic {
                    s.gain = cfg.mic_gain;
                }
                sources.push(s);
            }
            // A missing source still gets its (silent) track, so the file layout never changes.
            Err(e) => warn!("audio source {k:?} unavailable: {e:#}"),
        }
    }
    let mut encoders: Vec<AacEncoder> = tracks
        .iter()
        .map(|&t| {
            let (ch, br) = cfg.format(t);
            AacEncoder::new(audio::RATE, ch, br)
        })
        .collect::<Result<_>>()?;
    let mut counts = vec![0i64; tracks.len()];
    let block = aac::FRAME;
    let ch = audio::CHANNELS as usize;
    let block_hns = |n: i64, t0: i64| t0 + (n as f64 * block as f64 * 10_000_000.0 / audio::RATE as f64) as i64;
    const LATENCY: i64 = 1_000_000; // 100 ms for late packets to arrive
    let mut bufs: Vec<Vec<f32>> = sources.iter().map(|_| vec![0.0; block * ch]).collect();
    let mut mix = vec![0.0f32; block * ch];
    let mut pcm16: Vec<i16> = Vec::with_capacity(block * ch);
    let mut n: i64 = 0;
    let src_index = |kind: fn(&SourceKind) -> bool, sources: &[Source]| sources.iter().position(|s| kind(&s.kind));
    let gi = src_index(|k| matches!(k, SourceKind::ProcessOnly(_)), &sources);
    let di = src_index(|k| matches!(k, SourceKind::AllExcept(_)), &sources);
    let mi = src_index(|k| matches!(k, SourceKind::Mic), &sources);
    let silence = vec![0.0f32; block * ch];
    // Frames of one wakeup go to the writer as one message.
    let mut data: Vec<u8> = Vec::new();
    let mut frames: Vec<AudioFrame> = Vec::new();
    let flush = |data: &mut Vec<u8>, frames: &mut Vec<AudioFrame>| {
        if !frames.is_empty() {
            let _ = tx.send(Msg::Audio { data: std::mem::replace(data, Vec::with_capacity(16 << 10)), frames: std::mem::take(frames) });
        }
    };
    let poll = audio::poll_interval(&sources);
    let mut next = std::time::Instant::now();

    loop {
        // Keep the capture cadence independent of time spent mixing and encoding.
        next += poll;
        let wait = next.saturating_duration_since(std::time::Instant::now());
        if wait.is_zero() {
            next = std::time::Instant::now();
        } else {
            std::thread::sleep(wait);
        }
        for s in sources.iter_mut() {
            if let Err(e) = s.read() {
                warn!("audio read {:?}: {e:#}", s.kind);
            }
        }
        let t0 = stats.start_hns.load(SeqCst);
        let end = stats.end_hns.load(SeqCst);
        if t0 == 0 {
            if stop.load(SeqCst) && end != 0 {
                break;
            }
            continue;
        }
        let now = now_hns();
        loop {
            let bstart = block_hns(n, t0);
            let bend = block_hns(n + 1, t0);
            let finishing = end != 0;
            if finishing && bstart >= end {
                break;
            }
            if bend + LATENCY > now {
                break;
            }
            for (i, s) in sources.iter_mut().enumerate() {
                s.take_block(bstart, &mut bufs[i]);
            }
            let get = |i: Option<usize>| -> &[f32] { i.map(|i| bufs[i].as_slice()).unwrap_or(&silence) };
            for (ti, t) in tracks.iter().enumerate() {
                let src: &[f32] = match t {
                    Track::Game => get(gi),
                    Track::Desktop => get(di),
                    Track::Mic => get(mi),
                    Track::Mix => {
                        let (g, d, m) = (get(gi), get(di), get(mi));
                        for x in 0..mix.len() {
                            mix[x] = g[x] + d[x] + m[x];
                        }
                        &mix
                    }
                };
                let enc = &mut encoders[ti];
                let (p, zero) = audio::to_i16(src, enc.channels() == 1, &mut pcm16);
                if ti < 4 {
                    stats.peaks[ti].store(p.to_bits(), Relaxed);
                }
                let count = &mut counts[ti];
                enc.encode(&pcm16, zero, &mut |f: &[u8]| {
                    data.extend_from_slice(f);
                    frames.push(AudioFrame { track: ti as u8, len: f.len() as u32, dts: *count * block as i64 });
                    *count += 1;
                })?;
            }
            n += 1;
            stats.audio_blocks.store(n as u64, Relaxed);
        }
        flush(&mut data, &mut frames);
        if end != 0 && (block_hns(n, t0) >= end || now > end + LATENCY * 3) {
            break;
        }
    }
    for (ti, e) in encoders.iter_mut().enumerate() {
        let count = &mut counts[ti];
        e.drain(&mut |f: &[u8]| {
            data.extend_from_slice(f);
            frames.push(AudioFrame { track: ti as u8, len: f.len() as u32, dts: *count * block as i64 });
            *count += 1;
        })?;
    }
    flush(&mut data, &mut frames);
    let silent: Vec<u64> = encoders.iter().map(|e| e.silent_frames).collect();
    info!("audio: {n} blocks, frames of digital silence per track {silent:?}");
    for s in &sources {
        info!(
            "audio source {:?}: {} packets, {} without timestamp, {} after a glitch, {:.3} s captured",
            s.kind, s.packets, s.untimed, s.glitches, s.captured_frames as f64 / audio::RATE as f64
        );
    }
    Ok(())
}

fn mux_thread(cfg: RecordConfig, tracks: Vec<Track>, rx: Receiver<Msg>, stats: Arc<Stats>) -> Result<PathBuf> {
    let mut early: Vec<Msg> = Vec::new();
    let mut done = 0;
    // Wait for the video description; keep any audio that arrives first.
    let (codec_private, codec, width, height, bframes, fps) = loop {
        match rx.recv() {
            Ok(Msg::VideoReady { codec_private, codec, width, height, bframes, fps }) => break (codec_private, codec, width, height, bframes, fps),
            Ok(Msg::Snapshot { reply, .. }) => {
                let _ = reply.send(Err(anyhow!("recording has not started yet")));
            }
            Ok(Msg::VideoDone) | Ok(Msg::AudioDone) => {
                done += 1;
                if done == 2 {
                    let e = stats.error.lock().unwrap().clone().unwrap_or_else(|| "no video".into());
                    return Err(anyhow!(e));
                }
            }
            Ok(m) => early.push(m),
            Err(_) => return Err(anyhow!("recording ended before video started")),
        }
    };
    let mut defs = vec![TrackDef {
        kind: TrackKind::Video { codec, width, height, codec_private },
        timescale: VIDEO_TIMESCALE,
        name: "Video".into(),
        start_offset: bframes as i64 * (VIDEO_TIMESCALE / fps) as i64,
        enabled: true,
    }];
    for &t in &tracks {
        let (ch, bitrate) = cfg.audio.format(t);
        defs.push(TrackDef {
            kind: TrackKind::Audio { sample_rate: audio::RATE, channels: ch as u16, asc: aac_lc_asc(audio::RATE, ch as u16), bitrate },
            timescale: audio::RATE,
            name: t.name().into(),
            start_offset: 0,
            enabled: true,
        });
    }
    let mut w = Mp4Writer::create(&cfg.out, defs).context("create recording file")?;
    info!("writing {}", cfg.out.display());
    let mut last_flush = now_hns();
    let handle = |w: &mut Mp4Writer, m: Msg, done: &mut i32| -> Result<()> {
        match m {
            Msg::Video { data, dts, cts, key } => w.write(0, &data, dts, cts, key)?,
            Msg::Audio { data, frames } => {
                let mut at = 0usize;
                for f in frames {
                    let end = at + f.len as usize;
                    w.write(f.track as usize + 1, &data[at..end], f.dts, 0, true)?;
                    at = end;
                }
            }
            Msg::VideoDone | Msg::AudioDone => *done += 1,
            Msg::VideoReady { .. } => {}
            Msg::Snapshot { secs, reply } => {
                let audio = if w.track_count() > 1 { Some(1) } else { None };
                let _ = reply.send(w.snapshot(secs, audio));
            }
        }
        Ok(())
    };
    for m in early {
        handle(&mut w, m, &mut done)?;
    }
    // Take what has queued up a few times a second instead of waking for every packet (about 250
    // a second); senders don't wake this thread. Snapshot requests and the end unpark it.
    'run: while done < 2 {
        loop {
            match rx.try_recv() {
                Ok(m) => handle(&mut w, m, &mut done)?,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break 'run,
            }
        }
        if now_hns() - last_flush > 10_000_000 {
            w.flush()?;
            last_flush = now_hns();
        }
        if done < 2 {
            std::thread::park_timeout(std::time::Duration::from_millis(100));
        }
    }
    let secs = w.duration_secs();
    let path = w.finish()?;
    info!("saved {} ({secs:.1} s)", path.display());
    Ok(path)
}

/// Test path for encoder tuning: encodes raw NV12 frames (`cfg.width` x `cfg.height`, e.g. piped from
/// `ffmpeg -f rawvideo -pix_fmt nv12 -`) with the recorder's own encoder settings into a video-only MP4,
/// frame for frame, so the result can be scored against the source. `quality` switches the
/// constant-quality target at given frames ((frame, CQ), sorted). Returns the frame count.
pub fn encode_raw(input: &mut impl std::io::Read, cfg: EncoderConfig, out: &std::path::Path, quality: &[(i64, u8)]) -> Result<u64> {
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let gpu = Gpu::new()?;
    let mut enc = Encoder::new(&gpu, cfg)?;
    let cfg = enc.config().clone();
    let (w, h) = (cfg.width as usize, cfg.height as usize);
    let desc = D3D11_TEXTURE2D_DESC {
        Width: cfg.width,
        Height: cfg.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
    };
    let mut staging = None;
    unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut staging))? };
    let staging = staging.ok_or_else(|| anyhow!("no staging texture"))?;
    let dur = (VIDEO_TIMESCALE / cfg.fps) as i64;
    let b = cfg.reorder_delay() as i64;
    let mut mp4 = Mp4Writer::create(
        out,
        vec![TrackDef {
            kind: TrackKind::Video { codec: cfg.codec, width: cfg.width, height: cfg.height, codec_private: enc.codec_private().to_vec() },
            timescale: VIDEO_TIMESCALE,
            name: "Video".into(),
            start_offset: b * dur,
            enabled: true,
        }],
    )?;
    let mut frame = vec![0u8; w * h * 3 / 2];
    let mut pkts = Vec::new();
    let (mut k, mut j) = (0i64, 0i64);
    let mut write = |pkts: &mut Vec<Packet>, j: &mut i64| -> Result<()> {
        for p in pkts.drain(..) {
            let cts = ((p.pts + b - *j) * dur).max(0) as i32;
            mp4.write(0, &p.data, *j * dur, cts, p.key)?;
            *j += 1;
        }
        Ok(())
    };
    loop {
        match input.read_exact(&mut frame) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            gpu.context.Map(&staging, 0, D3D11_MAP_WRITE, 0, Some(&mut m))?;
            let pitch = m.RowPitch as usize;
            let dst = m.pData as *mut u8;
            // Y plane, then the interleaved UV plane right after it (h rows down, same pitch).
            for row in 0..h + h / 2 {
                std::ptr::copy_nonoverlapping(frame.as_ptr().add(row * w), dst.add(row * pitch), w);
            }
            gpu.context.Unmap(&staging, 0);
            gpu.context.CopyResource(enc.next_texture(), &staging);
        }
        if let Some(&(_, q)) = quality.iter().find(|x| x.0 == k) {
            enc.set_quality(q)?;
        }
        enc.encode(k, &mut pkts)?;
        write(&mut pkts, &mut j)?;
        k += 1;
    }
    enc.flush(&mut pkts)?;
    write(&mut pkts, &mut j)?;
    drop(write);
    mp4.finish()?;
    Ok(k as u64)
}

#[cfg(test)]
mod tests {
    /// CPU time of the frame sleep: std's sleep vs the kept timer (run with --ignored --nocapture).
    #[test]
    #[ignore]
    fn frame_timer_cost() {
        #[link(name = "kernel32")]
        extern "system" {
            fn QueryThreadCycleTime(thread: isize, cycles: *mut u64) -> i32;
            fn GetCurrentThread() -> isize;
        }
        let cycles = || {
            let mut c = 0u64;
            unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut c) };
            c
        };
        let n = 300;
        let c0 = cycles();
        for _ in 0..n {
            std::thread::sleep(std::time::Duration::from_micros(2000));
        }
        let c1 = cycles();
        let t = super::FrameTimer::new();
        for _ in 0..n {
            t.sleep(20_000);
        }
        let c2 = cycles();
        println!("per sleep: std {} cycles, FrameTimer {} cycles", (c1 - c0) / n, (c2 - c1) / n);
    }
}
