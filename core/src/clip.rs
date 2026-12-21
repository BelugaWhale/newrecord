//! Clips with the key presses drawn into the picture. The stretch is decoded and encoded again on the
//! GPU (Media Foundation's decoder, the video processor, NVENC); the sound is copied as it is. The
//! player draws the keys, so this only gets finished pictures of them and where each goes in every
//! frame: a clip looks exactly like the replay.

use crate::d3d::Gpu;
use crate::mp4::{self, ClipWriter, TrackDef, TrackKind};
use crate::encoder::Encoder;
use crate::nvenc::{Codec, EncoderConfig, Packet, RateControl};
use crate::recorder::VIDEO_TIMESCALE;
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::mem::ManuallyDrop;
use std::path::Path;
use windows::core::{Interface, GUID, HSTRING, PROPVARIANT};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

/// The keys of one clip, drawn by the player at the video's size.
#[derive(Deserialize, Clone, Debug)]
pub struct KeyArt {
    /// The part of the picture they are in (x, y, width, height), all even.
    pub area: [u32; 4],
    pub sprites: Vec<Sprite>,
    /// The video frame `rows[0]` is for; frame n is shown from n / `fps` seconds on.
    pub first: i64,
    pub fps: u32,
    /// For each frame, the keys in it: sprite, x and y in the area, opacity.
    pub rows: Vec<Vec<(usize, f32, f32, f32)>>,
}

impl KeyArt {
    pub fn from_file(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct Sprite {
    pub w: usize,
    pub h: usize,
    /// Red, green, blue, alpha (not premultiplied), base64.
    pub rgba: String,
}

fn unbase64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|c| *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Draws one frame's keys into `out` (the area, blue green red alpha, not premultiplied).
fn compose(area: (usize, usize), sprites: &[(usize, usize, Vec<u8>)], row: &[(usize, f32, f32, f32)], out: &mut [u8]) {
    let (w, h) = area;
    out.fill(0);
    // The newest key comes first: drawn last, on top.
    for &(i, x, y, alpha) in row.iter().rev() {
        let Some((sw, sh, px)) = sprites.get(i) else { continue };
        let (x, y) = (x.round() as i64, y.round() as i64);
        for sy in 0..*sh {
            let ty = y + sy as i64;
            if ty < 0 || ty >= h as i64 {
                continue;
            }
            for sx in 0..*sw {
                let tx = x + sx as i64;
                if tx < 0 || tx >= w as i64 {
                    continue;
                }
                let s = &px[(sy * sw + sx) * 4..][..4];
                let a = s[3] as f32 / 255.0 * alpha.clamp(0.0, 1.0);
                if a <= 0.0 {
                    continue;
                }
                let d = &mut out[(ty as usize * w + tx as usize) * 4..][..4];
                let da = d[3] as f32 / 255.0;
                let oa = a + da * (1.0 - a);
                for (c, sc) in [(0, 2), (1, 1), (2, 0)] {
                    d[c] = ((s[sc] as f32 * a + d[c] as f32 * da * (1.0 - a)) / oa).round() as u8;
                }
                d[3] = (oa * 255.0).round() as u8;
            }
        }
    }
}

/// Reads a video's frames in order, decoded on the GPU.
struct Decoder {
    reader: IMFSourceReader,
    /// The time Media Foundation gives the video's first frame.
    zero: i64,
}

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

impl Decoder {
    fn open(gpu: &Gpu, path: &Path, ten_bit: bool) -> Result<Self> {
        unsafe {
            let (mut token, mut manager) = (0u32, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(|| anyhow!("no device manager"))?;
            manager.ResetDevice(&gpu.device, token)?;
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 2)?;
            let attrs = attrs.ok_or_else(|| anyhow!("no attributes"))?;
            attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &manager)?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs).context("open the video")?;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(VIDEO, true)?;
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, if ten_bit { &MFVideoFormat_P010 } else { &MFVideoFormat_NV12 })?;
            reader.SetCurrentMediaType(VIDEO, None, &t).context("this PC has no decoder for the video")?;
            let mut d = Self { reader, zero: 0 };
            d.zero = d.next()?.ok_or_else(|| anyhow!("the video is empty"))?.0;
            Ok(d)
        }
    }

    /// Goes to the keyframe before `secs`.
    fn seek(&self, secs: f64) -> Result<()> {
        let at = PROPVARIANT::from((secs * 1e7) as i64 + self.zero);
        unsafe { self.reader.SetCurrentPosition(&GUID::zeroed(), &at).context("seek") }
    }

    /// The next frame: its time (100 ns), texture and index in the texture array.
    fn next(&self) -> Result<Option<(i64, IMFSample, ID3D11Texture2D, u32)>> {
        unsafe {
            loop {
                let (mut flags, mut t, mut sample) = (0u32, 0i64, None);
                self.reader.ReadSample(VIDEO, 0, None, Some(&mut flags), Some(&mut t), Some(&mut sample)).context("decode")?;
                if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                    bail!("the decoder stopped");
                }
                if let Some(s) = sample {
                    let b: IMFDXGIBuffer = s.GetBufferByIndex(0)?.cast().context("the frame is not on the GPU")?;
                    let mut tex: Option<ID3D11Texture2D> = None;
                    b.GetResource(&ID3D11Texture2D::IID, &mut tex as *mut _ as *mut _)?;
                    return Ok(Some((t, s, tex.ok_or_else(|| anyhow!("no texture"))?, b.GetSubresourceIndex()?)));
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    return Ok(None);
                }
            }
        }
    }
}

/// Puts the keys on a decoded frame and writes it to the encoder's texture, in one GPU pass.
struct Painter {
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    overlay: ID3D11Texture2D,
    overlay_view: ID3D11VideoProcessorInputView,
    outputs: Vec<(usize, ID3D11VideoProcessorOutputView)>,
}

impl Painter {
    fn new(gpu: &Gpu, w: u32, h: u32, area: [u32; 4]) -> Result<Self> {
        unsafe {
            let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: w,
                InputHeight: h,
                OutputFrameRate: rate,
                OutputWidth: w,
                OutputHeight: h,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
            };
            let enumerator = gpu.video_device.CreateVideoProcessorEnumerator(&desc).context("video processor enumerator")?;
            let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
            enumerator.GetVideoProcessorCaps(&mut caps)?;
            if caps.MaxInputStreams < 2 {
                bail!("the GPU can't put pictures over video");
            }
            let processor = gpu.video_device.CreateVideoProcessor(&enumerator, 0).context("video processor")?;
            let vc = &gpu.video_context;
            let [ax, ay, aw, ah] = area.map(|v| v as i32);
            let full = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
            vc.VideoProcessorSetOutputTargetRect(&processor, true, Some(&full));
            for (i, from, to) in [(0, full, full), (1, RECT { left: 0, top: 0, right: aw, bottom: ah }, RECT { left: ax, top: ay, right: ax + aw, bottom: ay + ah })] {
                vc.VideoProcessorSetStreamFrameFormat(&processor, i, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
                vc.VideoProcessorSetStreamAutoProcessingMode(&processor, i, false);
                vc.VideoProcessorSetStreamSourceRect(&processor, i, true, Some(&from));
                vc.VideoProcessorSetStreamDestRect(&processor, i, true, Some(&to));
            }
            vc.VideoProcessorSetStreamAlpha(&processor, 1, true, 1.0);
            let vc1: ID3D11VideoContext1 = vc.cast()?;
            vc1.VideoProcessorSetStreamColorSpace1(&processor, 0, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            vc1.VideoProcessorSetStreamColorSpace1(&processor, 1, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            vc1.VideoProcessorSetOutputColorSpace1(&processor, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            let desc = D3D11_TEXTURE2D_DESC {
                Width: area[2],
                Height: area[3],
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut overlay = None;
            gpu.device.CreateTexture2D(&desc, None, Some(&mut overlay))?;
            let overlay = overlay.ok_or_else(|| anyhow!("no overlay texture"))?;
            let overlay_view = input_view(gpu, &enumerator, &overlay, 0)?;
            Ok(Self { enumerator, processor, overlay, overlay_view, outputs: Vec::new() })
        }
    }

    fn set_keys(&self, gpu: &Gpu, bgra: &[u8], width: u32) {
        unsafe { gpu.context.UpdateSubresource(&self.overlay, 0, None, bgra.as_ptr() as *const _, width * 4, 0) };
    }

    fn paint(&mut self, gpu: &Gpu, frame: &ID3D11Texture2D, index: u32, keys: bool, out: &ID3D11Texture2D) -> Result<()> {
        let id = out.as_raw() as usize;
        if !self.outputs.iter().any(|o| o.0 == id) {
            let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut v = None;
            unsafe { gpu.video_device.CreateVideoProcessorOutputView(out, &self.enumerator, &desc, Some(&mut v))? };
            self.outputs.push((id, v.ok_or_else(|| anyhow!("no output view"))?));
        }
        let view = &self.outputs.iter().find(|o| o.0 == id).unwrap().1;
        let stream = |v: ID3D11VideoProcessorInputView| D3D11_VIDEO_PROCESSOR_STREAM { Enable: true.into(), pInputSurface: ManuallyDrop::new(Some(v)), ..Default::default() };
        let mut streams = vec![stream(input_view(gpu, &self.enumerator, frame, index)?)];
        if keys {
            streams.push(stream(self.overlay_view.clone()));
        }
        unsafe {
            let r = gpu.video_context.VideoProcessorBlt(&self.processor, view, 0, &streams);
            streams.iter_mut().for_each(|s| ManuallyDrop::drop(&mut s.pInputSurface));
            r.context("draw the keys")
        }
    }
}

fn input_view(gpu: &Gpu, e: &ID3D11VideoProcessorEnumerator, tex: &ID3D11Texture2D, index: u32) -> Result<ID3D11VideoProcessorInputView> {
    let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
        FourCC: 0,
        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: index } },
    };
    let mut v = None;
    unsafe { gpu.video_device.CreateVideoProcessorInputView(tex, e, &desc, Some(&mut v))? };
    v.ok_or_else(|| anyhow!("no input view"))
}

/// Saves `from..to` seconds of `src` as `dst` with the keys drawn in. Returns its length in seconds.
pub fn cut_with_keys(src: &Path, dst: &Path, from: f64, to: f64, art: &KeyArt) -> Result<f64> {
    let r = draw(src, dst, from, to, art);
    if r.is_err() {
        let _ = std::fs::remove_file(dst);
        let _ = std::fs::remove_file(mp4::journal_path(dst));
    }
    r
}

fn draw(src: &Path, dst: &Path, from: f64, to: f64, art: &KeyArt) -> Result<f64> {
    let v = mp4::video_info(src)?;
    let (from, to) = (from.clamp(0.0, v.secs), to.clamp(0.0, v.secs));
    if to - from < 0.1 {
        bail!("clip too short");
    }
    let [ax, ay, aw, ah] = art.area;
    if art.area.iter().any(|v| v % 2 != 0) || aw == 0 || ah == 0 || ax + aw > v.width || ay + ah > v.height {
        bail!("the keys don't fit the picture");
    }
    let sprites = art
        .sprites
        .iter()
        .map(|s| unbase64(&s.rgba).filter(|p| p.len() == s.w * s.h * 4).map(|p| (s.w, s.h, p)).ok_or_else(|| anyhow!("bad key picture")))
        .collect::<Result<Vec<_>>>()?;
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().context("COM")? };
    crate::aac::mf_startup()?;
    let gpu = Gpu::new()?;
    // Near the recording's own quality, as these frames are encoded a second time.
    let mut cfg = match v.codec {
        Codec::Av1 => EncoderConfig { bitrate_kbps: 20_000, calm_quality: None, ..EncoderConfig::compact(Codec::Av1, 31) },
        c => EncoderConfig { codec: c, bitrate_kbps: 18_000, rate: RateControl::Cbr, ..Default::default() },
    };
    (cfg.width, cfg.height, cfg.fps) = (v.width, v.height, v.fps);
    let dec = Decoder::open(&gpu, src, v.ten_bit)?;
    let mut enc = Encoder::new(&gpu, cfg)?;
    let cfg = enc.config().clone();
    let mut painter = Painter::new(&gpu, v.width, v.height, art.area)?;

    // The frame on screen at `from` is the first one; an edit list hides what comes before `from`.
    let first = (from * v.fps as f64 + 1e-3).floor() as i64;
    let end = (to * v.fps as f64 - 1e-3).ceil() as i64;
    let dur = (VIDEO_TIMESCALE / v.fps) as i64;
    let b = cfg.reorder_delay() as i64;
    let def = TrackDef {
        kind: TrackKind::Video { codec: cfg.codec, width: v.width, height: v.height, codec_private: enc.codec_private().to_vec() },
        timescale: VIDEO_TIMESCALE,
        name: "Video".into(),
        start_offset: b * dur + ((from * VIDEO_TIMESCALE as f64).round() as i64 - first * dur).max(0),
        enabled: true,
    };
    let mut out = ClipWriter::create(src, dst, from, to, def)?;
    let (mut pkts, mut j) = (Vec::new(), 0i64);
    let mut write = |pkts: &mut Vec<Packet>| -> Result<()> {
        for p in pkts.drain(..) {
            out.video(&p.data, j * dur, ((p.pts + b - j) * dur).max(0) as i32, p.key)?;
            j += 1;
        }
        Ok(())
    };
    let mut pic = vec![0u8; (aw * ah * 4) as usize];
    let mut drawn: Option<&[(usize, f32, f32, f32)]> = None;
    let mut done = 0i64;
    dec.seek(from)?;
    while first + done < end {
        let Some((t, _keep, tex, index)) = dec.next()? else { break };
        let n = ((t - dec.zero) as f64 * v.fps as f64 / 1e7).round() as i64;
        if n < first + done {
            continue;
        }
        if n >= end {
            break;
        }
        // The keys are placed by time, whatever the two frame rates are.
        let row = (n as f64 * art.fps as f64 / v.fps as f64 + 1e-3).floor() as i64 - art.first;
        let row = usize::try_from(row).ok().and_then(|r| art.rows.get(r)).map(Vec::as_slice).unwrap_or(&[]);
        if !row.is_empty() && drawn != Some(row) {
            compose((aw as usize, ah as usize), &sprites, row, &mut pic);
            painter.set_keys(&gpu, &pic, aw);
            drawn = Some(row);
        }
        // A frame missing in the video: the next one stands in, so the sound stays in step.
        while first + done <= n {
            painter.paint(&gpu, &tex, index, !row.is_empty(), enc.next_texture())?;
            enc.encode(done, &mut pkts)?;
            write(&mut pkts)?;
            done += 1;
        }
    }
    if done == 0 {
        bail!("no frames in that stretch");
    }
    enc.flush(&mut pkts)?;
    write(&mut pkts)?;
    out.finish()?;
    Ok(to - from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_reads() {
        assert_eq!(unbase64("bmV3cmVjb3Jk").unwrap(), b"newrecord");
        assert_eq!(unbase64("/+8=").unwrap(), [0xFF, 0xEF]);
        assert!(unbase64("a b").is_none());
    }

    #[test]
    fn keys_are_composed_newest_on_top() {
        // Two 2x1 sprites: red, and blue at half alpha.
        let s = vec![(2, 1, vec![255, 0, 0, 255, 255, 0, 0, 255]), (2, 1, vec![0, 0, 255, 128, 0, 0, 255, 128])];
        let mut out = vec![9u8; 4 * 4];
        compose((4, 1), &s, &[(0, 1.0, 0.0, 1.0), (1, 0.0, 0.0, 1.0)], &mut out);
        assert_eq!(&out[0..4], [255, 0, 0, 128], "only blue, see-through (blue green red alpha)");
        assert_eq!((&out[4..8], &out[8..12], &out[12..16]), (&[0, 0, 255, 255][..], &[0, 0, 255, 255][..], &[0; 4][..]), "red on top, then nothing");
        // Fading, and partly outside.
        compose((4, 1), &s, &[(0, 3.0, 0.0, 0.5)], &mut out);
        assert_eq!((&out[8..12], &out[12..16]), (&[0; 4][..], &[0, 0, 255, 128][..]));
    }
}
