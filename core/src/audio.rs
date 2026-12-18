//! Audio capture with WASAPI: microphone, the game's own audio (process loopback, include mode) and
//! everything else on the PC (process loopback, exclude mode, so it never contains game audio).
//! All sources are placed on one QPC timeline and cut into 1024-sample blocks for AAC.
//! One wakeup drains all sources at the cadence set by `poll_interval`.

use crate::util::now_hns;
use anyhow::{anyhow, Context, Result};
use std::collections::VecDeque;
use std::time::Duration;
use windows::core::{implement, Interface, HRESULT};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
const HNS_PER_SAMPLE: f64 = 10_000_000.0 / RATE as f64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Mic,
    /// Only this process tree (the game).
    ProcessOnly(u32),
    /// Everything except this process tree (desktop without the game).
    AllExcept(u32),
}

pub struct Source {
    pub kind: SourceKind,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    channels: u32,
    is_float: bool,
    /// Interleaved stereo f32 samples; `start_hns` is the time of the first one.
    fifo: VecDeque<f32>,
    start_hns: i64,
    pub gain: f32,
    /// Packets read, packets without a usable timestamp, packets after a glitch (data lost).
    pub packets: u64,
    pub untimed: u64,
    pub glitches: u64,
    /// Frames actually delivered by WASAPI, before any gap filling on the QPC timeline.
    pub captured_frames: u64,
}

unsafe impl Send for Source {}

/// Process loopback can keep only three 10 ms packets even when we request 500 ms.
/// Poll once per packet period: at 50 ms it silently loses two packets on every read
/// without setting DATA_DISCONTINUITY. A microphone alone can use the longer interval.
pub fn poll_interval(sources: &[Source]) -> Duration {
    let loopback = sources.iter().any(|s| s.kind != SourceKind::Mic);
    Duration::from_millis(if loopback { 10 } else { 50 })
}

fn float_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * CHANNELS * 4,
        nBlockAlign: (CHANNELS * 4) as u16,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, windows::Win32::System::Com::IAgileObject)]
struct ActivateHandler(HANDLE);

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivateHandler_Impl {
    fn ActivateCompleted(&self, _op: Option<&IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        unsafe { SetEvent(self.0) }
    }
}
impl windows::Win32::System::Com::IAgileObject_Impl for ActivateHandler_Impl {}

/// PROPVARIANT laid out as VT_BLOB, for ActivateAudioInterfaceAsync.
#[repr(C)]
struct BlobVariant {
    vt: u16,
    r1: u16,
    r2: u16,
    r3: u16,
    cb: u32,
    p: *const u8,
}

fn activate_process_loopback(pid: u32, include: bool) -> Result<IAudioClient> {
    unsafe {
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: if include { PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE } else { PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE },
                },
            },
        };
        let pv = BlobVariant { vt: 65, r1: 0, r2: 0, r3: 0, cb: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32, p: &params as *const _ as *const u8 };
        let done = CreateEventW(None, false, false, None)?;
        let handler: IActivateAudioInterfaceCompletionHandler = ActivateHandler(done).into();
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&pv as *const BlobVariant as *const _),
            &handler,
        )
        .context("process loopback activation")?;
        WaitForSingleObject(done, 5000);
        let _ = CloseHandle(done);
        let mut hr = HRESULT(0);
        let mut unk = None;
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok().context("process loopback result")?;
        Ok(unk.ok_or_else(|| anyhow!("no audio client"))?.cast()?)
    }
}

impl Source {
    pub fn open(kind: SourceKind) -> Result<Self> {
        unsafe {
            let (client, loopback) = match kind {
                SourceKind::Mic => {
                    let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                    let dev = en.GetDefaultAudioEndpoint(eCapture, eConsole).context("no microphone")?;
                    (dev.Activate::<IAudioClient>(CLSCTX_ALL, None)?, false)
                }
                SourceKind::ProcessOnly(pid) => (activate_process_loopback(pid, true)?, true),
                SourceKind::AllExcept(pid) => (activate_process_loopback(pid, false)?, true),
            };
            let fmt = float_format();
            let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if loopback {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            // Request 500 ms of buffering where supported (see poll_interval).
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 5_000_000, 0, &fmt, None).context("audio initialize")?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self {
                kind,
                client,
                capture,
                channels: CHANNELS,
                is_float: true,
                fifo: VecDeque::with_capacity(RATE as usize),
                start_hns: 0,
                gain: 1.0,
                packets: 0,
                untimed: 0,
                glitches: 0,
                captured_frames: 0,
            })
        }
    }

    /// Moves every captured packet into the FIFO, placed by its timestamp (no copies besides the FIFO).
    pub fn read(&mut self) -> Result<()> {
        unsafe {
            loop {
                if self.capture.GetNextPacketSize()? == 0 {
                    return Ok(());
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut qpc = 0u64;
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
                let ts_bad = flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 || qpc == 0;
                let t = if ts_bad { now_hns() - (frames as f64 * HNS_PER_SAMPLE) as i64 } else { qpc as i64 };
                self.packets += 1;
                self.captured_frames += u64::from(frames);
                self.untimed += ts_bad as u64;
                self.glitches += (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0) as u64;
                let n = (frames * self.channels) as usize;
                let skip = self.place(t, n);
                if skip < n {
                    let g = self.gain;
                    if silent {
                        self.fifo.extend(std::iter::repeat(0.0).take(n - skip));
                    } else if self.is_float {
                        let src = &std::slice::from_raw_parts(data as *const f32, n)[skip..];
                        if g == 1.0 {
                            self.fifo.extend(src.iter().copied());
                        } else {
                            self.fifo.extend(src.iter().map(|&s| s * g));
                        }
                    } else {
                        let src = &std::slice::from_raw_parts(data as *const i16, n)[skip..];
                        self.fifo.extend(src.iter().map(|&s| s as f32 * (g / 32768.0)));
                    }
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
    }

    /// Lines the FIFO up for `n` new samples starting at time `t`: fills a gap with silence, or
    /// returns how many leading samples are already covered (overlap) and must be skipped.
    fn place(&mut self, t: i64, n: usize) -> usize {
        let ch = self.channels as usize;
        if self.fifo.is_empty() {
            self.start_hns = t;
            return 0;
        }
        let expected = self.start_hns + ((self.fifo.len() / ch) as f64 * HNS_PER_SAMPLE) as i64;
        let diff = t - expected;
        if diff > 200_000 {
            // Gap (source paused): fill with silence so later audio stays in place.
            let gap = (diff as f64 / HNS_PER_SAMPLE) as usize * ch;
            self.fifo.extend(std::iter::repeat(0.0).take(gap.min(RATE as usize * ch * 5)));
            0
        } else if diff < -200_000 {
            // Overlap: drop the part that is already covered.
            (((-diff) as f64 / HNS_PER_SAMPLE) as usize * ch).min(n)
        } else {
            // Within 20 ms: treat as contiguous (timestamp jitter).
            0
        }
    }

    /// Fills `out` (interleaved stereo, `out.len()/2` frames) with the audio for the block starting at
    /// `block_hns`; missing audio is silence, audio older than the block is discarded.
    pub fn take_block(&mut self, block_hns: i64, out: &mut [f32]) {
        let ch = self.channels as usize;
        out.iter_mut().for_each(|s| *s = 0.0);
        if self.fifo.is_empty() {
            return;
        }
        let offset = ((self.start_hns - block_hns) as f64 / HNS_PER_SAMPLE).round() as i64;
        let frames = out.len() / ch;
        let mut dst = 0usize;
        if offset > 0 {
            // FIFO starts later than this block.
            if offset as usize >= frames {
                return;
            }
            dst = offset as usize;
        } else if offset < 0 {
            let drop = ((-offset) as usize * ch).min(self.fifo.len());
            self.fifo.drain(..drop);
            self.start_hns += ((drop / ch) as f64 * HNS_PER_SAMPLE) as i64;
        }
        let want = (frames - dst) * ch;
        let n = want.min(self.fifo.len());
        let (a, b) = self.fifo.as_slices();
        let na = n.min(a.len());
        out[dst * ch..dst * ch + na].copy_from_slice(&a[..na]);
        out[dst * ch + na..dst * ch + n].copy_from_slice(&b[..n - na]);
        self.fifo.drain(..n);
        self.start_hns = block_hns + ((dst + n / ch) as f64 * HNS_PER_SAMPLE) as i64;
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// Converts to 16-bit PCM (stereo, or downmixed to mono when `mono`); returns the peak level and
/// whether every converted sample is zero (digital silence).
pub fn to_i16(src: &[f32], mono: bool, dst: &mut Vec<i16>) -> (f32, bool) {
    dst.clear();
    let mut peak = 0.0f32;
    let mut nz = 0i32;
    if mono {
        dst.extend(src.chunks_exact(2).map(|p| {
            let m = (p[0] + p[1]) * 0.5;
            peak = peak.max(m.abs());
            let v = (m.clamp(-1.0, 1.0) * 32767.0) as i16;
            nz |= v as i32;
            v
        }));
    } else {
        dst.extend(src.iter().map(|&s| {
            peak = peak.max(s.abs());
            let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            nz |= v as i32;
            v
        }));
    }
    (peak, nz == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    // Loop back this silent test process. Even silence must arrive at the full sample rate.
    #[test]
    #[ignore = "requires Windows process loopback and real-time scheduling"]
    fn loopback_keeps_up() -> Result<()> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        let mut source = Source::open(SourceKind::ProcessOnly(std::process::id()))?;
        let poll = poll_interval(std::slice::from_ref(&source));
        // Exclude device startup and any packets queued during it.
        std::thread::sleep(Duration::from_millis(100));
        source.read()?;
        let before = source.captured_frames;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(poll);
            source.read()?;
        }
        let expected = (start.elapsed().as_secs_f64() * RATE as f64) as u64;
        let got = source.captured_frames - before;
        assert!(got >= expected * 95 / 100, "received {got} of ~{expected} frames at {poll:?}");
        Ok(())
    }
}
