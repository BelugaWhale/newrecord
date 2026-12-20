//! Minimal MP4 writer: one video track and several AAC tracks, written straight to disk.
//!
//! Layout: ftyp, mdat (64-bit size, patched at the end), moov. Samples are buffered per track and
//! written in chunks of about half a second, so tracks interleave and the sample tables stay small.
//! A journal next to the file records every written chunk, so a recording cut short by a crash or
//! power loss can be finished later with [`recover`].

use crate::nvenc::Codec;
use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub enum TrackKind {
    /// `codec_private` is the avcC (H.264), hvcC (HEVC) or av1C (AV1) record.
    Video { codec: Codec, width: u32, height: u32, codec_private: Vec<u8> },
    /// `asc` is the AAC AudioSpecificConfig.
    Audio { sample_rate: u32, channels: u16, asc: Vec<u8>, bitrate: u32 },
}

#[derive(Clone, Debug)]
pub struct TrackDef {
    pub kind: TrackKind,
    pub timescale: u32,
    pub name: String,
    /// Media time where presentation starts (edit list), in track timescale. Hides B-frame delay
    /// on video and encoder priming on AAC.
    pub start_offset: i64,
    /// Enabled for default playback.
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub dts: i64,
    pub size: u32,
    pub cts: i32,
    pub key: bool,
}

/// A track's sample table, kept compact because it grows for the whole recording (about 250
/// samples a second): sizes (4 bytes each), composition offsets only once one is not 0 (4 bytes),
/// key flags as bits, and decode times as runs of equal steps (one run for a constant-rate track).
/// About 8 bytes per video and 4 per audio sample, instead of 24 for a `Vec<Sample>`.
#[derive(Clone, Debug, Default)]
struct SampleTable {
    sizes: Vec<u32>,
    cts: Vec<i32>,
    keys: Vec<u64>,
    /// (first sample, its dts, dts step to each following sample of the run)
    runs: Vec<(u32, i64, i64)>,
}

impl SampleTable {
    fn len(&self) -> usize {
        self.sizes.len()
    }

    fn is_empty(&self) -> bool {
        self.sizes.is_empty()
    }

    fn push(&mut self, s: Sample) {
        let i = self.sizes.len();
        match self.runs.last_mut() {
            Some(r) if i - r.0 as usize == 1 => r.2 = s.dts - r.1,
            Some(r) if r.1 + (i - r.0 as usize) as i64 * r.2 == s.dts => {}
            _ => self.runs.push((i as u32, s.dts, 0)),
        }
        self.sizes.push(s.size);
        if s.cts != 0 || !self.cts.is_empty() {
            self.cts.resize(i, 0);
            self.cts.push(s.cts);
        }
        if i % 64 == 0 {
            self.keys.push(0);
        }
        if s.key {
            self.keys[i / 64] |= 1 << (i % 64);
        }
    }

    fn dts(&self, i: usize) -> i64 {
        let r = self.runs[self.runs.partition_point(|r| r.0 as usize <= i) - 1];
        r.1 + (i - r.0 as usize) as i64 * r.2
    }

    fn get(&self, i: usize) -> Sample {
        Sample { dts: self.dts(i), size: self.sizes[i], cts: self.cts.get(i).copied().unwrap_or(0), key: self.keys[i / 64] >> (i % 64) & 1 != 0 }
    }

    fn first(&self) -> Option<Sample> {
        (!self.is_empty()).then(|| self.get(0))
    }

    fn last(&self) -> Option<Sample> {
        (!self.is_empty()).then(|| self.get(self.len() - 1))
    }

    /// Samples `from..to`.
    fn range(&self, from: usize, to: usize) -> impl DoubleEndedIterator<Item = Sample> + ExactSizeIterator + '_ {
        (from..to).map(move |i| self.get(i))
    }

    fn iter(&self) -> impl DoubleEndedIterator<Item = Sample> + ExactSizeIterator + '_ {
        self.range(0, self.len())
    }
}

impl Extend<Sample> for SampleTable {
    fn extend<I: IntoIterator<Item = Sample>>(&mut self, iter: I) {
        for s in iter {
            self.push(s);
        }
    }
}

impl FromIterator<Sample> for SampleTable {
    fn from_iter<I: IntoIterator<Item = Sample>>(iter: I) -> Self {
        let mut t = SampleTable::default();
        t.extend(iter);
        t
    }
}

#[derive(Clone, Copy, Debug)]
struct Chunk {
    offset: u64,
    first: u32,
    count: u32,
}

struct Track {
    def: TrackDef,
    samples: SampleTable,
    chunks: Vec<Chunk>,
    pending: Vec<u8>,
    pending_first: u32,
}

pub struct Mp4Writer {
    path: PathBuf,
    file: BufWriter<File>,
    journal: BufWriter<File>,
    pos: u64,
    mdat_start: u64,
    tracks: Vec<Track>,
    chunk_secs: f64,
}

pub fn journal_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".journal");
    PathBuf::from(p)
}

impl Mp4Writer {
    pub fn create(path: &Path, defs: Vec<TrackDef>) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let f = File::create(path).with_context(|| format!("create {}", path.display()))?;
        let mut file = BufWriter::with_capacity(1 << 20, f);
        let ftyp = ftyp(&defs);
        file.write_all(&ftyp)?;
        let mdat_start = ftyp.len() as u64;
        // size=1 means a 64-bit size follows; patched in finish().
        file.write_all(&1u32.to_be_bytes())?;
        file.write_all(b"mdat")?;
        file.write_all(&0u64.to_be_bytes())?;
        let pos = mdat_start + 16;
        let mut journal = BufWriter::new(File::create(journal_path(path))?);
        write_journal_header(&mut journal, &defs)?;
        journal.flush()?;
        let tracks = defs
            .into_iter()
            .map(|def| Track { def, samples: SampleTable::default(), chunks: Vec::new(), pending: Vec::new(), pending_first: 0 })
            .collect();
        Ok(Self { path: path.to_path_buf(), file, journal, pos, mdat_start, tracks, chunk_secs: 0.5 })
    }

    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Adds one sample. `dts` is in the track timescale and must increase; `cts` is pts - dts.
    pub fn write(&mut self, track: usize, data: &[u8], dts: i64, cts: i32, key: bool) -> Result<()> {
        let t = &mut self.tracks[track];
        if let Some(last) = t.samples.last() {
            if dts <= last.dts {
                bail!("track {track}: non-increasing dts {dts} after {}", last.dts);
            }
        }
        if t.pending.is_empty() {
            t.pending_first = t.samples.len() as u32;
        }
        t.samples.push(Sample { dts, size: data.len() as u32, cts, key });
        t.pending.extend_from_slice(data);
        let first_dts = t.samples.dts(t.pending_first as usize);
        if (dts - first_dts) as f64 >= self.chunk_secs * t.def.timescale as f64 || t.pending.len() > (4 << 20) {
            self.flush_track(track)?;
        }
        Ok(())
    }

    fn flush_track(&mut self, track: usize) -> Result<()> {
        let t = &mut self.tracks[track];
        if t.pending.is_empty() {
            return Ok(());
        }
        let count = t.samples.len() as u32 - t.pending_first;
        let chunk = Chunk { offset: self.pos, first: t.pending_first, count };
        self.file.write_all(&t.pending)?;
        self.pos += t.pending.len() as u64;
        t.pending.clear();
        t.chunks.push(chunk);
        // Journal: chunk header, then its samples.
        let j = &mut self.journal;
        j.write_all(b"C")?;
        j.write_all(&(track as u32).to_le_bytes())?;
        j.write_all(&chunk.offset.to_le_bytes())?;
        j.write_all(&count.to_le_bytes())?;
        for s in t.samples.range(chunk.first as usize, t.samples.len()) {
            j.write_all(&s.dts.to_le_bytes())?;
            j.write_all(&s.size.to_le_bytes())?;
            j.write_all(&s.cts.to_le_bytes())?;
            j.write_all(&[s.key as u8])?;
        }
        Ok(())
    }

    /// Pushes buffered data to the OS (the file stays valid for recovery up to this point).
    pub fn flush(&mut self) -> Result<()> {
        self.file.flush()?;
        self.journal.flush()?;
        Ok(())
    }

    /// Writes all pending chunks so every sample so far is on disk; returns the tracks' sample tables.
    pub fn sync_all(&mut self) -> Result<()> {
        for i in 0..self.tracks.len() {
            self.flush_track(i)?;
        }
        self.flush()
    }

    /// The last `secs` seconds (from the keyframe before) as an MP4 with the video and one audio
    /// track, for instant replay. Only its header and sample tables are built in memory; the
    /// sample data stays in the recording file and is read from there as the replay plays. The
    /// recording itself is not interrupted.
    pub fn snapshot(&mut self, secs: f64, audio_track: Option<usize>) -> Result<Snapshot> {
        self.sync_all()?;
        let v = &self.tracks[0];
        let Some(last) = v.samples.last() else { bail!("nothing recorded yet") };
        let vts = v.def.timescale as f64;
        let want = last.dts - (secs * vts) as i64;
        let start = v.samples.iter().rposition(|s| s.key && s.dts <= want).or_else(|| v.samples.iter().position(|s| s.key)).unwrap_or(0);
        // Runs of samples that sit next to each other in the file: (file offset, bytes).
        let runs = |track: &Track, from: usize| -> (Vec<(u64, u64)>, SampleTable) {
            let offs = sample_offsets(track);
            let base = track.samples.dts(from);
            let mut runs: Vec<(u64, u64)> = Vec::new();
            let mut samples = SampleTable::default();
            for (k, s) in track.samples.range(from, track.samples.len()).enumerate() {
                let i = from + k;
                match runs.last_mut() {
                    Some(r) if r.0 + r.1 == offs[i] => r.1 += s.size as u64,
                    _ => runs.push((offs[i], s.size as u64)),
                }
                samples.push(Sample { dts: s.dts - base, ..s });
            }
            (runs, samples)
        };
        let (vruns, vsamples) = runs(v, start);
        let first_cts = vsamples.get(0).cts as i64;
        let start_secs = (v.samples.dts(start) + first_cts - v.def.start_offset) as f64 / vts;
        let mut parts: Vec<(TrackDef, Vec<(u64, u64)>, SampleTable)> = Vec::new();
        let mut vdef = v.def.clone();
        vdef.start_offset = first_cts;
        parts.push((vdef, vruns, vsamples));
        if let Some(a) = audio_track.and_then(|i| self.tracks.get(i)) {
            let ats = a.def.timescale as f64;
            if let Some(ai) = a.samples.iter().position(|s| (s.dts - a.def.start_offset) as f64 / ats >= start_secs) {
                let (aruns, asamples) = runs(a, ai);
                let mut adef = a.def.clone();
                adef.start_offset = 0;
                adef.enabled = true;
                parts.push((adef, aruns, asamples));
            }
        }
        let duration = (last.dts - v.samples.dts(start)) as f64 / vts;
        // ftyp, mdat (one chunk per track, read from the recording), moov.
        let ftyp = ftyp(&parts.iter().map(|p| p.0.clone()).collect::<Vec<_>>());
        let total: u64 = parts.iter().flat_map(|p| p.1.iter()).map(|r| r.1).sum();
        let mut head = ftyp;
        head.extend_from_slice(&1u32.to_be_bytes());
        head.extend_from_slice(b"mdat");
        head.extend_from_slice(&(16 + total).to_be_bytes());
        let mut snap = Snapshot { file: Some(File::open(&self.path)?), parts: Vec::new(), len: 0, start_secs, duration };
        snap.push(Part::Mem(head));
        let mut tracks = Vec::new();
        for (def, runs, samples) in parts {
            let chunk = Chunk { offset: snap.len, first: 0, count: samples.len() as u32 };
            for (offset, len) in runs {
                snap.push(Part::File { offset, len });
            }
            tracks.push(Track { def, samples, chunks: vec![chunk], pending: Vec::new(), pending_first: 0 });
        }
        snap.push(Part::Mem(build_moov(&tracks)));
        Ok(snap)
    }

    pub fn duration_secs(&self) -> f64 {
        self.tracks
            .iter()
            .map(|t| track_duration(t) as f64 / t.def.timescale as f64)
            .fold(0.0, f64::max)
    }

    pub fn bytes_written(&self) -> u64 {
        self.pos
    }

    pub fn finish(mut self) -> Result<PathBuf> {
        self.sync_all()?;
        let moov = build_moov(&self.tracks);
        let mdat_size = self.pos - self.mdat_start;
        self.file.write_all(&moov)?;
        self.file.flush()?;
        let mut f = self.file.into_inner().map_err(|e| anyhow::anyhow!("flush: {e}"))?;
        f.seek(SeekFrom::Start(self.mdat_start + 8))?;
        f.write_all(&mdat_size.to_be_bytes())?;
        f.sync_all()?;
        drop(self.journal);
        let _ = std::fs::remove_file(journal_path(&self.path));
        Ok(self.path)
    }
}

/// A replay MP4 that is mostly ranges of another file: its bytes are read on demand.
pub struct Snapshot {
    /// The file the `Part::File` ranges come from.
    pub file: Option<File>,
    /// (offset in the snapshot, part), in order.
    pub parts: Vec<(u64, Part)>,
    /// Total size in bytes.
    pub len: u64,
    /// Where the snapshot starts on the recording's timeline, in seconds.
    pub start_secs: f64,
    pub duration: f64,
}

pub enum Part {
    Mem(Vec<u8>),
    File { offset: u64, len: u64 },
}

impl Part {
    fn len(&self) -> u64 {
        match self {
            Part::Mem(b) => b.len() as u64,
            Part::File { len, .. } => *len,
        }
    }
}

impl Snapshot {
    /// A whole MP4 file, read on demand (for tests).
    pub fn from_file(path: &Path, start_secs: f64, duration: f64) -> Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file: Some(file), parts: vec![(0, Part::File { offset: 0, len })], len, start_secs, duration })
    }

    fn push(&mut self, p: Part) {
        let n = p.len();
        if n > 0 {
            self.parts.push((self.len, p));
            self.len += n;
        }
    }

    /// Fills `buf` from `pos` on (less at the end); returns the bytes read.
    pub fn read_at(&self, pos: u64, buf: &mut [u8]) -> Result<usize> {
        if pos >= self.len {
            return Ok(0);
        }
        let mut done = 0;
        let mut i = self.parts.partition_point(|p| p.0 <= pos).saturating_sub(1);
        while done < buf.len() && i < self.parts.len() {
            let (start, part) = &self.parts[i];
            let at = pos + done as u64 - start;
            let n = ((part.len() - at) as usize).min(buf.len() - done);
            match part {
                Part::Mem(b) => buf[done..done + n].copy_from_slice(&b[at as usize..at as usize + n]),
                Part::File { offset, .. } => read_at(self.file.as_ref().context("snapshot closed")?, &mut buf[done..done + n], offset + at)?,
            }
            done += n;
            i += 1;
        }
        Ok(done)
    }

    /// The whole MP4 in memory (to save it).
    pub fn to_vec(&self) -> Result<Vec<u8>> {
        let mut v = vec![0u8; self.len as usize];
        let n = self.read_at(0, &mut v)?;
        v.truncate(n);
        Ok(v)
    }
}

fn sample_offsets(t: &Track) -> Vec<u64> {
    let mut offs = vec![0u64; t.samples.len()];
    for c in &t.chunks {
        let mut o = c.offset;
        for i in c.first as usize..(c.first + c.count) as usize {
            offs[i] = o;
            o += t.samples.sizes[i] as u64;
        }
    }
    offs
}

fn read_at(f: &File, buf: &mut [u8], offset: u64) -> Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        let n = f.seek_read(&mut buf[done..], offset + done as u64)?;
        if n == 0 {
            bail!("short read");
        }
        done += n;
    }
    Ok(())
}

fn track_duration(t: &Track) -> i64 {
    match (t.samples.first(), t.samples.last()) {
        (Some(a), Some(b)) => b.dts - a.dts + last_duration(&t.samples),
        _ => 0,
    }
}

/// End of the last shown sample on the media timeline (first sample at 0).
fn presentation_end(t: &Track) -> i64 {
    let Some(first) = t.samples.first() else { return 0 };
    let d = last_duration(&t.samples);
    t.samples.iter().map(|s| s.dts - first.dts + s.cts as i64 + d).max().unwrap_or(0)
}

fn last_duration(s: &SampleTable) -> i64 {
    if s.len() >= 2 {
        s.dts(s.len() - 1) - s.dts(s.len() - 2)
    } else {
        1
    }
}

// ---------- journal ----------

fn write_journal_header(j: &mut impl Write, defs: &[TrackDef]) -> Result<()> {
    j.write_all(b"NRJ1")?;
    j.write_all(&(defs.len() as u32).to_le_bytes())?;
    for d in defs {
        let name = d.name.as_bytes();
        j.write_all(&(name.len() as u32).to_le_bytes())?;
        j.write_all(name)?;
        j.write_all(&d.timescale.to_le_bytes())?;
        j.write_all(&d.start_offset.to_le_bytes())?;
        j.write_all(&[d.enabled as u8])?;
        match &d.kind {
            TrackKind::Video { codec, width, height, codec_private } => {
                j.write_all(&[0, codec.id()])?;
                j.write_all(&width.to_le_bytes())?;
                j.write_all(&height.to_le_bytes())?;
                j.write_all(&(codec_private.len() as u32).to_le_bytes())?;
                j.write_all(codec_private)?;
            }
            TrackKind::Audio { sample_rate, channels, asc, bitrate } => {
                j.write_all(&[1, 0])?;
                j.write_all(&sample_rate.to_le_bytes())?;
                j.write_all(&(*channels as u32).to_le_bytes())?;
                j.write_all(&bitrate.to_le_bytes())?;
                j.write_all(&(asc.len() as u32).to_le_bytes())?;
                j.write_all(asc)?;
            }
        }
    }
    Ok(())
}

struct Rd<'a>(&'a [u8], usize);
impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.0.get(self.1..self.1 + n)?;
        self.1 += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn i32(&mut self) -> Option<i32> {
        Some(i32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

/// Finishes a recording that was cut short: rebuilds the index from its journal and appends it.
pub fn recover(path: &Path) -> Result<()> {
    let jp = journal_path(path);
    let mut data = Vec::new();
    File::open(&jp)?.read_to_end(&mut data)?;
    let mut r = Rd(&data, 0);
    if r.take(4) != Some(b"NRJ1") {
        bail!("bad journal");
    }
    let n = r.u32().unwrap_or(0) as usize;
    let mut tracks = Vec::new();
    for _ in 0..n {
        let parse = |r: &mut Rd| -> Option<TrackDef> {
            let nl = r.u32()? as usize;
            let name = String::from_utf8_lossy(r.take(nl)?).into_owned();
            let timescale = r.u32()?;
            let start_offset = r.i64()?;
            let enabled = r.u8()? != 0;
            let kind = r.u8()?;
            let codec = r.u8()?;
            let kind = if kind == 0 {
                let codec = Codec::from_id(codec)?;
                let width = r.u32()?;
                let height = r.u32()?;
                let l = r.u32()? as usize;
                TrackKind::Video { codec, width, height, codec_private: r.take(l)?.to_vec() }
            } else {
                let sample_rate = r.u32()?;
                let channels = r.u32()? as u16;
                let bitrate = r.u32()?;
                let l = r.u32()? as usize;
                TrackKind::Audio { sample_rate, channels, asc: r.take(l)?.to_vec(), bitrate }
            };
            Some(TrackDef { kind, timescale, name, start_offset, enabled })
        };
        let def = parse(&mut r).ok_or_else(|| anyhow::anyhow!("truncated journal header"))?;
        tracks.push(Track { def, samples: SampleTable::default(), chunks: Vec::new(), pending: Vec::new(), pending_first: 0 });
    }
    let file_len = std::fs::metadata(path)?.len();
    let mut end = 0u64;
    loop {
        let save = r.1;
        let ok = (|| -> Option<()> {
            if r.u8()? != b'C' {
                return None;
            }
            let track = r.u32()? as usize;
            let offset = r.u64()?;
            let count = r.u32()?;
            let mut samples = Vec::with_capacity(count as usize);
            let mut bytes = 0u64;
            for _ in 0..count {
                let s = Sample { dts: r.i64()?, size: r.u32()?, cts: r.i32()?, key: r.u8()? != 0 };
                bytes += s.size as u64;
                samples.push(s);
            }
            if offset + bytes > file_len || track >= tracks.len() {
                return None;
            }
            let t = &mut tracks[track];
            t.chunks.push(Chunk { offset, first: t.samples.len() as u32, count });
            t.samples.extend(samples);
            end = end.max(offset + bytes);
            Some(())
        })();
        if ok.is_none() {
            r.1 = save;
            break;
        }
    }
    if end == 0 {
        bail!("nothing recoverable");
    }
    let mut f = OpenOptions::new().read(true).write(true).open(path)?;
    let mut head = [0u8; 8];
    f.read_exact(&mut head)?;
    let ftyp_len = u32::from_be_bytes(head[0..4].try_into().unwrap()) as u64;
    f.set_len(end)?;
    f.seek(SeekFrom::Start(end))?;
    f.write_all(&build_moov(&tracks))?;
    f.seek(SeekFrom::Start(ftyp_len + 8))?;
    f.write_all(&(end - ftyp_len).to_be_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::remove_file(&jp)?;
    Ok(())
}

// ---------- reading and cutting ----------

/// Reads the track tables of a finished MP4 (ours or another simple, non-fragmented one).
fn read_tracks(path: &Path) -> Result<Vec<Track>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut pos = 0u64;
    let mut moov = None;
    while pos + 8 <= len {
        let mut h = [0u8; 16];
        f.seek(SeekFrom::Start(pos))?;
        f.read_exact(&mut h[..8])?;
        let mut size = u32::from_be_bytes(h[0..4].try_into().unwrap()) as u64;
        let mut head = 8;
        if size == 1 {
            f.read_exact(&mut h[8..16])?;
            size = u64::from_be_bytes(h[8..16].try_into().unwrap());
            head = 16;
        } else if size == 0 {
            size = len - pos;
        }
        if size < head {
            bail!("bad box at {pos}");
        }
        if &h[4..8] == b"moov" {
            let mut m = vec![0u8; (size - head) as usize];
            f.read_exact(&mut m)?;
            moov = Some(m);
            break;
        }
        pos += size;
    }
    let moov = moov.context("no moov box (unfinished recording? try recover)")?;
    let mut tracks = Vec::new();
    for trak in children(&moov).into_iter().filter(|b| &b.0 == b"trak") {
        if let Some(t) = parse_trak(trak.1)? {
            tracks.push(t);
        }
    }
    // Video first, as the writer expects.
    tracks.sort_by_key(|t| !matches!(t.def.kind, TrackKind::Video { .. }));
    Ok(tracks)
}

fn children(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while p + 8 <= data.len() {
        let mut size = u32::from_be_bytes(data[p..p + 4].try_into().unwrap()) as usize;
        let kind: [u8; 4] = data[p + 4..p + 8].try_into().unwrap();
        let mut head = 8;
        if size == 1 && p + 16 <= data.len() {
            size = u64::from_be_bytes(data[p + 8..p + 16].try_into().unwrap()) as usize;
            head = 16;
        } else if size == 0 {
            size = data.len() - p;
        }
        if size < head || p + size > data.len() {
            break;
        }
        out.push((kind, &data[p + head..p + size]));
        p += size;
    }
    out
}

fn child<'a>(data: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    let mut cur = data;
    for k in path {
        cur = children(cur).into_iter().find(|b| &b.0 == *k)?.1;
    }
    Some(cur)
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    d.get(at..at + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()))
}

fn be64(d: &[u8], at: usize) -> Option<u64> {
    d.get(at..at + 8).map(|b| u64::from_be_bytes(b.try_into().unwrap()))
}

fn be16(d: &[u8], at: usize) -> Option<u16> {
    d.get(at..at + 2).map(|b| u16::from_be_bytes(b.try_into().unwrap()))
}

/// Reads an MPEG-4 descriptor header: (tag, payload).
fn read_descriptor(d: &[u8]) -> Option<(u8, &[u8], usize)> {
    let tag = *d.first()?;
    let mut len = 0usize;
    let mut i = 1;
    loop {
        let b = *d.get(i)?;
        len = (len << 7) | (b & 0x7f) as usize;
        i += 1;
        if b & 0x80 == 0 || i > 4 {
            break;
        }
    }
    let payload = d.get(i..i + len)?;
    Some((tag, payload, i + len))
}

/// AudioSpecificConfig and average bitrate from an esds box payload.
fn parse_esds(d: &[u8]) -> Option<(Vec<u8>, u32)> {
    let (tag, es, _) = read_descriptor(d.get(4..)?)?;
    if tag != 3 {
        return None;
    }
    let flags = *es.get(2)?;
    let mut p = 3;
    if flags & 0x80 != 0 {
        p += 2;
    }
    if flags & 0x40 != 0 {
        p += 1 + *es.get(p)? as usize;
    }
    if flags & 0x20 != 0 {
        p += 2;
    }
    let (tag, dc, _) = read_descriptor(es.get(p..)?)?;
    if tag != 4 {
        return None;
    }
    let bitrate = be32(dc, 9)?;
    let (tag, asc, _) = read_descriptor(dc.get(13..)?)?;
    (tag == 5).then(|| (asc.to_vec(), bitrate))
}

fn parse_trak(trak: &[u8]) -> Result<Option<Track>> {
    let bad = || anyhow::anyhow!("unreadable track tables");
    let tkhd = child(trak, &[b"tkhd"]).ok_or_else(bad)?;
    let enabled = tkhd.get(3).map(|f| f & 1 != 0).unwrap_or(true);
    let mut start_offset = 0i64;
    if let Some(elst) = child(trak, &[b"edts", b"elst"]) {
        let v1 = elst[0] == 1;
        let n = be32(elst, 4).unwrap_or(0) as usize;
        let step = if v1 { 20 } else { 12 };
        for i in 0..n {
            let at = 8 + i * step;
            let mt = if v1 { be64(elst, at + 8).map(|x| x as i64) } else { be32(elst, at + 4).map(|x| x as i32 as i64) };
            match mt {
                Some(-1) => continue,
                Some(m) => {
                    start_offset = m;
                    break;
                }
                None => break,
            }
        }
    }
    let mdia = child(trak, &[b"mdia"]).ok_or_else(bad)?;
    let mdhd = child(mdia, &[b"mdhd"]).ok_or_else(bad)?;
    let timescale = if mdhd[0] == 1 { be32(mdhd, 20) } else { be32(mdhd, 12) }.ok_or_else(bad)?;
    let hdlr = child(mdia, &[b"hdlr"]).ok_or_else(bad)?;
    let handler = hdlr.get(8..12).ok_or_else(bad)?;
    let mut name = hdlr.get(24..).map(|n| String::from_utf8_lossy(n).trim_matches(char::from(0)).trim().to_string()).unwrap_or_default();
    if let Some(n) = child(trak, &[b"udta", b"name"]) {
        name = String::from_utf8_lossy(n).trim_matches(char::from(0)).to_string();
    }
    let stbl = child(mdia, &[b"minf", b"stbl"]).ok_or_else(bad)?;
    let stsd = child(stbl, &[b"stsd"]).ok_or_else(bad)?;
    let entry = children(stsd.get(8..).ok_or_else(bad)?).into_iter().next().ok_or_else(bad)?;
    let kind = match (handler, &entry.0) {
        (b"vide", b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"av01") => {
            let (codec, cfg_box) = match &entry.0 {
                b"hvc1" | b"hev1" => (Codec::Hevc, b"hvcC"),
                b"av01" => (Codec::Av1, b"av1C"),
                _ => (Codec::H264, b"avcC"),
            };
            let e = entry.1;
            let width = be16(e, 24).ok_or_else(bad)? as u32;
            let height = be16(e, 26).ok_or_else(bad)? as u32;
            let cfg = children(e.get(78..).ok_or_else(bad)?).into_iter().find(|b| &b.0 == cfg_box).ok_or_else(bad)?;
            TrackKind::Video { codec, width, height, codec_private: cfg.1.to_vec() }
        }
        (b"soun", b"mp4a") => {
            let e = entry.1;
            let channels = be16(e, 16).ok_or_else(bad)?;
            let sample_rate = be32(e, 24).ok_or_else(bad)? >> 16;
            let esds = children(e.get(28..).ok_or_else(bad)?).into_iter().find(|b| &b.0 == b"esds").ok_or_else(bad)?;
            let (asc, bitrate) = parse_esds(esds.1).ok_or_else(bad)?;
            TrackKind::Audio { sample_rate, channels, asc, bitrate }
        }
        _ => return Ok(None), // other tracks (timed metadata etc.) are skipped
    };

    let stsz = child(stbl, &[b"stsz"]).ok_or_else(bad)?;
    let fixed = be32(stsz, 4).ok_or_else(bad)?;
    let count = be32(stsz, 8).ok_or_else(bad)? as usize;
    let sizes: Vec<u32> = if fixed != 0 { vec![fixed; count] } else { (0..count).map(|i| be32(stsz, 12 + 4 * i).unwrap_or(0)).collect() };
    let stts = child(stbl, &[b"stts"]).ok_or_else(bad)?;
    let mut dts = Vec::with_capacity(count);
    let mut t = 0i64;
    for i in 0..be32(stts, 4).unwrap_or(0) as usize {
        let n = be32(stts, 8 + 8 * i).ok_or_else(bad)?;
        let d = be32(stts, 12 + 8 * i).ok_or_else(bad)? as i64;
        for _ in 0..n {
            dts.push(t);
            t += d;
        }
    }
    dts.resize(count, t);
    let mut cts = vec![0i32; count];
    if let Some(ctts) = child(stbl, &[b"ctts"]) {
        let mut k = 0;
        for i in 0..be32(ctts, 4).unwrap_or(0) as usize {
            let n = be32(ctts, 8 + 8 * i).ok_or_else(bad)?;
            let o = be32(ctts, 12 + 8 * i).ok_or_else(bad)? as i32;
            for _ in 0..n {
                if k < count {
                    cts[k] = o;
                    k += 1;
                }
            }
        }
    }
    let mut key = vec![child(stbl, &[b"stss"]).is_none(); count];
    if let Some(stss) = child(stbl, &[b"stss"]) {
        for i in 0..be32(stss, 4).unwrap_or(0) as usize {
            if let Some(n) = be32(stss, 8 + 4 * i) {
                if n >= 1 && (n as usize) <= count {
                    key[n as usize - 1] = true;
                }
            }
        }
    }
    let offsets: Vec<u64> = if let Some(co) = child(stbl, &[b"co64"]) {
        (0..be32(co, 4).unwrap_or(0) as usize).filter_map(|i| be64(co, 8 + 8 * i)).collect()
    } else {
        let co = child(stbl, &[b"stco"]).ok_or_else(bad)?;
        (0..be32(co, 4).unwrap_or(0) as usize).filter_map(|i| be32(co, 8 + 4 * i).map(|x| x as u64)).collect()
    };
    let stsc = child(stbl, &[b"stsc"]).ok_or_else(bad)?;
    let runs: Vec<(u32, u32)> = (0..be32(stsc, 4).unwrap_or(0) as usize).filter_map(|i| Some((be32(stsc, 8 + 12 * i)?, be32(stsc, 12 + 12 * i)?))).collect();
    let mut chunks = Vec::with_capacity(offsets.len());
    let mut first = 0u32;
    for (ci, &off) in offsets.iter().enumerate() {
        let n = runs.iter().rev().find(|r| r.0 as usize <= ci + 1).map(|r| r.1).unwrap_or(0);
        let n = n.min(count as u32 - first.min(count as u32));
        chunks.push(Chunk { offset: off, first, count: n });
        first += n;
    }
    let samples: SampleTable = (0..count).map(|i| Sample { dts: dts[i], size: sizes[i], cts: cts[i], key: key[i] }).collect();
    let def = TrackDef { kind, timescale, name, start_offset, enabled };
    Ok(Some(Track { def, samples, chunks, pending: Vec::new(), pending_first: 0 }))
}

/// Track names and durations of a finished MP4.
pub fn probe(path: &Path) -> Result<Vec<(String, f64)>> {
    Ok(read_tracks(path)?.iter().map(|t| (t.def.name.clone(), track_duration(t) as f64 / t.def.timescale as f64)).collect())
}

/// The video track's width and height.
pub fn video_size(path: &Path) -> Result<(u32, u32)> {
    read_tracks(path)?
        .iter()
        .find_map(|t| match t.def.kind {
            TrackKind::Video { width, height, .. } => Some((width, height)),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("no video track"))
}

/// Copies [from, to) seconds of `src` into a new MP4 without re-encoding. Video starts at the
/// keyframe before `from`; an edit list hides the lead-in, so players start exactly at `from`.
/// Returns the clip length in seconds.
pub fn cut(src: &Path, dst: &Path, from: f64, to: f64) -> Result<f64> {
    let tracks = read_tracks(src)?;
    let Some(video) = tracks.first().filter(|t| matches!(t.def.kind, TrackKind::Video { .. })) else { bail!("no video track") };
    let total = track_duration(video) as f64 / video.def.timescale as f64;
    let from = from.clamp(0.0, total);
    let to = to.clamp(from, total);
    if to - from < 0.1 {
        bail!("clip too short");
    }
    let reader = File::open(src)?;
    struct Plan {
        first: usize,
        last: usize,
        base: i64,
        offs: Vec<u64>,
    }
    let mut defs = Vec::new();
    let mut plans = Vec::new();
    let mut used: Vec<&Track> = Vec::new();
    for t in &tracks {
        let ts = t.def.timescale as f64;
        let media = |secs: f64| (secs * ts).round() as i64 + t.def.start_offset;
        let (a, b) = (media(from), media(to));
        let is_video = matches!(t.def.kind, TrackKind::Video { .. });
        let first = if is_video {
            // Last keyframe that is shown at or before `from`.
            t.samples.iter().rposition(|s| s.key && s.dts + s.cts as i64 <= a).or_else(|| t.samples.iter().position(|s| s.key))
        } else {
            t.samples.iter().rposition(|s| s.dts <= a)
        };
        let Some(first) = first else { continue };
        let Some(last) = t.samples.iter().rposition(|s| s.dts < b) else { continue };
        if last < first {
            continue;
        }
        let base = t.samples.dts(first);
        let mut def = t.def.clone();
        def.start_offset = a - base;
        defs.push(def);
        plans.push(Plan { first, last, base, offs: sample_offsets(t) });
        used.push(t);
    }
    // Interleave by time so the clip plays smoothly from a disk or a web view.
    let mut order: Vec<(f64, usize, usize)> = Vec::new();
    for (ti, (t, p)) in used.iter().zip(&plans).enumerate() {
        for si in p.first..=p.last {
            order.push(((t.samples.dts(si) - p.base) as f64 / t.def.timescale as f64, ti, si));
        }
    }
    order.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap().then(x.1.cmp(&y.1)));
    let mut w = Mp4Writer::create(dst, defs)?;
    let mut buf = Vec::new();
    for (_, ti, si) in order {
        let s = used[ti].samples.get(si);
        buf.resize(s.size as usize, 0);
        read_at(&reader, &mut buf, plans[ti].offs[si])?;
        w.write(ti, &buf, s.dts - plans[ti].base, s.cts, s.key)?;
    }
    w.finish()?;
    Ok(to - from)
}

pub struct VideoInfo {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub secs: f64,
    pub ten_bit: bool,
}

/// What is in the video track.
pub fn video_info(path: &Path) -> Result<VideoInfo> {
    let tracks = read_tracks(path)?;
    let Some(t) = tracks.first() else { bail!("no video track") };
    let TrackKind::Video { codec, width, height, codec_private } = &t.def.kind else { bail!("no video track") };
    if t.samples.len() < 2 {
        bail!("no video");
    }
    let secs = track_duration(t) as f64 / t.def.timescale as f64;
    Ok(VideoInfo {
        codec: *codec,
        width: *width,
        height: *height,
        fps: ((t.samples.len() as f64 / secs).round() as u32).max(1),
        secs,
        // av1C: the high_bitdepth flag.
        ten_bit: *codec == Codec::Av1 && codec_private.get(2).is_some_and(|b| b & 0x40 != 0),
    })
}

/// Writes a clip with a new video track and the source's own sound.
pub struct ClipWriter {
    w: Mp4Writer,
    reader: File,
    /// The audio samples in time order: (seconds into the clip's data, track, dts, size, place in the source).
    audio: std::iter::Peekable<std::vec::IntoIter<(f64, usize, i64, u32, u64)>>,
    timescale: f64,
    buf: Vec<u8>,
}

impl ClipWriter {
    /// `video`: the new video track; its samples come through [`ClipWriter::video`].
    pub fn create(src: &Path, dst: &Path, from: f64, to: f64, video: TrackDef) -> Result<Self> {
        let timescale = video.timescale as f64;
        let mut defs = vec![video];
        let mut audio = Vec::new();
        for t in read_tracks(src)?.iter().filter(|t| matches!(t.def.kind, TrackKind::Audio { .. })) {
            let ts = t.def.timescale as f64;
            let media = |secs: f64| (secs * ts).round() as i64 + t.def.start_offset;
            let (a, b) = (media(from), media(to));
            let Some(first) = t.samples.iter().rposition(|s| s.dts <= a) else { continue };
            let Some(last) = t.samples.iter().rposition(|s| s.dts < b).filter(|l| *l >= first) else { continue };
            let base = t.samples.dts(first);
            let offs = sample_offsets(t);
            for i in first..=last {
                let s = t.samples.get(i);
                audio.push(((s.dts - base) as f64 / ts, defs.len(), s.dts - base, s.size, offs[i]));
            }
            let mut def = t.def.clone();
            def.start_offset = a - base;
            defs.push(def);
        }
        audio.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
        Ok(Self { w: Mp4Writer::create(dst, defs)?, reader: File::open(src)?, audio: audio.into_iter().peekable(), timescale, buf: Vec::new() })
    }

    pub fn video(&mut self, data: &[u8], dts: i64, cts: i32, key: bool) -> Result<()> {
        self.audio_until(dts as f64 / self.timescale)?;
        self.w.write(0, data, dts, cts, key)
    }

    fn audio_until(&mut self, secs: f64) -> Result<()> {
        while let Some((_, track, dts, size, at)) = self.audio.next_if(|a| a.0 < secs) {
            self.buf.resize(size as usize, 0);
            read_at(&self.reader, &mut self.buf, at)?;
            self.w.write(track, &self.buf, dts, 0, true)?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<PathBuf> {
        self.audio_until(f64::INFINITY)?;
        self.w.finish()
    }
}

// ---------- boxes ----------

/// File type box. AV1 files also carry the av01 brand, as the AV1-in-ISOBMFF spec asks.
fn ftyp(defs: &[TrackDef]) -> Vec<u8> {
    let codec = defs.iter().find_map(|d| match &d.kind {
        TrackKind::Video { codec, .. } => Some(*codec),
        _ => None,
    });
    let brand: &[u8; 4] = if codec == Some(Codec::Av1) { b"av01" } else { b"avc1" };
    boxed(b"ftyp", &[b"isom".as_slice(), &0x200u32.to_be_bytes(), b"isom", b"iso2", brand, b"mp41"].concat())
}

fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(payload.len() + 8);
    v.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
    v.extend_from_slice(kind);
    v.extend_from_slice(payload);
    v
}

fn full(kind: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(payload.len() + 4);
    p.push(version);
    p.extend_from_slice(&flags.to_be_bytes()[1..]);
    p.extend_from_slice(payload);
    boxed(kind, &p)
}

struct B(Vec<u8>);
impl B {
    fn new() -> Self {
        B(Vec::new())
    }
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.0.extend_from_slice(v);
        self
    }
    fn zeros(&mut self, n: usize) -> &mut Self {
        self.0.extend(std::iter::repeat(0).take(n));
        self
    }
    fn matrix(&mut self) -> &mut Self {
        for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            self.u32(v);
        }
        self
    }
}

const MOVIE_TIMESCALE: u32 = 1000;

fn build_moov(tracks: &[Track]) -> Vec<u8> {
    let mut traks = Vec::new();
    let mut movie_dur = 0u64;
    for (i, t) in tracks.iter().enumerate() {
        if t.samples.is_empty() {
            continue;
        }
        let media_dur = track_duration(t) as u64;
        // Shown from start_offset to the end of the last frame shown (B-frames put it later than the
        // last decoded one, by the same composition offset that start_offset skips at the start).
        let shown = (presentation_end(t) - t.def.start_offset.max(0)).max(0) as u64;
        let dur_movie = shown * MOVIE_TIMESCALE as u64 / t.def.timescale as u64;
        movie_dur = movie_dur.max(dur_movie);
        traks.extend(build_trak(i as u32 + 1, t, dur_movie, media_dur));
    }
    let mut m = B::new();
    m.u32(0).u32(0).u32(MOVIE_TIMESCALE).u32(movie_dur as u32).u32(0x0001_0000).u16(0x0100).zeros(10).matrix().zeros(24).u32(tracks.len() as u32 + 1);
    let mut moov = full(b"mvhd", 0, 0, &m.0);
    moov.extend(traks);
    boxed(b"moov", &moov)
}

fn build_trak(id: u32, t: &Track, dur_movie: u64, media_dur: u64) -> Vec<u8> {
    let is_video = matches!(t.def.kind, TrackKind::Video { .. });
    let (w, h) = match &t.def.kind {
        TrackKind::Video { width, height, .. } => (*width, *height),
        _ => (0, 0),
    };
    let mut k = B::new();
    k.u32(0).u32(0).u32(id).u32(0).u32(dur_movie as u32).zeros(8);
    k.u16(0).u16(if is_video { 0 } else { 1 }); // layer, alternate group (audio tracks are alternatives)
    k.u16(if is_video { 0 } else { 0x0100 }).u16(0).matrix().u32(w << 16).u32(h << 16);
    let flags = if t.def.enabled { 3 } else { 2 };
    let mut trak = full(b"tkhd", 0, flags, &k.0);

    // Edit list: show media from start_offset onward.
    let mut e = B::new();
    e.u32(1).u32(dur_movie as u32).u32(t.def.start_offset.max(0) as u32).u16(1).u16(0);
    trak.extend(boxed(b"edts", &full(b"elst", 0, 0, &e.0)));

    let mut mdhd = B::new();
    mdhd.u32(0).u32(0).u32(t.def.timescale).u32(media_dur.min(u32::MAX as u64) as u32).u16(0x55c4).u16(0); // 'und'
    let mut hdlr = B::new();
    hdlr.u32(0).bytes(if is_video { b"vide" } else { b"soun" }).zeros(12).bytes(t.def.name.as_bytes()).u8(0);
    let mut mdia = full(b"mdhd", 0, 0, &mdhd.0);
    mdia.extend(full(b"hdlr", 0, 0, &hdlr.0));

    let mut minf = if is_video {
        full(b"vmhd", 0, 1, &[0u8; 8])
    } else {
        full(b"smhd", 0, 0, &[0u8; 4])
    };
    let url = full(b"url ", 0, 1, &[]);
    let mut dref = B::new();
    dref.u32(1).bytes(&url);
    minf.extend(boxed(b"dinf", &full(b"dref", 0, 0, &dref.0)));
    minf.extend(boxed(b"stbl", &build_stbl(t)));
    mdia.extend(boxed(b"minf", &minf));
    trak.extend(boxed(b"mdia", &mdia));

    // Track name for players that read user data.
    let name = boxed(b"name", t.def.name.as_bytes());
    trak.extend(boxed(b"udta", &name));
    boxed(b"trak", &trak)
}

fn build_stbl(t: &Track) -> Vec<u8> {
    let s = &t.samples;
    let mut stbl = Vec::new();
    // stsd
    let entry = match &t.def.kind {
        TrackKind::Video { codec, width, height, codec_private } => {
            let mut v = B::new();
            v.zeros(6).u16(1).zeros(16).u16(*width as u16).u16(*height as u16).u32(0x0048_0000).u32(0x0048_0000).u32(0).u16(1);
            let mut name = [0u8; 32];
            let n = b"newrecord";
            name[0] = n.len() as u8;
            name[1..1 + n.len()].copy_from_slice(n);
            v.bytes(&name).u16(0x18).u16(0xffff);
            let (entry, cfg_box) = match codec {
                Codec::H264 => (b"avc1", b"avcC"),
                Codec::Hevc => (b"hvc1", b"hvcC"),
                Codec::Av1 => (b"av01", b"av1C"),
            };
            v.bytes(&boxed(cfg_box, codec_private));
            if *codec == Codec::Av1 {
                // AV1 keeps colour in the sequence header too, but players look for colr in the sample entry:
                // BT.709 primaries, transfer and matrix, limited range (as the encoder is set up).
                v.bytes(&boxed(b"colr", &[b"nclx".as_slice(), &[0, 1, 0, 1, 0, 1, 0]].concat()));
            }
            boxed(entry, &v.0)
        }
        TrackKind::Audio { sample_rate, channels, asc, bitrate } => {
            let mut a = B::new();
            a.zeros(6).u16(1).zeros(8).u16(*channels).u16(16).u16(0).u16(0).u32(sample_rate << 16);
            a.bytes(&esds(asc, *bitrate));
            boxed(b"mp4a", &a.0)
        }
    };
    let mut d = B::new();
    d.u32(1).bytes(&entry);
    stbl.extend(full(b"stsd", 0, 0, &d.0));

    // stts (run-length sample durations)
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for i in 0..s.len() {
        let dur = if i + 1 < s.len() { s.dts(i + 1) - s.dts(i) } else { last_duration(s) } as u32;
        match runs.last_mut() {
            Some((c, d)) if *d == dur => *c += 1,
            _ => runs.push((1, dur)),
        }
    }
    let mut b = B::new();
    b.u32(runs.len() as u32);
    for (c, d) in &runs {
        b.u32(*c).u32(*d);
    }
    stbl.extend(full(b"stts", 0, 0, &b.0));

    // ctts (composition offsets) when any sample has one
    if s.iter().any(|x| x.cts != 0) {
        let mut runs: Vec<(u32, i32)> = Vec::new();
        for x in s.iter() {
            match runs.last_mut() {
                Some((c, o)) if *o == x.cts => *c += 1,
                _ => runs.push((1, x.cts)),
            }
        }
        let mut b = B::new();
        b.u32(runs.len() as u32);
        for (c, o) in &runs {
            b.u32(*c).u32(*o as u32);
        }
        stbl.extend(full(b"ctts", 1, 0, &b.0));
    }

    // stss (sync samples) for video
    if matches!(t.def.kind, TrackKind::Video { .. }) {
        let keys: Vec<u32> = s.iter().enumerate().filter(|(_, x)| x.key).map(|(i, _)| i as u32 + 1).collect();
        let mut b = B::new();
        b.u32(keys.len() as u32);
        for k in keys {
            b.u32(k);
        }
        stbl.extend(full(b"stss", 0, 0, &b.0));
    }

    // stsc
    let mut b = B::new();
    let mut entries: Vec<(u32, u32)> = Vec::new();
    for (i, c) in t.chunks.iter().enumerate() {
        if entries.last().map(|e| e.1) != Some(c.count) {
            entries.push((i as u32 + 1, c.count));
        }
    }
    b.u32(entries.len() as u32);
    for (first, count) in entries {
        b.u32(first).u32(count).u32(1);
    }
    stbl.extend(full(b"stsc", 0, 0, &b.0));

    // stsz
    let mut b = B::new();
    b.u32(0).u32(s.len() as u32);
    for &x in &s.sizes {
        b.u32(x);
    }
    stbl.extend(full(b"stsz", 0, 0, &b.0));

    // co64
    let mut b = B::new();
    b.u32(t.chunks.len() as u32);
    for c in &t.chunks {
        b.u64(c.offset);
    }
    stbl.extend(full(b"co64", 0, 0, &b.0));
    stbl
}

fn descriptor(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![tag];
    let n = payload.len() as u32;
    v.extend_from_slice(&[0x80 | ((n >> 21) & 0x7f) as u8, 0x80 | ((n >> 14) & 0x7f) as u8, 0x80 | ((n >> 7) & 0x7f) as u8, (n & 0x7f) as u8]);
    v.extend_from_slice(payload);
    v
}

fn esds(asc: &[u8], bitrate: u32) -> Vec<u8> {
    let dsi = descriptor(0x05, asc);
    let mut dcd = B::new();
    dcd.u8(0x40).u8(0x15).u8(0).u16(0).u32(bitrate).u32(bitrate).bytes(&dsi);
    let dcd = descriptor(0x04, &dcd.0);
    let sl = descriptor(0x06, &[0x02]);
    let mut es = B::new();
    es.u16(0).u8(0).bytes(&dcd).bytes(&sl);
    full(b"esds", 0, 0, &descriptor(0x03, &es.0))
}

/// AudioSpecificConfig for AAC-LC.
pub fn aac_lc_asc(sample_rate: u32, channels: u16) -> Vec<u8> {
    let idx = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000].iter().position(|&r| r == sample_rate).unwrap_or(3) as u16;
    let v: u16 = (2 << 11) | (idx << 7) | ((channels & 0xf) << 3);
    v.to_be_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn asc_48k_stereo() {
        assert_eq!(aac_lc_asc(48000, 2), vec![0x11, 0x90]);
    }

    /// A snapshot reads its sample data from the recording: the last seconds come back intact.
    #[test]
    fn snapshot_reads_from_the_recording() {
        let dir = std::env::temp_dir().join(format!("nr-snap-{}", std::process::id()));
        let path = dir.join("rec.mp4");
        let video = TrackDef { kind: TrackKind::Video { codec: Codec::H264, width: 64, height: 64, codec_private: vec![1, 0x64, 0, 0x1f, 0xff, 0xe0, 0, 0] }, timescale: 90_000, name: "Video".into(), start_offset: 0, enabled: true };
        let audio = TrackDef { kind: TrackKind::Audio { sample_rate: 48_000, channels: 2, asc: aac_lc_asc(48_000, 2), bitrate: 160_000 }, timescale: 48_000, name: "Mix".into(), start_offset: 0, enabled: true };
        let mut w = Mp4Writer::create(&path, vec![video, audio]).unwrap();
        let vbytes = |i: usize| vec![(i % 251) as u8; 300 + i % 97];
        let abytes = |i: usize| vec![(i % 13) as u8 + 100; 40 + i % 7];
        let mut ai = 0;
        for i in 0..600 {
            // 60 fps video with a keyframe a second, 1024-sample AAC frames in between.
            w.write(0, &vbytes(i), i as i64 * 1500, 0, i % 60 == 0).unwrap();
            while (ai as i64 * 1024) * 90_000 < (i as i64 + 1) * 1500 * 48_000 {
                w.write(1, &abytes(ai), ai as i64 * 1024, 0, true).unwrap();
                ai += 1;
            }
        }
        let snap = w.snapshot(3.0, Some(1)).unwrap();
        assert!(snap.parts.iter().any(|p| matches!(p.1, Part::File { .. })));
        let copy = dir.join("snap.mp4");
        std::fs::write(&copy, snap.to_vec().unwrap()).unwrap();
        let tracks = read_tracks(&copy).unwrap();
        // From the keyframe at or before 3 s from the end (frame 419): frames 360..600.
        assert_eq!(tracks[0].samples.len(), 240);
        let f = File::open(&copy).unwrap();
        let offs = sample_offsets(&tracks[0]);
        for (k, s) in tracks[0].samples.iter().enumerate() {
            let mut b = vec![0u8; s.size as usize];
            read_at(&f, &mut b, offs[k]).unwrap();
            assert_eq!(b, vbytes(360 + k));
        }
        assert!(tracks[1].samples.len() > 100);
        drop(f);
        drop(snap);
        w.finish().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With keyframes 2 s apart (EncoderConfig::keyframe_secs = 2), a clip starts at the keyframe
    /// before its start and an edit list hides the lead-in, so it still plays from exactly `from`.
    #[test]
    fn cut_with_two_second_gop() {
        let dir = std::env::temp_dir().join(format!("nr-cut-gop-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (src, dst) = (dir.join("src.mp4"), dir.join("clip.mp4"));
        let video = TrackDef { kind: TrackKind::Video { codec: Codec::Av1, width: 64, height: 64, codec_private: vec![0x81, 0, 0, 0] }, timescale: 90_000, name: "Video".into(), start_offset: 0, enabled: true };
        let audio = TrackDef { kind: TrackKind::Audio { sample_rate: 48_000, channels: 2, asc: aac_lc_asc(48_000, 2), bitrate: 160_000 }, timescale: 48_000, name: "Mix".into(), start_offset: 0, enabled: true };
        let mut w = Mp4Writer::create(&src, vec![video, audio]).unwrap();
        let vbytes = |i: usize| vec![(i % 251) as u8; 200 + i % 89];
        let mut ai = 0i64;
        for i in 0..600usize {
            w.write(0, &vbytes(i), i as i64 * 1500, 0, i % 120 == 0).unwrap();
            while (ai * 1024) * 90_000 < (i as i64 + 1) * 1500 * 48_000 {
                w.write(1, &[7u8; 40], ai * 1024, 0, true).unwrap();
                ai += 1;
            }
        }
        w.finish().unwrap();
        let len = cut(&src, &dst, 5.3, 8.0).unwrap();
        assert!((len - 2.7).abs() < 1e-9);
        let t = read_tracks(&dst).unwrap();
        // Keyframes at 0, 2, 4, 6, 8 s: the clip's video starts at the one at 4 s (frame 240) and
        // ends before 8 s; 1.3 s of it is lead-in hidden by the edit list.
        assert_eq!(t[0].samples.len(), 240);
        assert!(t[0].samples.get(0).key);
        assert_eq!(t[0].def.start_offset, (5.3f64 * 90_000.0).round() as i64 - 240 * 1500);
        let f = File::open(&dst).unwrap();
        let offs = sample_offsets(&t[0]);
        let mut b = vec![0u8; t[0].samples.get(0).size as usize];
        read_at(&f, &mut b, offs[0]).unwrap();
        assert_eq!(b, vbytes(240));
        drop(f);
        // 4 s of video stored (2 GOPs), 2.7 s shown after the hidden lead-in.
        let stored = probe(&dst).unwrap()[0].1;
        assert!((stored - 4.0).abs() < 1e-9 && (stored - t[0].def.start_offset as f64 / 90_000.0 - 2.7).abs() < 1e-6, "{stored}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sample_table_keeps_every_sample() {
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for case in 0..200 {
            let mut want = Vec::new();
            let mut t = SampleTable::default();
            let mut dts = (rnd() % 1000) as i64 - 500;
            let n = (rnd() % 700) as usize;
            for i in 0..n {
                // Mostly constant steps, sometimes a different one; offsets only in some cases.
                dts += if rnd() % 10 == 0 { (rnd() % 5000) as i64 + 1 } else { 1500 };
                let cts = if case % 2 == 0 && i >= case % 50 { (rnd() % 4) as i32 * 1500 - 1500 } else { 0 };
                let s = Sample { dts, size: (rnd() % 100_000) as u32, cts, key: rnd() % 7 == 0 };
                want.push(s);
                t.push(s);
            }
            assert_eq!(t.len(), want.len());
            for (i, w) in want.iter().enumerate() {
                let g = t.get(i);
                assert_eq!((g.dts, g.size, g.cts, g.key), (w.dts, w.size, w.cts, w.key), "case {case} sample {i}");
            }
            assert_eq!(t.iter().rev().count(), n);
        }
    }

    #[test]
    fn writer_round_trip_and_snapshot() {
        let dir = std::env::temp_dir().join(format!("nrec-mp4-test-{}", std::process::id()));
        let path = dir.join("t.mp4");
        let video = TrackDef { kind: TrackKind::Video { codec: Codec::H264, width: 64, height: 36, codec_private: vec![1, 100, 0, 40, 0xff, 0xe1, 0, 0, 1, 0, 0] }, timescale: 90_000, name: "Video".into(), start_offset: 3000, enabled: true };
        let audio = TrackDef { kind: TrackKind::Audio { sample_rate: 48_000, channels: 2, asc: aac_lc_asc(48_000, 2), bitrate: 160_000 }, timescale: 48_000, name: "Mix".into(), start_offset: 0, enabled: true };
        let mut w = Mp4Writer::create(&path, vec![video, audio]).unwrap();
        let mut want: Vec<Vec<(i64, u32, i32, bool)>> = vec![Vec::new(), Vec::new()];
        let (mut a, mut v) = (0i64, 0i64);
        while v < 600 {
            // B-frame style offsets: I/P frames shown two frames later, B frames at once.
            if a * 1024 * 90_000 <= v * 1500 * 48_000 {
                let d = vec![(a % 251) as u8; 300 + (a % 17) as usize];
                w.write(1, &d, a * 1024, 0, true).unwrap();
                want[1].push((a * 1024, d.len() as u32, 0, true));
                a += 1;
            } else {
                let cts = if v % 3 == 0 { 3000 } else { 0 };
                let d = vec![(v % 253) as u8; 1000 + (v % 29) as usize * 50];
                w.write(0, &d, v * 1500, cts, v % 60 == 0).unwrap();
                want[0].push((v * 1500, d.len() as u32, cts, v % 60 == 0));
                v += 1;
            }
        }
        let snap = w.snapshot(3.0, Some(1)).unwrap();
        assert!((snap.duration - 3.98).abs() < 0.05, "{}", snap.duration);
        let out = w.finish().unwrap();
        let tracks = read_tracks(&out).unwrap();
        assert_eq!(tracks.len(), 2);
        for (t, want) in tracks.iter().zip(&want) {
            let got: Vec<(i64, u32, i32, bool)> = t.samples.iter().map(|s| (s.dts, s.size, s.cts, s.key)).collect();
            let base = want[0].0;
            let want: Vec<(i64, u32, i32, bool)> = want.iter().map(|s| (s.0 - base, s.1, s.2, s.3)).collect();
            assert_eq!(got, want);
        }
        let snap_path = dir.join("snap.mp4");
        std::fs::write(&snap_path, snap.to_vec().unwrap()).unwrap();
        let st = read_tracks(&snap_path).unwrap();
        // From the keyframe at or before 3 s before the end: frame 360 of 600.
        assert_eq!(st[0].samples.len(), 240);
        assert!(st[0].samples.iter().next().unwrap().key);
        if let Ok(keep) = std::env::var("NREC_MP4_TEST_OUT") {
            let _ = std::fs::copy(&out, format!("{keep}.mp4"));
            let _ = std::fs::write(format!("{keep}.snap.mp4"), snap.to_vec().unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
