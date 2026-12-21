//! newrecord core: records League of Legends to MP4 without touching the game process.
//!
//! Video: Windows Graphics Capture of the game window -> D3D11 video processor (scale + BGRA->NV12)
//! -> the graphics card's encoder (NVENC, or Windows' for AMD and Intel) -> MP4. Audio: WASAPI mic, process loopback of the game (include) and of
//! everything else (exclude), mixed on one clock and encoded to AAC, one MP4 track each.

pub mod aac;
pub mod audio;
pub mod capture;
pub mod clip;
pub mod closecall;
pub mod d3d;
pub mod encoder;
pub mod events;
pub mod flash;
pub mod hotkeys;
pub mod hud;
pub mod keys;
pub mod lcu;
pub mod league;
pub mod library;
pub mod live;
pub mod mfenc;
pub mod mp4;
pub mod overlay;
pub mod nvenc;
pub mod recorder;
pub mod session;
pub mod tap;
pub mod ult;
pub mod update;
pub mod util;
