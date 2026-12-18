//! Experiments with the Media Foundation AAC encoder (not part of the app).
//!   aacbench caps | bench | delay | encode IN.s16 CH KBPS OUT.aac
use anyhow::Result;
use newrecord_core::aac::{self, AacEncoder};
use std::io::Write;
use std::time::Instant;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

fn adts(frame: &[u8], ch: u32) -> Vec<u8> {
    let len = frame.len() + 7;
    let mut h = vec![0xFFu8, 0xF1, (1 << 6) | (3 << 2) | ((ch >> 2) as u8 & 1), (((ch & 3) as u8) << 6) | ((len >> 11) as u8 & 3), (len >> 3) as u8, (((len & 7) as u8) << 5) | 0x1F, 0xFC];
    h.extend_from_slice(frame);
    h
}

fn encode_all(pcm: &[i16], ch: u32, kbps: u32) -> Result<(Vec<Vec<u8>>, f64)> {
    encode_opt(pcm, ch, kbps, false)
}

fn encode_opt(pcm: &[i16], ch: u32, kbps: u32, compact: bool) -> Result<(Vec<Vec<u8>>, f64)> {
    let mut e = AacEncoder::new(48000, ch, kbps * 1000)?;
    e.compact_silence = compact;
    let mut out: Vec<Vec<u8>> = Vec::new();
    let blk = aac::FRAME * ch as usize;
    let t = Instant::now();
    for c in pcm.chunks(blk) {
        if c.len() < blk {
            break;
        }
        let zero = c.iter().all(|&s| s == 0);
        e.encode(c, zero, &mut |f: &[u8]| out.push(f.to_vec()))?;
    }
    let secs = t.elapsed().as_secs_f64();
    e.drain(&mut |f: &[u8]| out.push(f.to_vec()))?;
    Ok((out, secs))
}

fn noise(n: usize, ch: usize, amp: f32) -> Vec<i16> {
    let mut x: u32 = 12345;
    let mut v = Vec::with_capacity(n * ch);
    let mut lp = [0f32; 2];
    for i in 0..n * ch {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        let w = (x as f32 / u32::MAX as f32) * 2.0 - 1.0;
        let c = i % ch;
        lp[c] = lp[c] * 0.9 + w * 0.1; // reddish noise
        let tone = (i / ch) as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48000.0;
        v.push(((lp[c] * 3.0 + tone.sin() * 0.3) * amp * 32767.0) as i16);
    }
    v
}

fn main() -> Result<()> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
    aac::mf_startup()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        Some("caps") => {
            for ch in [1u32, 2] {
                for kbps in [32u32, 48, 64, 80, 96, 112, 128, 160, 192, 256] {
                    let r = AacEncoder::new(48000, ch, kbps * 1000);
                    let size = r.ok().and_then(|mut e| {
                        let pcm = noise(48000, ch as usize, 0.3);
                        let mut out = Vec::new();
                        for c in pcm.chunks(1024 * ch as usize) { if c.len() == 1024 * ch as usize { e.encode(c, false, &mut |f: &[u8]| out.push(f.to_vec())).ok()?; } }
                        Some(out.iter().map(|f| f.len()).sum::<usize>() as f64 * 8.0 / (out.len() as f64 * 1024.0 / 48000.0) / 1000.0)
                    });
                    println!("ch {ch} {kbps:3} kbps: {}", size.map(|k| format!("ok, actual {k:.1} kbps")).unwrap_or("rejected".into()));
                }
            }
        }
        Some("bench") => {
            let secs = 60usize;
            for (name, ch, kbps, pcm) in [
                ("noise stereo 160", 2u32, 160u32, noise(48000 * secs, 2, 0.3)),
                ("zeros stereo 160", 2, 160, vec![0i16; 48000 * secs * 2]),
                ("noise stereo 128", 2, 128, noise(48000 * secs, 2, 0.3)),
                ("noise stereo 96", 2, 96, noise(48000 * secs, 2, 0.3)),
                ("noise mono 96", 1, 96, noise(48000 * secs, 1, 0.3)),
                ("zeros mono 96", 1, 96, vec![0i16; 48000 * secs]),
                ("noise mono 64", 1, 64, noise(48000 * secs, 1, 0.3)),
                ("noise mono 48", 1, 48, noise(48000 * secs, 1, 0.3)),
                ("noise stereo 192", 2, 192, noise(48000 * secs, 2, 0.3)),
            ] {
                let mut best = f64::MAX;
                let mut n = 0;
                for _ in 0..3 {
                    let (out, t) = encode_all(&pcm, ch, kbps)?;
                    best = best.min(t);
                    n = out.len();
                }
                println!("{name}: {n} frames, {:.1} ms per s of audio, {:.1} us per frame", best * 1000.0 / secs as f64, best * 1e6 / n as f64);
            }
        }
        Some("delay") => {
            for ch in [2u32, 1] {
                let mut pcm = vec![0i16; 48000 * 3 * ch as usize];
                for at in [48000usize, 72000] {
                    for c in 0..ch as usize { pcm[at * ch as usize + c] = 16000; }
                }
                let (out, _) = encode_all(&pcm, ch, 160)?;
                let path = format!("E:\\dev\\perf-tests\\audio\\delay{ch}.aac");
                let mut f = std::fs::File::create(&path)?;
                for fr in &out { f.write_all(&adts(fr, ch))?; }
                println!("ch {ch}: {} input blocks -> {} frames (sizes of first 4: {:?}) -> {path}", pcm.len() / ch as usize / 1024, out.len(), out.iter().take(4).map(|f| f.len()).collect::<Vec<_>>());
            }
        }
        Some("encode") => {
            let (inp, ch, kbps, outp) = (&args[1], args[2].parse::<u32>()?, args[3].parse::<u32>()?, &args[4]);
            let bytes = std::fs::read(inp)?;
            let pcm: Vec<i16> = bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
            let compact = args.get(5).map(|s| s == "compact").unwrap_or(false);
            let (out, t) = encode_opt(&pcm, ch, kbps, compact)?;
            let mut f = std::fs::File::create(outp)?;
            for fr in &out { f.write_all(&adts(fr, ch))?; }
            let bits: usize = out.iter().map(|f| f.len() * 8).sum();
            println!("{} frames, {:.1} kbps, {:.1} ms encode per s", out.len(), bits as f64 / (out.len() as f64 * 1024.0 / 48.0), t * 1000.0 / (pcm.len() as f64 / ch as f64 / 48000.0));
        }
        Some("mfdecode") => {
            // Decodes one audio stream with Media Foundation (the decoder Windows players use).
            use windows::Win32::Media::MediaFoundation::*;
            let (inp, idx, outp) = (&args[1], args[2].parse::<u32>()?, &args[3]);
            let url = newrecord_core::util::wide(inp);
            unsafe {
                let r = MFCreateSourceReaderFromURL(windows::core::PCWSTR(url.as_ptr()), None)?;
                r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
                r.SetStreamSelection(idx, true)?;
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
                r.SetCurrentMediaType(idx, None, &t)?;
                let cur = r.GetCurrentMediaType(idx)?;
                let ch = cur.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?;
                let mut out: Vec<u8> = Vec::new();
                let mut first_ts = None;
                let mut n = 0;
                loop {
                    let mut flags = 0u32;
                    let mut ts = 0i64;
                    let mut sample = None;
                    r.ReadSample(idx, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))?;
                    if let Some(s) = sample {
                        first_ts.get_or_insert(ts);
                        n += 1;
                        let b = s.ConvertToContiguousBuffer()?;
                        let mut p: *mut u8 = std::ptr::null_mut();
                        let mut len = 0u32;
                        b.Lock(&mut p, None, Some(&mut len))?;
                        out.extend_from_slice(std::slice::from_raw_parts(p, len as usize));
                        b.Unlock()?;
                    }
                    if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 || flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 { println!("decode error"); }
                        break;
                    }
                }
                std::fs::write(outp, &out)?;
                println!("{n} samples, {ch} ch, {} frames, first ts {:?} (100 ns)", out.len() / 4 / ch as usize, first_ts);
            }
        }
        _ => println!("aacbench caps | bench | delay | encode IN.s16 CH KBPS OUT.aac"),
    }
    Ok(())
}
