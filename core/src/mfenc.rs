//! Hardware video encoder of AMD and Intel graphics cards, through Windows (Media Foundation). Fed with
//! D3D11 NV12 textures, like `nvenc`. It runs without B-frames and at a bitrate instead of a constant
//! quality: what "quality 70" means differs per driver, a bitrate means the same everywhere.

use crate::d3d::{Converter, Gpu};
use crate::nvenc::{self, Codec, EncoderConfig, Packet, RateControl};
use anyhow::{anyhow, bail, Context, Result};
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID, VARIANT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;

/// Input textures: more than any driver keeps waiting at these settings.
const SLOTS: usize = 24;
/// An encoder that says nothing for this long has failed.
const PATIENCE: Duration = Duration::from_secs(3);

struct Slot {
    texture: ID3D11Texture2D,
    view: Option<ID3D11VideoProcessorOutputView>,
    /// The frame in it that the encoder still works on.
    busy: Option<i64>,
}

/// A packet as the encoder made it.
struct Raw {
    data: Vec<u8>,
    pts: i64,
    key: bool,
}

pub struct MfEncoder {
    mft: IMFTransform,
    events: IMFMediaEventGenerator,
    api: Option<ICodecAPI>,
    _manager: IMFDXGIDeviceManager,
    context: ID3D11DeviceContext,
    /// Stream numbers of the encoder's input and output.
    ids: (u32, u32),
    cfg: EncoderConfig,
    codec_private: Vec<u8>,
    slots: Vec<Slot>,
    next: usize,
    last: Option<usize>,
    /// Frames the encoder has asked for and not been given yet.
    wanted: u32,
    drained: bool,
    last_key: i64,
}

fn subtype(c: Codec) -> GUID {
    match c {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
        Codec::Av1 => MFVideoFormat_AV1,
    }
}

/// `cfg` as this encoder runs it: 8-bit, no B-frames, one bitrate for fights and calm scenes.
fn fitted(cfg: EncoderConfig) -> EncoderConfig {
    EncoderConfig { bframes: 0, bframe_ref: false, lookahead: 0, ten_bit: false, calm_quality: None, ..cfg }
}

/// Average and peak bits per second. Where NVENC would keep a constant quality under the cap, this
/// spends two thirds of the cap on average.
fn bitrates(cfg: &EncoderConfig) -> (u32, u32) {
    let peak = cfg.bitrate_kbps * 1000;
    match cfg.rate {
        RateControl::Cbr => (peak, peak),
        RateControl::ConstQuality(_) => (peak / 3 * 2, peak),
    }
}

/// Whether a packet can be decoded without the ones before it.
fn is_key(data: &[u8], codec: Codec, clean_point: bool) -> bool {
    match codec {
        Codec::H264 => nvenc::split_annexb(data).iter().any(|n| n.first().is_some_and(|b| b & 0x1f == 5)),
        Codec::Hevc => nvenc::split_annexb(data).iter().any(|n| n.first().is_some_and(|b| matches!((b >> 1) & 0x3f, 16..=21))),
        Codec::Av1 => clean_point,
    }
}

/// The hardware encoders for `codec` that Windows lists on this very graphics card.
fn listed(gpu: &Gpu, codec: Codec) -> Result<Vec<IMFActivate>> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs: IMFAttributes = attrs.ok_or_else(|| anyhow!("no attributes"))?;
        let luid = gpu.device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?.AdapterLuid;
        let mut id = luid.LowPart.to_le_bytes().to_vec();
        id.extend_from_slice(&luid.HighPart.to_le_bytes());
        attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, &id)?;
        let out = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype(codec) };
        let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, None, Some(&out), &attrs, &mut acts, &mut n)?;
        let mut v = Vec::new();
        if !acts.is_null() {
            v.extend((0..n as usize).filter_map(|i| std::ptr::read(acts.add(i))));
            CoTaskMemFree(Some(acts as *const _));
        }
        Ok(v)
    }
}

/// The formats this graphics card really records: each one encodes a few frames first.
pub fn codecs(gpu: &Gpu) -> Result<Vec<Codec>> {
    let mut error = None;
    let mut good = Vec::new();
    for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
        match MfEncoder::new(gpu, EncoderConfig { codec, ..Default::default() }) {
            Ok(_) => good.push(codec),
            Err(e) => {
                log::info!("{}: no {} ({e:#})", gpu.adapter_name, codec.name());
                error.get_or_insert(e);
            }
        }
    }
    match error {
        Some(e) if good.is_empty() => Err(e),
        _ => Ok(good),
    }
}

impl MfEncoder {
    /// Needs COM on this thread.
    pub fn new(gpu: &Gpu, cfg: EncoderConfig) -> Result<Self> {
        let cfg = fitted(cfg);
        crate::aac::mf_startup()?;
        let mut last = anyhow!("no {} encoder on this graphics card", cfg.codec.name());
        for i in 0..listed(gpu, cfg.codec)?.len() {
            // Listed anew each time: an entry only ever starts one encoder.
            let entry = || listed(gpu, cfg.codec)?.into_iter().nth(i).ok_or_else(|| anyhow!("the encoder went away"));
            // The MP4 needs the stream's headers before the first frame, and drivers only give them with
            // it: a first encoder makes a few empty frames, a second one with the same settings records.
            let made = Self::headers(gpu, &entry()?, &cfg).and_then(|h| Ok((h, Self::open(gpu, &entry()?, &cfg, SLOTS)?)));
            match made {
                Ok((headers, mut me)) => {
                    me.codec_private = headers;
                    return Ok(me);
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn headers(gpu: &Gpu, act: &IMFActivate, cfg: &EncoderConfig) -> Result<Vec<u8>> {
        const FRAMES: i64 = 6;
        let mut me = Self::open(gpu, act, cfg, FRAMES as usize + 1)?;
        let mut raw = Vec::new();
        for k in 0..FRAMES {
            me.submit(k, &mut raw)?;
        }
        me.finish(&mut raw)?;
        if raw.len() != FRAMES as usize || !raw[0].key || raw.iter().enumerate().any(|(i, r)| r.pts != i as i64) {
            bail!("test encode: {} of {FRAMES} frames, in order: {:?}", raw.len(), raw.iter().map(|r| (r.pts, r.key)).collect::<Vec<_>>());
        }
        let blob = unsafe {
            me.mft.GetOutputCurrentType(me.ids.1).and_then(|t| {
                let mut b = vec![0u8; t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
                t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut b, None).map(|_| b)
            })
        };
        nvenc::stream_headers(cfg.codec, &raw[0].data).or_else(|e| match blob {
            Ok(b) => nvenc::stream_headers(cfg.codec, &b),
            Err(_) => Err(e),
        })
    }

    fn open(gpu: &Gpu, act: &IMFActivate, cfg: &EncoderConfig, slots: usize) -> Result<Self> {
        unsafe {
            let mft: IMFTransform = act.ActivateObject().context("start encoder")?;
            if let Ok(a) = mft.GetAttributes() {
                a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
            let (mut i, mut o) = ([0u32], [0u32]);
            let ids = if mft.GetStreamIDs(&mut i, &mut o).is_ok() { (i[0], o[0]) } else { (0, 0) };
            let (mut token, mut manager) = (0u32, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager: IMFDXGIDeviceManager = manager.ok_or_else(|| anyhow!("no device manager"))?;
            manager.ResetDevice(&gpu.device, token)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize).context("encoder on this GPU")?;

            // Drivers differ in what they take; one that is refused stays at the driver's default.
            // Before the output type: some are fixed by it.
            let (mean, peak) = bitrates(cfg);
            let gop = cfg.fps * cfg.keyframe_secs.clamp(1, 10);
            let api = mft.cast::<ICodecAPI>().ok();
            let set = |id: &GUID, v: u32| {
                if let Some(Err(e)) = api.as_ref().map(|a| a.SetValue(id, &VARIANT::from(v))) {
                    log::debug!("encoder setting {id:?}={v}: {e}");
                }
            };
            let mode = if mean == peak { eAVEncCommonRateControlMode_CBR } else { eAVEncCommonRateControlMode_PeakConstrainedVBR };
            set(&CODECAPI_AVEncCommonRateControlMode, mode.0 as u32);
            set(&CODECAPI_AVEncCommonMeanBitRate, mean);
            if mean != peak {
                set(&CODECAPI_AVEncCommonMaxBitRate, peak);
            }
            set(&CODECAPI_AVEncMPVGOPSize, gop);
            if cfg.codec != Codec::Av1 {
                set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            }

            let common = |sub: &GUID| -> Result<IMFMediaType> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(&MF_MT_SUBTYPE, sub)?;
                t.SetUINT64(&MF_MT_FRAME_SIZE, (cfg.width as u64) << 32 | cfg.height as u64)?;
                t.SetUINT64(&MF_MT_FRAME_RATE, (cfg.fps as u64) << 32 | 1)?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                // BT.709 limited range, matching the video processor output.
                t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
                t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
                Ok(t)
            };
            let t = common(&subtype(cfg.codec))?;
            t.SetUINT32(&MF_MT_AVG_BITRATE, mean)?;
            t.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, gop)?;
            let profile = match cfg.codec {
                Codec::H264 => eAVEncH264VProfile_High.0,
                Codec::Hevc => eAVEncH265VProfile_Main_420_8.0,
                Codec::Av1 => eAVEncAV1VProfile_Main_420_8.0,
            };
            t.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
            mft.SetOutputType(ids.1, &t, 0).context("output format")?;
            mft.SetInputType(ids.0, &common(&MFVideoFormat_NV12)?, 0).context("input format")?;

            let events: IMFMediaEventGenerator = mft.cast().context("not a hardware encoder")?;
            let slots = (0..slots)
                .map(|_| Ok(Slot { texture: gpu.create_nv12_shared(cfg.width, cfg.height)?, view: None, busy: None }))
                .collect::<Result<Vec<_>>>()?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                mft,
                events,
                api,
                _manager: manager,
                context: gpu.context.clone(),
                ids,
                cfg: cfg.clone(),
                codec_private: Vec::new(),
                slots,
                next: 0,
                last: None,
                wanted: 0,
                drained: false,
                last_key: 0,
            })
        }
    }

    /// Creates the converter output views for the encoder's input textures (must be called once).
    pub fn attach_views(&mut self, gpu: &Gpu, conv: &Converter) -> Result<()> {
        for s in &mut self.slots {
            s.view = Some(conv.output_view(gpu, &s.texture)?);
        }
        Ok(())
    }

    pub fn codec_private(&self) -> &[u8] {
        &self.codec_private
    }

    pub fn config(&self) -> &EncoderConfig {
        &self.cfg
    }

    pub fn next_input(&self) -> (&ID3D11Texture2D, &ID3D11VideoProcessorOutputView) {
        let s = &self.slots[self.next];
        (&s.texture, s.view.as_ref().expect("attach_views not called"))
    }

    pub fn next_texture(&self) -> &ID3D11Texture2D {
        &self.slots[self.next].texture
    }

    pub fn previous_input(&self) -> Option<&ID3D11Texture2D> {
        self.last.map(|i| &self.slots[i].texture)
    }

    /// Encodes the texture returned by `next_input` as frame `pts`; finished packets go to `out`.
    pub fn encode(&mut self, pts: i64, out: &mut Vec<Packet>) -> Result<()> {
        let mut raw = Vec::new();
        self.submit(pts, &mut raw)?;
        self.hand_over(raw, out);
        Ok(())
    }

    /// Sends end-of-stream and collects every remaining packet.
    pub fn flush(&mut self, out: &mut Vec<Packet>) -> Result<()> {
        let mut raw = Vec::new();
        self.finish(&mut raw)?;
        self.hand_over(raw, out);
        Ok(())
    }

    fn hand_over(&self, raw: Vec<Raw>, out: &mut Vec<Packet>) {
        out.extend(raw.into_iter().map(|r| {
            let data = match self.cfg.codec {
                Codec::Av1 => nvenc::av1_sample(&r.data),
                c => nvenc::annexb_to_lp(&r.data, c),
            };
            Packet { data, pts: r.pts, key: r.key }
        }));
    }

    fn submit(&mut self, pts: i64, raw: &mut Vec<Raw>) -> Result<()> {
        self.wait(raw, |me| me.wanted > 0).context("encoder takes no frames")?;
        let idx = self.next;
        unsafe {
            // A driver that ignores the keyframe distance is asked for each one: clips start on them.
            let gop = (self.cfg.fps * self.cfg.keyframe_secs.clamp(1, 10)) as i64;
            if pts - self.last_key > gop + self.slots.len() as i64 {
                self.last_key = pts;
                if let Some(a) = &self.api {
                    let _ = a.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
                }
            }
            let fps = self.cfg.fps as i64;
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &self.slots[idx].texture, 0, false)?;
            buffer.SetCurrentLength(self.cfg.width * self.cfg.height * 3 / 2)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts * 10_000_000 / fps)?;
            sample.SetSampleDuration(10_000_000 / fps)?;
            // Drivers read the texture on their own device: what was drawn has to be on its way.
            self.context.Flush();
            self.mft.ProcessInput(self.ids.0, &sample, 0).context("encode frame")?;
        }
        self.wanted -= 1;
        self.slots[idx].busy = Some(pts);
        self.last = Some(idx);
        while self.pump(raw)? {}
        // The next frame is drawn into a texture the encoder is done with.
        let n = self.slots.len();
        let free = move |me: &Self| (1..=n).map(|i| (idx + i) % n).find(|&i| me.slots[i].busy.is_none());
        self.wait(raw, |me| free(me).is_some()).context("encoder keeps every frame")?;
        self.next = free(self).unwrap_or(idx);
        Ok(())
    }

    fn finish(&mut self, raw: &mut Vec<Raw>) -> Result<()> {
        unsafe {
            self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        self.wait(raw, |me| me.drained).context("encoder doesn't finish")
    }

    fn wait(&mut self, raw: &mut Vec<Raw>, ready: impl Fn(&Self) -> bool) -> Result<()> {
        let mut quiet = Instant::now();
        loop {
            while self.pump(raw)? {
                quiet = Instant::now();
            }
            if ready(self) {
                return Ok(());
            }
            if quiet.elapsed() > PATIENCE {
                bail!("no answer from the encoder");
            }
            std::thread::sleep(Duration::from_micros(500));
        }
    }

    /// Handles one waiting message from the encoder; false when there is none.
    fn pump(&mut self, raw: &mut Vec<Raw>) -> Result<bool> {
        unsafe {
            let ev = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                Ok(ev) => ev,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(false),
                Err(e) => return Err(e.into()),
            };
            ev.GetStatus()?.ok().context("encoder")?;
            match MF_EVENT_TYPE(ev.GetType()? as i32) {
                t if t == METransformNeedInput => self.wanted += 1,
                t if t == METransformHaveOutput => self.take(raw)?,
                t if t == METransformDrainComplete => self.drained = true,
                _ => {}
            }
            Ok(true)
        }
    }

    fn take(&mut self, raw: &mut Vec<Raw>) -> Result<()> {
        unsafe {
            let info = self.mft.GetOutputStreamInfo(self.ids.1)?;
            let theirs = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 != 0;
            let mine = if theirs {
                None
            } else {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(self.cfg.width * self.cfg.height * 3 / 2))?)?;
                Some(s)
            };
            let mut bufs = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: self.ids.1, pSample: ManuallyDrop::new(mine), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
            let mut status = 0u32;
            let r = self.mft.ProcessOutput(0, &mut bufs, &mut status);
            let [mut b] = bufs;
            let sample = ManuallyDrop::take(&mut b.pSample);
            ManuallyDrop::drop(&mut b.pEvents);
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let t = self.mft.GetOutputAvailableType(self.ids.1, 0)?;
                    self.mft.SetOutputType(self.ids.1, &t, 0).context("changed output format")?;
                    return Ok(());
                }
                Err(e) => return Err(e).context("encoded frame"),
            }
            let s = sample.ok_or_else(|| anyhow!("no encoded frame"))?;
            let pts = (s.GetSampleTime()? as f64 * self.cfg.fps as f64 / 1e7).round() as i64;
            let clean = s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let b = s.ConvertToContiguousBuffer()?;
            let mut p: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            b.Lock(&mut p, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(p, len as usize).to_vec();
            b.Unlock()?;
            let key = is_key(&data, self.cfg.codec, clean);
            if key {
                self.last_key = self.last_key.max(pts);
            }
            if let Some(s) = self.slots.iter_mut().find(|s| s.busy == Some(pts)) {
                s.busy = None;
            }
            raw.push(Raw { data, pts, key });
            Ok(())
        }
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.mft.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyframes_are_found() {
        // Access unit delimiter, SPS, then the picture: IDR (type 5) or not (type 1).
        let au = |t: u8| [&[0, 0, 0, 1, 9, 0xf0, 0, 0, 0, 1, 0x67, 1, 0, 0, 1][..], &[0x60 | t, 0x88, 0x80]].concat();
        assert!(is_key(&au(5), Codec::H264, false));
        assert!(!is_key(&au(1), Codec::H264, true), "a clean point alone is not an IDR picture");
        assert!(is_key(&[0, 0, 1, 19 << 1, 1, 0xaf], Codec::Hevc, false));
        assert!(!is_key(&[0, 0, 1, 1 << 1, 1, 0xaf], Codec::Hevc, false));
        assert!(is_key(&[0x12, 0], Codec::Av1, true));
    }

    #[test]
    fn settings_fit_every_driver() {
        let c = fitted(EncoderConfig::compact(Codec::Av1, 35));
        assert_eq!((c.bframes, c.ten_bit, c.calm_quality, c.reorder_delay()), (0, false, None, 0));
        assert_eq!(bitrates(&c), (8_000_000, 12_000_000));
        let c = fitted(EncoderConfig::default());
        assert_eq!((bitrates(&c), c.reorder_delay()), ((12_000_000, 12_000_000), 0));
    }
}
