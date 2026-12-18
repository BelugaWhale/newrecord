//! AAC-LC encoding with the Media Foundation encoder built into Windows.
//!
//! The encoder is CBR: a frame of digital silence costs as much as any other (about 427 bytes at
//! 160 kb/s). Frames whose whole window is digital silence are replaced by a minimal silent frame
//! (4-6 bytes) that decodes to the same zeros, so a silent track costs almost nothing on disk.
//! The frame count and timing never change.

use anyhow::{anyhow, Context, Result};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use windows::core::GUID;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

pub const FRAME: usize = 1024;

/// raw_data_block: one channel pair element (common long window, max_sfb 0: no spectral data), END.
const SILENT_STEREO: [u8; 6] = [0x21, 0x00, 0x03, 0x20, 0x64, 0x1C];
/// raw_data_block: one single channel element (long window, max_sfb 0), END.
const SILENT_MONO: [u8; 4] = [0x00, 0xC8, 0x00, 0x07];

pub struct AacEncoder {
    mft: IMFTransform,
    channels: u32,
    rate: u32,
    in_time: i64,
    in_sample: IMFSample,
    in_buf: IMFMediaBuffer,
    out_sample: IMFSample,
    out_buf: IMFMediaBuffer,
    /// Replace frames of digital silence by `SILENT_*` frames.
    pub compact_silence: bool,
    /// Blocks fed so far, and a bit per recent block (bit 0 = the last one): all samples zero.
    fed: u64,
    zero_bits: u64,
    /// Frames from the encoder not handed out yet: (frame index, bytes); spare byte buffers.
    pending: VecDeque<(u64, Vec<u8>)>,
    spare: Vec<Vec<u8>>,
    produced: u64,
    pub silent_frames: u64,
}

unsafe impl Send for AacEncoder {}

pub fn mf_startup() -> Result<()> {
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE).context("MFStartup") }
}

fn audio_type(subtype: &GUID, rate: u32, channels: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        Ok(t)
    }
}

fn sample_with_buffer(size: u32) -> Result<(IMFSample, IMFMediaBuffer)> {
    unsafe {
        let buf = MFCreateMemoryBuffer(size)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buf)?;
        Ok((sample, buf))
    }
}

impl AacEncoder {
    /// `bitrate` in bits per second. Stereo: 96000, 128000, 160000, 192000 or 256000; mono: 48000,
    /// 64000, 96000, 128000, 160000 or 192000.
    pub fn new(rate: u32, channels: u32, bitrate: u32) -> Result<Self> {
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER).context("AAC encoder")?;
            let input = audio_type(&MFAudioFormat_PCM, rate, channels)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * channels * 2)?;
            let output = audio_type(&MFAudioFormat_AAC, rate, channels)?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate / 8)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
            if mft.SetInputType(0, &input, 0).is_err() {
                mft.SetOutputType(0, &output, 0).context("AAC output type")?;
                mft.SetInputType(0, &input, 0).context("AAC input type")?;
            } else {
                mft.SetOutputType(0, &output, 0).context("AAC output type")?;
            }
            let info = mft.GetOutputStreamInfo(0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            // One input and one output sample, reused for every frame (the encoder copies its input).
            let (in_sample, in_buf) = sample_with_buffer((FRAME * channels as usize * 2) as u32)?;
            let (out_sample, out_buf) = sample_with_buffer(info.cbSize.max(8192))?;
            Ok(Self {
                mft,
                channels,
                rate,
                in_time: 0,
                in_sample,
                in_buf,
                out_sample,
                out_buf,
                compact_silence: true,
                fed: 0,
                zero_bits: 0,
                pending: VecDeque::new(),
                spare: Vec::new(),
                produced: 0,
                silent_frames: 0,
            })
        }
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }

    /// Encodes one block of interleaved 16-bit PCM (`FRAME` samples per channel); `zero` says every
    /// sample is 0. Finished AAC frames go to `out` in order, one per block, a few blocks late.
    pub fn encode(&mut self, pcm: &[i16], zero: bool, out: &mut impl FnMut(&[u8])) -> Result<()> {
        unsafe {
            let bytes = pcm.len() * 2;
            let mut p: *mut u8 = std::ptr::null_mut();
            let mut max = 0u32;
            self.in_buf.Lock(&mut p, Some(&mut max), None)?;
            if bytes > max as usize {
                self.in_buf.Unlock()?;
                let (s, b) = sample_with_buffer(bytes as u32)?;
                self.in_sample = s;
                self.in_buf = b;
                self.in_buf.Lock(&mut p, None, None)?;
            }
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, p, bytes);
            self.in_buf.Unlock()?;
            self.in_buf.SetCurrentLength(bytes as u32)?;
            let frames = (pcm.len() as u32 / self.channels) as i64;
            self.in_sample.SetSampleTime(self.in_time * 10_000_000 / self.rate as i64)?;
            self.in_sample.SetSampleDuration(frames * 10_000_000 / self.rate as i64)?;
            self.in_time += frames;
            self.mft.ProcessInput(0, &self.in_sample, 0).context("AAC input")?;
        }
        self.fed += 1;
        self.zero_bits = (self.zero_bits << 1) | zero as u64;
        self.pull()?;
        self.release(false, out);
        Ok(())
    }

    pub fn drain(&mut self, out: &mut impl FnMut(&[u8])) -> Result<()> {
        unsafe {
            self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        self.pull()?;
        self.release(true, out);
        Ok(())
    }

    /// True when block `b` (0-based) is known to be digital silence. Blocks before the start count
    /// as silence (the encoder starts from zeros); blocks not fed yet do not.
    fn block_zero(&self, b: i64) -> bool {
        if b < 0 {
            return true;
        }
        let back = self.fed as i64 - 1 - b;
        (0..64).contains(&back) && self.zero_bits >> back & 1 == 1
    }

    /// Hands out pending frames whose surroundings are known. The encoder has no delay: frame j
    /// decodes from blocks j and j+1; one more block on each side is checked for margin before the
    /// frame is replaced by an explicit silent frame.
    fn release(&mut self, all: bool, out: &mut impl FnMut(&[u8])) {
        while let Some(&(j, _)) = self.pending.front() {
            let j = j as i64;
            if !all && j + 2 >= self.fed as i64 {
                break;
            }
            let (_, data) = self.pending.pop_front().unwrap();
            if self.compact_silence && (j - 1..=j + 2).all(|b| self.block_zero(b)) {
                self.silent_frames += 1;
                out(if self.channels == 1 { &SILENT_MONO } else { &SILENT_STEREO });
            } else {
                out(&data);
            }
            self.spare.push(data);
        }
    }

    fn pull(&mut self) -> Result<()> {
        unsafe {
            loop {
                self.out_buf.SetCurrentLength(0)?;
                let mut odb = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(Some(self.out_sample.clone())),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let r = self.mft.ProcessOutput(0, &mut odb, &mut status);
                let [mut o] = odb;
                let sample = ManuallyDrop::take(&mut o.pSample);
                ManuallyDrop::drop(&mut o.pEvents);
                match r {
                    Ok(()) => {
                        let s = sample.ok_or_else(|| anyhow!("no AAC sample"))?;
                        let b = if s == self.out_sample { self.out_buf.clone() } else { s.ConvertToContiguousBuffer()? };
                        let mut p: *mut u8 = std::ptr::null_mut();
                        let mut len = 0u32;
                        b.Lock(&mut p, None, Some(&mut len))?;
                        let mut v = self.spare.pop().unwrap_or_default();
                        v.clear();
                        v.extend_from_slice(std::slice::from_raw_parts(p, len as usize));
                        b.Unlock()?;
                        self.pending.push_back((self.produced, v));
                        self.produced += 1;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(e).context("AAC output"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads `n` bits, most significant first.
    fn bits(d: &[u8], pos: &mut usize, n: usize) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            v = v << 1 | (d[*pos / 8] >> (7 - *pos % 8) & 1) as u32;
            *pos += 1;
        }
        v
    }

    #[test]
    fn silent_stereo_frame_syntax() {
        let d = &SILENT_STEREO;
        let mut p = 0;
        assert_eq!(bits(d, &mut p, 3), 1); // ID_CPE
        assert_eq!(bits(d, &mut p, 4), 0); // element_instance_tag
        assert_eq!(bits(d, &mut p, 1), 1); // common_window
        assert_eq!(bits(d, &mut p, 1), 0); // ics_reserved_bit
        assert_eq!(bits(d, &mut p, 2), 0); // ONLY_LONG_SEQUENCE
        assert_eq!(bits(d, &mut p, 1), 0); // window_shape
        assert_eq!(bits(d, &mut p, 6), 0); // max_sfb
        assert_eq!(bits(d, &mut p, 1), 0); // predictor_data_present
        assert_eq!(bits(d, &mut p, 2), 0); // ms_mask_present
        for _ in 0..2 {
            assert_eq!(bits(d, &mut p, 8), 100); // global_gain
            assert_eq!(bits(d, &mut p, 3), 0); // pulse, tns, gain control
        }
        assert_eq!(bits(d, &mut p, 3), 7); // ID_END
        assert_eq!(p, 46);
        assert_eq!(bits(d, &mut p, 2), 0); // byte alignment
    }

    #[test]
    fn silent_mono_frame_syntax() {
        let d = &SILENT_MONO;
        let mut p = 0;
        assert_eq!(bits(d, &mut p, 3), 0); // ID_SCE
        assert_eq!(bits(d, &mut p, 4), 0); // element_instance_tag
        assert_eq!(bits(d, &mut p, 8), 100); // global_gain
        assert_eq!(bits(d, &mut p, 11), 0); // ics_info: long window, max_sfb 0
        assert_eq!(bits(d, &mut p, 3), 0); // pulse, tns, gain control
        assert_eq!(bits(d, &mut p, 3), 7); // ID_END
        assert_eq!(p, 32);
    }
}
