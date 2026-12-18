//! NVENC hardware encoder fed with D3D11 NV12 textures (no copies through system memory).

pub mod sys;

use crate::d3d::Gpu;
use anyhow::{anyhow, bail, Result};
use std::ffi::c_void;
use sys::*;
use windows::core::{s, w, Interface};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, ID3D11VideoProcessorOutputView};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

const API_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);
const fn struct_ver(v: u32) -> u32 {
    API_VERSION | (v << 16) | (0x7 << 28)
}
const FUNCTION_LIST_VER: u32 = struct_ver(2);
const OPEN_SESSION_VER: u32 = struct_ver(1);
const PRESET_CONFIG_VER: u32 = struct_ver(5) | (1 << 31);
const CONFIG_VER: u32 = struct_ver(9) | (1 << 31);
const RC_PARAMS_VER: u32 = struct_ver(1);
const INIT_PARAMS_VER: u32 = struct_ver(7) | (1 << 31);
const CREATE_BITSTREAM_VER: u32 = struct_ver(1);
const REGISTER_RESOURCE_VER: u32 = struct_ver(5);
const MAP_INPUT_VER: u32 = struct_ver(4);
const PIC_PARAMS_VER: u32 = struct_ver(7) | (1 << 31);
const LOCK_BITSTREAM_VER: u32 = struct_ver(2) | (1 << 31);
const SEQ_PARAM_VER: u32 = struct_ver(1);
const RECONFIGURE_PARAMS_VER: u32 = struct_ver(2) | (1 << 31);

const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> GUID {
    GUID { Data1: d1, Data2: d2, Data3: d3, Data4: d4 }
}
const CODEC_H264: GUID = guid(0x6bc82762, 0x4e63, 0x4ca4, [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf]);
const CODEC_HEVC: GUID = guid(0x790cdc88, 0x4522, 0x4d7b, [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03]);
const CODEC_AV1: GUID = guid(0x0a352289, 0x0aa7, 0x4759, [0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54]);
const PRESETS: [GUID; 7] = [
    guid(0xfc0a8d3e, 0x45f8, 0x4cf8, [0x80, 0xc7, 0x29, 0x88, 0x71, 0x59, 0x0e, 0xbf]),
    guid(0xf581cfb8, 0x88d6, 0x4381, [0x93, 0xf0, 0xdf, 0x13, 0xf9, 0xc2, 0x7d, 0xab]),
    guid(0x36850110, 0x3a07, 0x441f, [0x94, 0xd5, 0x36, 0x70, 0x63, 0x1f, 0x91, 0xf6]),
    guid(0x90a7b826, 0xdf06, 0x4862, [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81]),
    guid(0x21c6e6b4, 0x297a, 0x4cba, [0x99, 0x8f, 0xb6, 0xcb, 0xde, 0x72, 0xad, 0xe3]),
    guid(0x8e75c279, 0x6299, 0x4ab6, [0x83, 0x02, 0x0b, 0x21, 0x5a, 0x33, 0x5c, 0xf5]),
    guid(0x84848c12, 0x6f71, 0x4c13, [0x93, 0x1b, 0x53, 0xe2, 0x83, 0xf5, 0x79, 0x74]),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    /// Stable number for recovery journals (0 and 1 match the old HEVC flag).
    pub fn id(self) -> u8 {
        match self {
            Codec::H264 => 0,
            Codec::Hevc => 1,
            Codec::Av1 => 2,
        }
    }

    /// The settings name: "h264", "hevc" or "av1".
    pub fn key(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
            Codec::Av1 => "av1",
        }
    }

    fn guid(self) -> GUID {
        match self {
            Codec::H264 => CODEC_H264,
            Codec::Hevc => CODEC_HEVC,
            Codec::Av1 => CODEC_AV1,
        }
    }

    pub fn from_id(id: u8) -> Option<Self> {
        [Codec::H264, Codec::Hevc, Codec::Av1].into_iter().find(|c| c.id() == id)
    }

    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
            Codec::Av1 => "AV1",
        }
    }
}

/// How the encoder spends bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateControl {
    /// Constant bitrate `bitrate_kbps`: calm scenes (shop, augment cards) get as many bits as fights.
    Cbr,
    /// Constant quality: NVENC target quality (lower is better; H.264/HEVC 1-51, AV1 1-63), never above
    /// `bitrate_kbps`. Calm scenes take far fewer bits; busy ones get what they need up to the cap.
    ConstQuality(u8),
}

#[derive(Clone, Debug)]
pub struct EncoderConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// CBR: the bitrate. Constant quality: the peak rate (VBV cap).
    pub bitrate_kbps: u32,
    pub rate: RateControl,
    /// NVENC preset P1 (fastest) .. P7 (best quality).
    pub preset: u8,
    pub bframes: u32,
    /// Use B-frames as references (middle one of each run): cheaper B-frames at the same quality.
    pub bframe_ref: bool,
    pub lookahead: u32,
    pub spatial_aq: bool,
    pub temporal_aq: bool,
    /// Two-pass rate control: 0 off, 1 quarter resolution first pass, 2 full resolution.
    pub multipass: u8,
    /// Seconds between keyframes. Clips and seeks start from the keyframe before, so longer GOPs
    /// cost a little seek time and clip lead-in; keyframes are a large share of the bytes.
    pub keyframe_secs: u32,
    /// Constant-quality target between Arena rounds (shop, augment cards, waiting), when the
    /// recorder is told the game is calm; `None` keeps `rate` throughout.
    pub calm_quality: Option<u8>,
    /// AV1 only: encode 10-bit from the 8-bit input (finer steps in gradients and dark areas).
    pub ten_bit: bool,
}

/// AV1 constant-quality default. 10-bit CQ 35 scored like 8-bit CQ 34 (VMAF mean 0.2 lower, 1% low
/// 0.4 lower) at 89% of the size.
pub const AV1_CQ: u8 = 35;

/// How much lower the quality target is between Arena rounds than in fights (0 = no change). At 3,
/// a whole Jax game was 11% smaller; the calm parts scored 0.8 lower (1% low 2 lower), fights the
/// same.
pub const CALM_CQ_STEP: u8 = 3;

impl Default for EncoderConfig {
    fn default() -> Self {
        // Matches the measured Outplayed League output: H.264 1080p60 CBR 12 Mb/s, 1 s GOP, 2 B-frames, lookahead 8.
        Self {
            codec: Codec::H264,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 12_000,
            rate: RateControl::Cbr,
            preset: 3,
            bframes: 2,
            bframe_ref: false,
            lookahead: 8,
            spatial_aq: true,
            temporal_aq: false,
            multipass: 0,
            keyframe_secs: 1,
            calm_quality: None,
            ten_bit: false,
        }
    }
}

impl EncoderConfig {
    /// Smaller files at today's quality (perf pass, Dec 2026): constant quality `cq`, capped at the
    /// default 12 Mb/s, 3 B-frames with the middle one kept as a reference, temporal AQ. On a whole
    /// Arena game, AV1 at CQ 34 kept the VMAF lows at or above H.264 CBR 12 Mb/s (mean 0.7 lower)
    /// at 61% of the size; CQ 32: 71%, mean within 0.3; CQ 36: 52%, mean 1.3 lower. Preset P2:
    /// with these tools P2-P4 scored the same, and P2 keeps the encoder as busy as today's H.264.
    ///
    /// Size study (Dec 2026): keyframes every 2 s instead of 1 s: -10% at the same VMAF (seeks
    /// ~20 ms slower, clips keep up to 2 s of hidden lead-in); AV1 10-bit (AV1_CQ): -11%, about
    /// 1 point more encoder use. Between Arena rounds (shop, augment cards: 60% of a game, half
    /// its bytes) the target drops by CALM_CQ_STEP. Whole Jax game: 2.30 GB/h, 30% smaller than
    /// 8-bit CQ 34 with 1 s keyframes, VMAF 94.8 (fights 94.3) instead of 95.5 (94.7).
    pub fn compact(codec: Codec, cq: u8) -> Self {
        Self {
            codec,
            rate: RateControl::ConstQuality(cq),
            preset: 2,
            bframes: 3,
            bframe_ref: true,
            temporal_aq: true,
            keyframe_secs: 2,
            ten_bit: codec == Codec::Av1,
            calm_quality: Some(cq.saturating_add(CALM_CQ_STEP).min(63)),
            ..Self::default()
        }
    }

    /// Frames between a frame's decode and its display. NVENC's AV1 output is already in display order
    /// (B-frames travel as hidden frames inside the next shown frame's temporal unit).
    pub fn reorder_delay(&self) -> u32 {
        if self.codec == Codec::Av1 {
            0
        } else {
            self.bframes
        }
    }
}

pub struct Packet {
    /// Length-prefixed NAL units (MP4 sample format), parameter sets removed.
    pub data: Vec<u8>,
    /// Presentation index (frame number) as given at submit time.
    pub pts: i64,
    pub key: bool,
}

struct Slot {
    texture: ID3D11Texture2D,
    view: Option<ID3D11VideoProcessorOutputView>,
    registered: NV_ENC_REGISTERED_PTR,
    mapped: NV_ENC_INPUT_PTR,
    bitstream: NV_ENC_OUTPUT_PTR,
}

pub struct NvEncoder {
    api: NV_ENCODE_API_FUNCTION_LIST,
    enc: *mut c_void,
    slots: Vec<Slot>,
    next: usize,
    /// Slots submitted but not yet read back, oldest first.
    pending: std::collections::VecDeque<usize>,
    cfg: EncoderConfig,
    codec_private: Vec<u8>,
    /// The initialize parameters (pointing at `config`), kept for `set_quality`.
    init_params: Box<NV_ENC_INITIALIZE_PARAMS>,
    config: Box<NV_ENC_CONFIG>,
    _lib: HMODULE,
}

unsafe impl Send for NvEncoder {}

fn check(st: NVENCSTATUS, what: &str) -> Result<()> {
    if st == _NVENCSTATUS::NV_ENC_SUCCESS {
        Ok(())
    } else {
        Err(anyhow!("NVENC {what} failed: status {st}"))
    }
}

macro_rules! f {
    ($self:expr, $name:ident) => {
        $self.api.$name.ok_or_else(|| anyhow!(concat!("NVENC missing ", stringify!($name))))?
    };
}

/// What this PC can record with: the GPU and the codecs its NVIDIA encoder offers.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Support {
    pub gpu: String,
    /// Settings names ("h264", "hevc", "av1"); empty when there is no usable NVIDIA encoder.
    pub codecs: Vec<&'static str>,
    /// Why recording can't work here (no NVIDIA GPU, driver too old).
    pub error: Option<String>,
    /// The GPU encodes AV1 but Windows can't play it (no AV1 Video Extension), so AV1 is left out.
    pub av1_needs_extension: bool,
}

/// Checked once per run: it opens a short NVENC session.
pub fn support() -> Support {
    static S: std::sync::OnceLock<Support> = std::sync::OnceLock::new();
    S.get_or_init(|| {
        let gpu = match Gpu::new() {
            Ok(g) => g,
            Err(e) => return Support { error: Some(format!("{e:#}")), ..Default::default() },
        };
        match unsafe { encode_codecs(&gpu) } {
            Ok(mut c) => {
                // The replay HUD plays recordings through Windows (Media Foundation).
                let av1_needs_extension = c.contains(&Codec::Av1) && !crate::hud::can_play_av1();
                if av1_needs_extension {
                    c.retain(|&c| c != Codec::Av1);
                }
                Support { gpu: gpu.adapter_name.clone(), codecs: c.iter().map(|c| c.key()).collect(), error: None, av1_needs_extension }
            }
            Err(e) => Support { gpu: gpu.adapter_name.clone(), codecs: Vec::new(), error: Some(format!("{e:#}")), av1_needs_extension: false },
        }
    })
    .clone()
}

/// `cfg` if this GPU can encode its codec, else H.264 at the same size and bitrate (AV1 needs an
/// RTX 40 or newer, HEVC a GTX 900 or newer).
pub fn usable(cfg: EncoderConfig) -> EncoderConfig {
    let s = support();
    if s.codecs.is_empty() || s.codecs.contains(&cfg.codec.key()) || cfg.codec == Codec::H264 {
        return cfg;
    }
    log::warn!("{} can't record {}; recording H.264", s.gpu, cfg.codec.name());
    EncoderConfig { codec: Codec::H264, width: cfg.width, height: cfg.height, fps: cfg.fps, bitrate_kbps: cfg.bitrate_kbps, ..EncoderConfig::default() }
}

unsafe fn open_session(gpu: &Gpu) -> Result<(NV_ENCODE_API_FUNCTION_LIST, *mut c_void, HMODULE)> {
    let lib = LoadLibraryW(w!("nvEncodeAPI64.dll")).map_err(|e| anyhow!("NVIDIA encoder not available (nvEncodeAPI64.dll): {e}"))?;
    let create = GetProcAddress(lib, s!("NvEncodeAPICreateInstance")).ok_or_else(|| anyhow!("NvEncodeAPICreateInstance missing"))?;
    let create: unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS = std::mem::transmute(create);
    let mut api: NV_ENCODE_API_FUNCTION_LIST = std::mem::zeroed();
    api.version = FUNCTION_LIST_VER;
    check(create(&mut api), "create instance (driver too old?)")?;
    let mut open: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS = std::mem::zeroed();
    open.version = OPEN_SESSION_VER;
    open.deviceType = _NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX;
    open.device = gpu.device.as_raw();
    open.apiVersion = API_VERSION;
    let mut enc: *mut c_void = std::ptr::null_mut();
    let open_fn = api.nvEncOpenEncodeSessionEx.ok_or_else(|| anyhow!("no open session"))?;
    check(open_fn(&mut open, &mut enc), "open session")?;
    Ok((api, enc, lib))
}

unsafe fn encode_codecs(gpu: &Gpu) -> Result<Vec<Codec>> {
    let (api, enc, _lib) = open_session(gpu)?;
    let list = || -> Result<Vec<GUID>> {
        let mut n = 0u32;
        check(api.nvEncGetEncodeGUIDCount.ok_or_else(|| anyhow!("no codec count"))?(enc, &mut n), "count codecs")?;
        let mut v: Vec<GUID> = vec![std::mem::zeroed(); n as usize];
        let mut got = 0u32;
        check(api.nvEncGetEncodeGUIDs.ok_or_else(|| anyhow!("no codec list"))?(enc, v.as_mut_ptr(), n, &mut got), "list codecs")?;
        v.truncate(got as usize);
        Ok(v)
    };
    let guids = list();
    if let Some(d) = api.nvEncDestroyEncoder {
        d(enc);
    }
    let same = |a: &GUID, b: &GUID| (a.Data1, a.Data2, a.Data3, a.Data4) == (b.Data1, b.Data2, b.Data3, b.Data4);
    Ok([Codec::H264, Codec::Hevc, Codec::Av1].into_iter().filter(|c| guids.as_ref().is_ok_and(|g| g.iter().any(|x| same(x, &c.guid())))).collect())
}

impl NvEncoder {
    pub fn new(gpu: &Gpu, cfg: EncoderConfig) -> Result<Self> {
        unsafe {
            let (api, enc, lib) = open_session(gpu)?;
            let mut me = Self {
                api,
                enc,
                slots: Vec::new(),
                next: 0,
                pending: Default::default(),
                cfg: cfg.clone(),
                codec_private: Vec::new(),
                init_params: Box::new(std::mem::zeroed()),
                config: Box::new(std::mem::zeroed()),
                _lib: lib,
            };
            me.init(gpu)?;
            Ok(me)
        }
    }

    unsafe fn init(&mut self, gpu: &Gpu) -> Result<()> {
        let cfg = self.cfg.clone();
        let codec = cfg.codec.guid();
        let preset = PRESETS[(cfg.preset.clamp(1, 7) - 1) as usize];
        let tuning = NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_HIGH_QUALITY;

        let mut pc: NV_ENC_PRESET_CONFIG = std::mem::zeroed();
        pc.version = PRESET_CONFIG_VER;
        pc.presetCfg.version = CONFIG_VER;
        check(f!(self, nvEncGetEncodePresetConfigEx)(self.enc, codec, preset, tuning, &mut pc), "preset config")?;
        let mut c = pc.presetCfg;
        c.version = CONFIG_VER;
        let gop = cfg.fps * cfg.keyframe_secs.clamp(1, 10);
        c.gopLength = gop;
        c.frameIntervalP = cfg.bframes as i32 + 1;
        let rc = &mut c.rcParams;
        rc.version = RC_PARAMS_VER;
        let rate = cfg.bitrate_kbps * 1000;
        match cfg.rate {
            RateControl::Cbr => {
                rc.rateControlMode = _NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR;
                rc.averageBitRate = rate;
            }
            RateControl::ConstQuality(q) => {
                rc.rateControlMode = _NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_VBR;
                rc.averageBitRate = 0; // no average target: quality decides, the cap below limits peaks
                rc.targetQuality = q.max(1);
                rc.targetQualityLSB = 0;
            }
        }
        rc.maxBitRate = rate;
        rc.vbvBufferSize = rate;
        rc.vbvInitialDelay = rate;
        rc.multiPass = match cfg.multipass {
            1 => _NV_ENC_MULTI_PASS::NV_ENC_TWO_PASS_QUARTER_RESOLUTION,
            2 => _NV_ENC_MULTI_PASS::NV_ENC_TWO_PASS_FULL_RESOLUTION,
            _ => _NV_ENC_MULTI_PASS::NV_ENC_MULTI_PASS_DISABLED,
        };
        rc.set_enableAQ(cfg.spatial_aq as u32);
        rc.set_enableTemporalAQ(cfg.temporal_aq as u32);
        if cfg.lookahead > 0 {
            rc.set_enableLookahead(1);
            rc.lookaheadDepth = cfg.lookahead as u16;
        }
        let bref = if cfg.bframe_ref && cfg.bframes > 0 {
            _NV_ENC_BFRAME_REF_MODE::NV_ENC_BFRAME_REF_MODE_MIDDLE
        } else {
            _NV_ENC_BFRAME_REF_MODE::NV_ENC_BFRAME_REF_MODE_DISABLED
        };
        // BT.709 limited range, matching the video processor output.
        match cfg.codec {
            Codec::H264 => {
                let h = &mut c.encodeCodecConfig.h264Config;
                h.idrPeriod = gop;
                h.set_repeatSPSPPS(0);
                h.chromaFormatIDC = 1;
                h.useBFramesAsRef = bref;
                let v = &mut h.h264VUIParameters;
                v.videoSignalTypePresentFlag = 1;
                v.videoFormat = 5;
                v.videoFullRangeFlag = 0;
                v.colourDescriptionPresentFlag = 1;
                v.colourPrimaries = 1;
                v.transferCharacteristics = 1;
                v.colourMatrix = 1;
            }
            Codec::Hevc => {
                let h = &mut c.encodeCodecConfig.hevcConfig;
                h.idrPeriod = gop;
                h.set_repeatSPSPPS(0);
                h.useBFramesAsRef = bref;
                let v = &mut h.hevcVUIParameters;
                v.videoSignalTypePresentFlag = 1;
                v.videoFormat = 5;
                v.videoFullRangeFlag = 0;
                v.colourDescriptionPresentFlag = 1;
                v.colourPrimaries = 1;
                v.transferCharacteristics = 1;
                v.colourMatrix = 1;
            }
            Codec::Av1 => {
                let a = &mut c.encodeCodecConfig.av1Config;
                a.idrPeriod = gop;
                // Sequence header on every keyframe, so clips cut at any keyframe decode on their own.
                a.set_repeatSeqHdr(1);
                a.set_outputAnnexBFormat(0); // low-overhead OBUs with sizes, as MP4 wants
                a.set_chromaFormatIDC(1);
                a.useBFramesAsRef = bref;
                a.colorPrimaries = 1;
                a.transferCharacteristics = 1;
                a.matrixCoefficients = 1;
                a.colorRange = 0;
                if cfg.ten_bit {
                    a.inputBitDepth = _NV_ENC_BIT_DEPTH::NV_ENC_BIT_DEPTH_8;
                    a.outputBitDepth = _NV_ENC_BIT_DEPTH::NV_ENC_BIT_DEPTH_10;
                }
            }
        }

        let mut ip: NV_ENC_INITIALIZE_PARAMS = std::mem::zeroed();
        ip.version = INIT_PARAMS_VER;
        ip.encodeGUID = codec;
        ip.presetGUID = preset;
        ip.encodeWidth = cfg.width;
        ip.encodeHeight = cfg.height;
        ip.darWidth = cfg.width;
        ip.darHeight = cfg.height;
        ip.frameRateNum = cfg.fps;
        ip.frameRateDen = 1;
        ip.enablePTD = 1;
        ip.encodeConfig = &mut c;
        ip.maxEncodeWidth = cfg.width;
        ip.maxEncodeHeight = cfg.height;
        ip.tuningInfo = tuning;
        ip.bufferFormat = _NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12;
        check(f!(self, nvEncInitializeEncoder)(self.enc, &mut ip), "initialize")?;
        *self.config = c;
        *self.init_params = ip;
        self.init_params.encodeConfig = &mut *self.config;

        // Enough slots for the B-frame and lookahead delay plus headroom.
        let n = (cfg.bframes + cfg.lookahead + 4) as usize;
        for _ in 0..n {
            let texture = gpu.create_nv12(cfg.width, cfg.height)?;
            let mut rr: NV_ENC_REGISTER_RESOURCE = std::mem::zeroed();
            rr.version = REGISTER_RESOURCE_VER;
            rr.resourceType = _NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
            rr.width = cfg.width;
            rr.height = cfg.height;
            rr.resourceToRegister = texture.as_raw();
            rr.bufferFormat = _NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12;
            rr.bufferUsage = _NV_ENC_BUFFER_USAGE::NV_ENC_INPUT_IMAGE;
            check(f!(self, nvEncRegisterResource)(self.enc, &mut rr), "register texture")?;
            let mut bb: NV_ENC_CREATE_BITSTREAM_BUFFER = std::mem::zeroed();
            bb.version = CREATE_BITSTREAM_VER;
            check(f!(self, nvEncCreateBitstreamBuffer)(self.enc, &mut bb), "bitstream buffer")?;
            self.slots.push(Slot {
                view: None,
                texture,
                registered: rr.registeredResource,
                mapped: std::ptr::null_mut(),
                bitstream: bb.bitstreamBuffer,
            });
        }

        // Parameter sets for the MP4 sample description.
        let mut buf = vec![0u8; 1024];
        let mut out_size: u32 = 0;
        let mut sp: NV_ENC_SEQUENCE_PARAM_PAYLOAD = std::mem::zeroed();
        sp.version = SEQ_PARAM_VER;
        sp.inBufferSize = buf.len() as u32;
        sp.spsppsBuffer = buf.as_mut_ptr() as *mut c_void;
        sp.outSPSPPSPayloadSize = &mut out_size;
        check(f!(self, nvEncGetSequenceParams)(self.enc, &mut sp), "sequence params")?;
        buf.truncate(out_size as usize);
        self.codec_private = match cfg.codec {
            Codec::H264 => avcc_from_annexb(&buf)?,
            Codec::Hevc => hvcc_from_annexb(&buf)?,
            Codec::Av1 => av1c_from_obus(&buf)?,
        };
        Ok(())
    }

    /// Creates the converter output views for the encoder's input textures (must be called once).
    pub fn attach_views(&mut self, gpu: &Gpu, conv: &crate::d3d::Converter) -> Result<()> {
        for s in &mut self.slots {
            s.view = Some(conv.output_view(gpu, &s.texture)?);
        }
        Ok(())
    }

    pub fn codec_private(&self) -> &[u8] {
        &self.codec_private
    }

    /// Changes the constant-quality target from the next frame on (no keyframe, no new stream
    /// headers); for calm scenes. No-op at constant bitrate or when `q` is already the target.
    pub fn set_quality(&mut self, q: u8) -> Result<()> {
        let RateControl::ConstQuality(_) = self.cfg.rate else { return Ok(()) };
        if self.config.rcParams.targetQuality == q.max(1) {
            return Ok(());
        }
        unsafe {
            self.config.rcParams.targetQuality = q.max(1);
            self.init_params.encodeConfig = &mut *self.config;
            let mut rp: NV_ENC_RECONFIGURE_PARAMS = std::mem::zeroed();
            rp.version = RECONFIGURE_PARAMS_VER;
            rp.reInitEncodeParams = *self.init_params;
            check(f!(self, nvEncReconfigureEncoder)(self.enc, &mut rp), "reconfigure")
        }
    }

    pub fn config(&self) -> &EncoderConfig {
        &self.cfg
    }

    /// The input texture to fill for the next frame, and its converter output view.
    pub fn next_input(&self) -> (&ID3D11Texture2D, &ID3D11VideoProcessorOutputView) {
        let s = &self.slots[self.next];
        (&s.texture, s.view.as_ref().expect("attach_views not called"))
    }

    /// The input texture to fill for the next frame (when it is filled by a copy, not the converter).
    pub fn next_texture(&self) -> &ID3D11Texture2D {
        &self.slots[self.next].texture
    }

    /// The input texture used by the most recent submitted frame (for repeating it).
    pub fn previous_input(&self) -> Option<&ID3D11Texture2D> {
        self.pending.back().map(|&i| &self.slots[i].texture).or_else(|| {
            let i = (self.next + self.slots.len() - 1) % self.slots.len();
            Some(&self.slots[i].texture)
        })
    }

    /// Encodes the texture returned by `next_input` as frame `pts`; finished packets go to `out`.
    pub fn encode(&mut self, pts: i64, out: &mut Vec<Packet>) -> Result<()> {
        unsafe {
            let idx = self.next;
            if self.pending.contains(&idx) {
                bail!("encoder slots exhausted");
            }
            self.next = (self.next + 1) % self.slots.len();
            let mut mp: NV_ENC_MAP_INPUT_RESOURCE = std::mem::zeroed();
            mp.version = MAP_INPUT_VER;
            mp.registeredResource = self.slots[idx].registered;
            check(f!(self, nvEncMapInputResource)(self.enc, &mut mp), "map input")?;
            self.slots[idx].mapped = mp.mappedResource;

            let mut pp: NV_ENC_PIC_PARAMS = std::mem::zeroed();
            pp.version = PIC_PARAMS_VER;
            pp.inputWidth = self.cfg.width;
            pp.inputHeight = self.cfg.height;
            pp.inputBuffer = mp.mappedResource;
            pp.bufferFmt = mp.mappedBufferFmt;
            pp.outputBitstream = self.slots[idx].bitstream;
            pp.pictureStruct = _NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME;
            pp.inputTimeStamp = pts as u64;
            self.pending.push_back(idx);
            let st = f!(self, nvEncEncodePicture)(self.enc, &mut pp);
            if st != _NVENCSTATUS::NV_ENC_SUCCESS && st != _NVENCSTATUS::NV_ENC_ERR_NEED_MORE_INPUT {
                check(st, "encode picture")?;
            }
            // Read back frames once they are older than the B-frame + lookahead delay (as NVIDIA's
            // sample encoder does); locking blocks until that frame is done.
            let delay = self.slots.len() - 1;
            self.drain_to(delay, out)
        }
    }

    /// Sends end-of-stream and collects every remaining packet.
    pub fn flush(&mut self, out: &mut Vec<Packet>) -> Result<()> {
        unsafe {
            let mut pp: NV_ENC_PIC_PARAMS = std::mem::zeroed();
            pp.version = PIC_PARAMS_VER;
            pp.encodePicFlags = _NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_EOS;
            let st = f!(self, nvEncEncodePicture)(self.enc, &mut pp);
            if st != _NVENCSTATUS::NV_ENC_SUCCESS && st != _NVENCSTATUS::NV_ENC_ERR_NEED_MORE_INPUT {
                check(st, "end of stream")?;
            }
            self.drain_to(0, out)
        }
    }

    unsafe fn drain_to(&mut self, keep: usize, out: &mut Vec<Packet>) -> Result<()> {
        while self.pending.len() > keep {
            let idx = self.pending.pop_front().unwrap();
            let mut lb: NV_ENC_LOCK_BITSTREAM = std::mem::zeroed();
            lb.version = LOCK_BITSTREAM_VER;
            lb.outputBitstream = self.slots[idx].bitstream;
            check(f!(self, nvEncLockBitstream)(self.enc, &mut lb), "lock bitstream")?;
            let data = std::slice::from_raw_parts(lb.bitstreamBufferPtr as *const u8, lb.bitstreamSizeInBytes as usize);
            // AV1 intra-only frames are not random access points: only key frames (IDR) are.
            let key = lb.pictureType == _NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_IDR
                || (lb.pictureType == _NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_I && self.cfg.codec != Codec::Av1);
            let data = match self.cfg.codec {
                Codec::Av1 => av1_sample(data),
                c => annexb_to_lp(data, c),
            };
            let pkt = Packet { data, pts: lb.outputTimeStamp as i64, key };
            check(f!(self, nvEncUnlockBitstream)(self.enc, self.slots[idx].bitstream), "unlock bitstream")?;
            if !self.slots[idx].mapped.is_null() {
                f!(self, nvEncUnmapInputResource)(self.enc, self.slots[idx].mapped);
                self.slots[idx].mapped = std::ptr::null_mut();
            }
            out.push(pkt);
        }
        Ok(())
    }
}

impl Drop for NvEncoder {
    fn drop(&mut self) {
        unsafe {
            for s in &mut self.slots {
                if !s.mapped.is_null() {
                    if let Some(f) = self.api.nvEncUnmapInputResource {
                        f(self.enc, s.mapped);
                    }
                }
                if let Some(f) = self.api.nvEncDestroyBitstreamBuffer {
                    f(self.enc, s.bitstream);
                }
                if let Some(f) = self.api.nvEncUnregisterResource {
                    f(self.enc, s.registered);
                }
            }
            if let Some(f) = self.api.nvEncDestroyEncoder {
                f(self.enc);
            }
        }
    }
}

/// Position of the next 00 00 01 start code at or after `i`. Skips 8 bytes at a time while they
/// hold no zero byte (a start code has to begin with one), so compressed slice data is crossed fast.
fn find_start_code(d: &[u8], mut i: usize) -> Option<usize> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    while i + 2 < d.len() {
        if let Some(w) = d.get(i..i + 8) {
            let w = u64::from_le_bytes(w.try_into().unwrap());
            if w.wrapping_sub(LO) & !w & HI == 0 {
                i += 8;
                continue;
            }
        }
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// NAL units of an Annex B stream (without start codes or the zero bytes before them).
struct Nals<'a> {
    data: &'a [u8],
    start: Option<usize>,
}

impl<'a> Nals<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, start: find_start_code(data, 0).map(|p| p + 3) }
    }
}

impl<'a> Iterator for Nals<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<&'a [u8]> {
        let s = self.start?;
        match find_start_code(self.data, s) {
            Some(p) => {
                self.start = Some(p + 3);
                let mut end = p;
                while end > s && self.data[end - 1] == 0 {
                    end -= 1;
                }
                Some(&self.data[s..end])
            }
            None => {
                self.start = None;
                (s < self.data.len()).then(|| &self.data[s..])
            }
        }
    }
}

/// Splits an Annex B stream into NAL units (without start codes).
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    Nals::new(data).collect()
}

fn nal_type(nal: &[u8], codec: Codec) -> u8 {
    match codec {
        Codec::Hevc => (nal[0] >> 1) & 0x3f,
        _ => nal[0] & 0x1f,
    }
}

fn is_param_or_aud(t: u8, codec: Codec) -> bool {
    match codec {
        Codec::Hevc => matches!(t, 32 | 33 | 34 | 35),
        _ => matches!(t, 7 | 8 | 9),
    }
}

/// Annex B -> 4-byte length-prefixed NAL units, dropping parameter sets and access unit delimiters.
pub fn annexb_to_lp(data: &[u8], codec: Codec) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    for nal in Nals::new(data) {
        if nal.is_empty() || is_param_or_aud(nal_type(nal, codec), codec) {
            continue;
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

fn avcc_from_annexb(data: &[u8]) -> Result<Vec<u8>> {
    let nals = split_annexb(data);
    let sps = nals.iter().find(|n| !n.is_empty() && n[0] & 0x1f == 7).ok_or_else(|| anyhow!("no SPS"))?;
    let pps = nals.iter().find(|n| !n.is_empty() && n[0] & 0x1f == 8).ok_or_else(|| anyhow!("no PPS"))?;
    let mut v = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
    v.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    v.extend_from_slice(sps);
    v.push(1);
    v.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    v.extend_from_slice(pps);
    if matches!(sps[1], 100 | 110 | 122 | 144) {
        // High profile extension: 4:2:0, 8-bit, no SPS extensions.
        v.extend_from_slice(&[0xfc | 1, 0xf8, 0xf8, 0]);
    }
    Ok(v)
}

/// Removes emulation-prevention bytes (00 00 03 -> 00 00).
fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn hvcc_from_annexb(data: &[u8]) -> Result<Vec<u8>> {
    let nals = split_annexb(data);
    let find = |t: u8| nals.iter().find(|n| n.len() > 2 && (n[0] >> 1) & 0x3f == t).copied();
    let vps = find(32).ok_or_else(|| anyhow!("no VPS"))?;
    let sps = find(33).ok_or_else(|| anyhow!("no SPS"))?;
    let pps = find(34).ok_or_else(|| anyhow!("no PPS"))?;
    // general profile_tier_level sits at a fixed place in the SPS: after the 2-byte NAL header and 1 byte
    // (sps_video_parameter_set_id, max_sub_layers_minus1, temporal_id_nesting_flag).
    let s = unescape(sps);
    if s.len() < 15 {
        bail!("SPS too short");
    }
    let ptl = &s[3..15]; // 12 bytes: profile space/tier/idc, 32 compat flags, 48 constraint flags, level
    let mut v = Vec::new();
    v.push(1); // configurationVersion
    v.extend_from_slice(&ptl[0..1]); // general_profile_space, tier_flag, profile_idc
    v.extend_from_slice(&ptl[1..5]); // compatibility flags
    v.extend_from_slice(&ptl[5..11]); // constraint indicator flags
    v.push(ptl[11]); // level_idc
    v.extend_from_slice(&[0xf0, 0x00]); // min_spatial_segmentation_idc = 0
    v.push(0xfc); // parallelismType = 0
    v.push(0xfc | 1); // chroma_format_idc = 1 (4:2:0)
    v.push(0xf8); // bit_depth_luma_minus8 = 0
    v.push(0xf8); // bit_depth_chroma_minus8 = 0
    v.extend_from_slice(&[0, 0]); // avgFrameRate
    v.push(0x0f | (1 << 3)); // constantFrameRate=0, numTemporalLayers=1, temporalIdNested=1, lengthSizeMinusOne=3
    v.push(3); // numOfArrays
    for (t, nal) in [(32u8, vps), (33, sps), (34, pps)] {
        v.push(0x80 | t); // array_completeness=1
        v.extend_from_slice(&1u16.to_be_bytes());
        v.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        v.extend_from_slice(nal);
    }
    Ok(v)
}

// ---------- AV1 ----------

/// One OBU of a low-overhead AV1 stream: (type, whole OBU bytes, payload range within them).
fn next_obu(data: &[u8]) -> Option<(u8, &[u8], std::ops::Range<usize>)> {
    let h = *data.first()?;
    let kind = (h >> 3) & 0x0f;
    let mut p = 1 + ((h >> 2) & 1) as usize; // extension byte
    let len = if h & 0x02 != 0 {
        let mut v = 0usize;
        for i in 0..8 {
            let b = *data.get(p)?;
            p += 1;
            v |= ((b & 0x7f) as usize) << (7 * i);
            if b & 0x80 == 0 {
                break;
            }
        }
        v
    } else {
        data.len() - p
    };
    let end = p.checked_add(len).filter(|&e| e <= data.len())?;
    Some((kind, &data[..end], p..end))
}

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;
const OBU_PADDING: u8 = 15;

/// An encoder temporal unit as an MP4 sample: temporal delimiters and padding removed (AV1-ISOBMFF 2.4).
pub fn av1_sample(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut rest = data;
    while let Some((kind, obu, _)) = next_obu(rest) {
        if kind != OBU_TEMPORAL_DELIMITER && kind != OBU_PADDING {
            out.extend_from_slice(obu);
        }
        rest = &rest[obu.len()..];
    }
    out
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn f(&mut self, n: u32) -> Result<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.d.get(self.pos / 8).ok_or_else(|| anyhow!("AV1 sequence header too short"))?;
            v = (v << 1) | ((byte >> (7 - self.pos % 8)) & 1) as u32;
            self.pos += 1;
        }
        Ok(v)
    }
    fn uvlc(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while self.f(1)? == 0 {
            zeros += 1;
            if zeros >= 32 {
                bail!("bad uvlc");
            }
        }
        Ok(self.f(zeros)? + ((1u64 << zeros) - 1) as u32)
    }
}

/// av1C (AV1CodecConfigurationRecord) from the encoder's sequence header OBU.
fn av1c_from_obus(data: &[u8]) -> Result<Vec<u8>> {
    let mut rest = data;
    let (obu, payload) = loop {
        let (kind, obu, range) = next_obu(rest).ok_or_else(|| anyhow!("no AV1 sequence header"))?;
        if kind == OBU_SEQUENCE_HEADER {
            break (obu, &obu[range]);
        }
        rest = &rest[obu.len()..];
    };
    let mut b = Bits { d: payload, pos: 0 };
    let profile = b.f(3)?;
    let _still = b.f(1)?;
    let reduced = b.f(1)?;
    let (level, tier);
    if reduced == 1 {
        level = b.f(5)?;
        tier = 0;
    } else {
        let mut decoder_model = 0;
        let mut delay_len = 0;
        if b.f(1)? == 1 {
            // timing_info
            b.f(32)?;
            b.f(32)?;
            if b.f(1)? == 1 {
                b.uvlc()?;
            }
            decoder_model = b.f(1)?;
            if decoder_model == 1 {
                delay_len = b.f(5)? + 1;
                b.f(32)?;
                b.f(5)?;
                b.f(5)?;
            }
        }
        let initial_display_delay = b.f(1)?;
        let points = b.f(5)? + 1;
        let (mut l0, mut t0) = (0, 0);
        for i in 0..points {
            b.f(12)?;
            let l = b.f(5)?;
            let t = if l > 7 { b.f(1)? } else { 0 };
            if i == 0 {
                (l0, t0) = (l, t);
            }
            if decoder_model == 1 && b.f(1)? == 1 {
                b.f(delay_len)?;
                b.f(delay_len)?;
                b.f(1)?;
            }
            if initial_display_delay == 1 && b.f(1)? == 1 {
                b.f(4)?;
            }
        }
        level = l0;
        tier = t0;
    }
    let wbits = b.f(4)? + 1;
    let hbits = b.f(4)? + 1;
    b.f(wbits)?;
    b.f(hbits)?;
    if reduced == 0 && b.f(1)? == 1 {
        b.f(4)?;
        b.f(3)?;
    }
    b.f(3)?; // 128x128 superblocks, filter intra, intra edge filter
    if reduced == 0 {
        b.f(4)?; // interintra, masked compound, warped motion, dual filter
        let order_hint = b.f(1)?;
        if order_hint == 1 {
            b.f(2)?;
        }
        let screen_content = if b.f(1)? == 1 { 2 } else { b.f(1)? };
        if screen_content > 0 && b.f(1)? == 0 {
            b.f(1)?;
        }
        if order_hint == 1 {
            b.f(3)?;
        }
    }
    b.f(3)?; // superres, cdef, restoration
    // color_config
    let high_bitdepth = b.f(1)?;
    let twelve_bit = if profile == 2 && high_bitdepth == 1 { b.f(1)? } else { 0 };
    let mono = if profile == 1 { 0 } else { b.f(1)? };
    let (mut cp, mut tc, mut mc) = (2, 2, 2);
    if b.f(1)? == 1 {
        cp = b.f(8)?;
        tc = b.f(8)?;
        mc = b.f(8)?;
    }
    let (ssx, ssy, csp);
    if mono == 1 {
        b.f(1)?;
        (ssx, ssy, csp) = (1, 1, 0);
    } else if cp == 1 && tc == 13 && mc == 0 {
        (ssx, ssy, csp) = (0, 0, 0);
    } else {
        b.f(1)?; // color_range
        let (x, y) = match profile {
            0 => (1, 1),
            1 => (0, 0),
            _ if twelve_bit == 1 => {
                let x = b.f(1)?;
                (x, if x == 1 { b.f(1)? } else { 0 })
            }
            _ => (1, 0),
        };
        ssx = x;
        ssy = y;
        csp = if x == 1 && y == 1 { b.f(2)? } else { 0 };
    }
    let mut v = vec![
        0x81, // marker, version 1
        ((profile << 5) | level) as u8,
        ((tier << 7) | (high_bitdepth << 6) | (twelve_bit << 5) | (mono << 4) | (ssx << 3) | (ssy << 2) | csp) as u8,
        0, // no initial_presentation_delay
    ];
    v.extend_from_slice(obu);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn av1c_from_nvenc_sequence_header() {
        // Sequence header OBU from a real RTX 4070 SUPER AV1 encode (1920x1080 8-bit 4:2:0, level 4.1),
        // after a temporal delimiter as NVENC emits it. FFmpeg writes the same av1C for that stream.
        let seq = [0x0a, 0x0e, 0x00, 0x00, 0x00, 0x4a, 0xab, 0xbf, 0xc3, 0x70, 0x08, 0x66, 0x40, 0x40, 0x40, 0x41];
        let mut tu = vec![0x12, 0x00];
        tu.extend_from_slice(&seq);
        let c = av1c_from_obus(&tu).unwrap();
        assert_eq!(&c[..4], &[0x81, 0x09, 0x0c, 0x00]);
        assert_eq!(&c[4..], &seq);
        assert_eq!(av1_sample(&tu), seq.to_vec());
    }

    /// The byte-by-byte splitter this module used before (reference for the fast one).
    fn split_reference(data: &[u8]) -> Vec<&[u8]> {
        let mut nals = Vec::new();
        let mut i = 0;
        let mut start: Option<usize> = None;
        while i + 2 < data.len() {
            if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                if let Some(s) = start {
                    let mut end = i;
                    while end > s && data[end - 1] == 0 {
                        end -= 1;
                    }
                    nals.push(&data[s..end]);
                }
                i += 3;
                start = Some(i);
            } else {
                i += 1;
            }
        }
        if let Some(s) = start {
            if s < data.len() {
                nals.push(&data[s..]);
            }
        }
        nals
    }

    /// cargo test --release -p newrecord-core --lib -- --ignored --nocapture annexb_speed
    #[test]
    #[ignore]
    fn annexb_speed() {
        // A 25 KB access unit like NVENC's at 12 Mb/s, 60 fps: AUD, SEI, then one slice of random
        // (CABAC-like) bytes with emulation prevention.
        let mut x: u64 = 88172645463325252;
        let mut d = vec![0, 0, 0, 1, 9, 0xf0, 0, 0, 0, 1, 6, 5, 16, 0xaa, 0x80, 0, 0, 0, 1, 0x41];
        let mut zeros = 0;
        while d.len() < 25_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let b = (x >> 24) as u8;
            if zeros >= 2 && b <= 3 {
                d.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            d.push(b);
        }
        let n = 20_000;
        let t = std::time::Instant::now();
        let mut sum = 0;
        for _ in 0..n {
            sum += split_reference(std::hint::black_box(&d)).len();
        }
        let old = t.elapsed();
        let t = std::time::Instant::now();
        for _ in 0..n {
            sum += annexb_to_lp(std::hint::black_box(&d), Codec::H264).len();
        }
        let new = t.elapsed();
        println!("25 KB packet: old split {:.1} us, new split+convert {:.1} us ({sum})", old.as_secs_f64() * 1e6 / n as f64, new.as_secs_f64() * 1e6 / n as f64);
    }

    #[test]
    fn split_matches_reference() {
        // Pseudo-random streams with many zeros, start codes of 3 and 4 bytes, empty NALs and odd tails.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut rnd = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for case in 0..3000 {
            let len = (rnd() % 400) as usize;
            let mut d = Vec::with_capacity(len + 8);
            while d.len() < len {
                match rnd() % 16 {
                    0 => d.extend_from_slice(&[0, 0, 1]),
                    1 => d.extend_from_slice(&[0, 0, 0, 1]),
                    2..=5 => d.push(0),
                    6 => d.push(1),
                    _ => d.push((rnd() % 256) as u8),
                }
            }
            if case % 3 == 0 {
                d.splice(0..0, [0, 0, 0, 1]);
            }
            assert_eq!(split_annexb(&d), split_reference(&d), "case {case}");
            for codec in [Codec::H264, Codec::Hevc] {
                let mut lp = Vec::new();
                for nal in split_reference(&d) {
                    if nal.is_empty() || is_param_or_aud(nal_type(nal, codec), codec) {
                        continue;
                    }
                    lp.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    lp.extend_from_slice(nal);
                }
                assert_eq!(annexb_to_lp(&d, codec), lp, "case {case}");
            }
        }
    }
}
