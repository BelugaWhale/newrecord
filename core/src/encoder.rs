//! The PC's video encoder: NVENC on NVIDIA cards, Windows' own way to the encoder of any other card.

use crate::d3d::{Converter, Gpu};
use crate::mfenc::MfEncoder;
use crate::nvenc::{self, Codec, EncoderConfig, NvEncoder, Packet};
use anyhow::{anyhow, Result};
use std::sync::OnceLock;
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, ID3D11VideoProcessorOutputView};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

/// What this PC can record with: the graphics card and the formats its encoder offers.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Support {
    pub gpu: String,
    /// Settings names ("h264", "hevc", "av1"); empty when no graphics card here has a usable encoder.
    pub codecs: Vec<&'static str>,
    /// Why recording can't work here (no hardware encoder, driver too old).
    pub error: Option<String>,
    /// The GPU encodes AV1 but Windows can't play it (no AV1 Video Extension), so AV1 is left out.
    pub av1_needs_extension: bool,
    /// Encodes through Windows (AMD, Intel) instead of NVENC.
    pub through_windows: bool,
    /// The graphics card to record with.
    #[serde(skip)]
    pub luid: Option<i64>,
}

/// Checked once per run: each graphics card, best first, until one encodes a test. For testing,
/// NEWRECORD_ENCODER=windows skips NVENC, NEWRECORD_ENCODER=none finds nothing.
pub fn support() -> Support {
    static S: OnceLock<Support> = OnceLock::new();
    S.get_or_init(|| {
        // On its own thread: Media Foundation wants COM set up its way, whoever asks.
        std::thread::spawn(|| {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            check()
        })
        .join()
        .unwrap_or_else(|_| Support { error: Some("the encoder check failed".into()), ..Default::default() })
    })
    .clone()
}

fn check() -> Support {
    let asked = std::env::var("NEWRECORD_ENCODER").unwrap_or_default();
    let mut first: Option<Support> = None;
    for a in Gpu::adapters().unwrap_or_default() {
        let mut fail = |e: anyhow::Error| {
            first.get_or_insert(Support { gpu: a.name.clone(), error: Some(format!("{e:#}")), ..Default::default() });
        };
        if asked == "none" {
            fail(anyhow!("no encoder (test)"));
            continue;
        }
        let gpu = match Gpu::on(&a) {
            Ok(g) => g,
            Err(e) => {
                fail(e);
                continue;
            }
        };
        if a.nvidia() && asked != "windows" {
            match nvenc::codecs(&gpu) {
                Ok(c) if !c.is_empty() => return found(&gpu, a.luid, c, false),
                Ok(_) => fail(anyhow!("no NVIDIA encoder")),
                Err(e) => fail(e),
            }
        }
        match crate::mfenc::codecs(&gpu) {
            Ok(c) if !c.is_empty() => return found(&gpu, a.luid, c, true),
            Ok(_) => {}
            Err(e) => fail(e),
        }
    }
    first.unwrap_or_else(|| Support { error: Some("no graphics card found".into()), ..Default::default() })
}

fn found(gpu: &Gpu, luid: i64, mut c: Vec<Codec>, through_windows: bool) -> Support {
    // The replay HUD plays recordings through Windows (Media Foundation).
    let av1_needs_extension = c.contains(&Codec::Av1) && !crate::hud::can_play_av1();
    if av1_needs_extension {
        c.retain(|&c| c != Codec::Av1);
    }
    Support { gpu: gpu.adapter_name.clone(), codecs: c.iter().map(|c| c.key()).collect(), error: None, av1_needs_extension, through_windows, luid: Some(luid) }
}

/// `cfg` if this GPU can encode its codec, else H.264 at the same size and bitrate.
pub fn usable(cfg: EncoderConfig) -> EncoderConfig {
    let s = support();
    if s.codecs.is_empty() || s.codecs.contains(&cfg.codec.key()) || cfg.codec == Codec::H264 {
        return cfg;
    }
    log::warn!("{} can't record {}; recording H.264", s.gpu, cfg.codec.name());
    EncoderConfig { codec: Codec::H264, width: cfg.width, height: cfg.height, fps: cfg.fps, bitrate_kbps: cfg.bitrate_kbps, ..EncoderConfig::default() }
}

pub enum Encoder {
    Nvenc(NvEncoder),
    Windows(MfEncoder),
}

macro_rules! either {
    ($me:expr, $e:ident => $x:expr) => {
        match $me {
            Encoder::Nvenc($e) => $x,
            Encoder::Windows($e) => $x,
        }
    };
}

impl Encoder {
    /// `gpu` is the one `Gpu::new` gives. Needs COM on this thread.
    pub fn new(gpu: &Gpu, cfg: EncoderConfig) -> Result<Self> {
        Ok(if support().through_windows { Self::Windows(MfEncoder::new(gpu, cfg)?) } else { Self::Nvenc(NvEncoder::new(gpu, cfg)?) })
    }

    /// Creates the converter output views for the encoder's input textures (must be called once).
    pub fn attach_views(&mut self, gpu: &Gpu, conv: &Converter) -> Result<()> {
        either!(self, e => e.attach_views(gpu, conv))
    }

    pub fn codec_private(&self) -> &[u8] {
        either!(self, e => e.codec_private())
    }

    /// The settings it runs with: the ones asked for, less what this encoder can't do.
    pub fn config(&self) -> &EncoderConfig {
        either!(self, e => e.config())
    }

    /// Changes the constant-quality target from the next frame on; nothing where there is none.
    pub fn set_quality(&mut self, q: u8) -> Result<()> {
        match self {
            Self::Nvenc(e) => e.set_quality(q),
            Self::Windows(_) => Ok(()),
        }
    }

    /// The input texture to fill for the next frame, and its converter output view.
    pub fn next_input(&self) -> (&ID3D11Texture2D, &ID3D11VideoProcessorOutputView) {
        either!(self, e => e.next_input())
    }

    /// The input texture to fill for the next frame (when it is filled by a copy, not the converter).
    pub fn next_texture(&self) -> &ID3D11Texture2D {
        either!(self, e => e.next_texture())
    }

    /// The input texture used by the most recent submitted frame (for repeating it).
    pub fn previous_input(&self) -> Option<&ID3D11Texture2D> {
        either!(self, e => e.previous_input())
    }

    /// Encodes the texture returned by `next_input` as frame `pts`; finished packets go to `out`.
    pub fn encode(&mut self, pts: i64, out: &mut Vec<Packet>) -> Result<()> {
        either!(self, e => e.encode(pts, out))
    }

    /// Sends end-of-stream and collects every remaining packet.
    pub fn flush(&mut self, out: &mut Vec<Packet>) -> Result<()> {
        either!(self, e => e.flush(out))
    }
}
