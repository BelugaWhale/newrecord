//! Measures small areas of our own captured game picture (the R ability icon, the Arena phase
//! icon above the round timer) on the recording thread. Only our captured frames are read.

use crate::d3d::Gpu;
use std::collections::VecDeque;
use std::sync::Mutex;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

const SIZE: u32 = 96;

/// A square area of the game picture. League scales its HUD with the window height and centres
/// it horizontally, so positions are in units of the picture height, x measured from the centre.
/// Measured on 1920x1080 frames with HUD scale 0.21.
#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub dx: f32,
    pub cy: f32,
    pub size: f32,
}

impl Region {
    /// The R (ultimate) ability icon.
    pub const R_ICON: Region = Region { dx: -1.0 / 1080.0, cy: 1002.0 / 1080.0, size: 30.0 / 1080.0 };
    /// The key label under the R icon's lower left corner: gold while R is ready, grey otherwise.
    pub const R_KEY: Region = Region { dx: -20.5 / 1080.0, cy: 1023.5 / 1080.0, size: 10.0 / 1080.0 };
    /// The summoner spell icons (D, F), right of R and smaller.
    pub const D_ICON: Region = Region { dx: 48.0 / 1080.0, cy: 999.0 / 1080.0, size: 22.0 / 1080.0 };
    pub const F_ICON: Region = Region { dx: 85.0 / 1080.0, cy: 999.0 / 1080.0, size: 22.0 / 1080.0 };
    /// Arena: the icon above the round timer: yellow while shopping, grey crossed swords in combat.
    pub const ARENA_PHASE: Region = Region { dx: 0.0, cy: 39.0 / 1080.0, size: 30.0 / 1080.0 };

    /// The square's left, top and side in pixels on a `w` x `h` picture (at most `max` wide).
    pub fn rect(&self, w: u32, h: u32, max: u32) -> (u32, u32, u32) {
        let side = ((self.size * h as f32) as u32).clamp(4, max.min(w).min(h));
        let cx = w as i64 / 2 + (self.dx * h as f32) as i64;
        let cy = (self.cy * h as f32) as i64;
        let left = (cx - side as i64 / 2).clamp(0, (w - side) as i64) as u32;
        let top = (cy - side as i64 / 2).clamp(0, (h - side) as i64) as u32;
        (left, top, side)
    }
}

/// Measures a `side` x `side` square of BGRA pixels: pixel (x, y) at `data[at + y * stride + x * 4]`.
pub fn measure(data: &[u8], at: usize, stride: usize, side: usize) -> Measure {
    let (mut luma, mut colour) = (0u64, 0u64);
    let (mut yellow, mut grey, mut blue, mut gold, mut neutral) = (0u32, 0u32, 0u32, 0u32, 0u32);
    for y in 0..side {
        let row = &data[at + y * stride..at + y * stride + side * 4];
        for px in row.chunks_exact(4) {
            let (b, g, r) = (px[0] as i32, px[1] as i32, px[2] as i32);
            luma += ((r * 77 + g * 150 + b * 29) >> 8) as u64;
            if r > 170 && g > 120 && b < 100 && r - b > 100 {
                yellow += 1;
            } else if (r - g).abs() < 20 && (g - b).abs() < 20 && r > 110 {
                grey += 1;
            }
            if b > r + 60 && b > g + 15 {
                blue += 1;
            }
            if r > 190 && g > 170 && r - b > 40 {
                gold += 1;
            }
            let (hi, lo) = (r.max(g).max(b), r.min(g).min(b));
            colour += (hi - lo) as u64;
            if hi - lo < 12 && hi > 22 && hi < 130 {
                neutral += 1;
            }
        }
    }
    let n = (side * side).max(1) as f32;
    Measure { luma: luma as f32 / n, yellow: yellow as f32 / n, grey: grey as f32 / n, blue: blue as f32 / n, gold: gold as f32 / n, neutral: neutral as f32 / n, colour: colour as f32 / n }
}

/// What we keep from one look at a region.
#[derive(Clone, Copy, Debug, Default)]
pub struct Measure {
    /// Mean luminance 0..255.
    pub luma: f32,
    /// Share of strongly yellow pixels.
    pub yellow: f32,
    /// Share of light grey pixels.
    pub grey: f32,
    /// Share of strongly blue pixels (an ability icon's cooldown fill).
    pub blue: f32,
    /// Share of pale gold pixels (an ability's key label while it is ready).
    pub gold: f32,
    /// Share of dark to mid grey pixels (Arena's Flash shows a grey hourglass after use).
    pub neutral: f32,
    /// Mean colourfulness: the largest minus the smallest channel, 0..255.
    pub colour: f32,
}

/// Measurements over time (QPC time in 100 ns), the last 40 s or so.
#[derive(Default)]
pub struct Samples(pub Mutex<VecDeque<(i64, Measure)>>);

impl Samples {
    pub fn push(&self, t: i64, m: Measure) {
        let mut q = self.0.lock().unwrap();
        q.push_back((t, m));
        while q.len() > 1200 {
            q.pop_front();
        }
    }

    /// Mean luminance in [from, to) (QPC 100 ns), if any samples.
    pub fn mean_luma(&self, from: i64, to: i64) -> Option<f32> {
        self.mean_of(from, to, |m| m.luma)
    }

    /// Mean of one measure over samples with `from <= t < to` (QPC 100 ns).
    pub fn mean_of(&self, from: i64, to: i64, f: impl Fn(&Measure) -> f32) -> Option<f32> {
        let q = self.0.lock().unwrap();
        let v: Vec<f32> = q.iter().filter(|(t, _)| *t >= from && *t < to).map(|x| f(&x.1)).collect();
        (!v.is_empty()).then(|| v.iter().sum::<f32>() / v.len() as f32)
    }

    /// Samples newer than `after`.
    pub fn since(&self, after: i64) -> Vec<(i64, Measure)> {
        self.0.lock().unwrap().iter().filter(|(t, _)| *t > after).copied().collect()
    }
}

/// A watched icon changing from one frame to the next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Jump {
    pub region: usize,
    /// When the new look was on screen (QPC 100 ns).
    pub t: i64,
    /// Mean difference per channel, 0..255.
    pub size: f32,
    /// It went darker, after a quiet moment: what an icon does when its ability or item is used (it
    /// greys out or fills blue). An icon that gets ready again flashes white, and one pressed while on
    /// cooldown blinks lighter and back within 0.1 s.
    pub used: bool,
}

/// Icon changes worth keeping, the last few seconds.
#[derive(Default)]
pub struct Jumps(Mutex<VecDeque<Jump>>);

impl Jumps {
    /// Smaller changes are the picture's own noise and cooldown numbers ticking.
    const KEEP: f32 = 12.0;

    fn push(&self, j: Jump) {
        if j.size < Self::KEEP {
            return;
        }
        let mut q = self.0.lock().unwrap();
        q.push_back(j);
        while q.len() > 2000 {
            q.pop_front();
        }
    }

    /// Changes newer than `after`, in time order.
    pub fn since(&self, after: i64) -> Vec<Jump> {
        self.0.lock().unwrap().iter().filter(|j| j.t > after).copied().collect()
    }
}

/// The last look at each region as an 8 x 8 grid of mean colours, to tell a change from the look before.
pub struct Looks(Vec<Look>);

#[derive(Clone, Default)]
struct Look {
    grid: Option<[[u8; 3]; 64]>,
    luma: f32,
    /// When it last changed by `Jumps::KEEP` or more.
    changed: i64,
}

/// An icon was quiet if it hadn't changed for this long (QPC 100 ns).
const QUIET: i64 = 1_300_000;

impl Looks {
    pub fn new(n: usize) -> Self {
        Self(vec![Look::default(); n])
    }

    /// Takes a new look at region `i` and compares it with the last one.
    fn change(&mut self, i: usize, data: &[u8], at: usize, stride: usize, side: usize, t: i64) -> Jump {
        let mut g = [[0u8; 3]; 64];
        for (c, cell) in g.iter_mut().enumerate() {
            let (cx, cy) = (c % 8, c / 8);
            let (x0, x1) = (cx * side / 8, ((cx + 1) * side / 8).max(cx * side / 8 + 1));
            let (y0, y1) = (cy * side / 8, ((cy + 1) * side / 8).max(cy * side / 8 + 1));
            let mut sum = [0u32; 3];
            for y in y0..y1 {
                for px in data[at + y * stride + x0 * 4..at + y * stride + x1 * 4].chunks_exact(4) {
                    (0..3).for_each(|k| sum[k] += px[k] as u32);
                }
            }
            let n = ((x1 - x0) * (y1 - y0)) as u32;
            *cell = sum.map(|s| (s / n) as u8);
        }
        let l = &mut self.0[i];
        let d = l.grid.map_or(0, |old| old.iter().flatten().zip(g.iter().flatten()).map(|(a, b)| a.abs_diff(*b) as u32).sum::<u32>());
        let size = d as f32 / 192.0;
        // The pixels are blue, green, red.
        let luma = g.iter().map(|c| c[0] as f32 * 0.114 + c[1] as f32 * 0.586 + c[2] as f32 * 0.3).sum::<f32>() / 64.0;
        let used = luma < l.luma * 0.9 && t - l.changed > QUIET;
        l.grid = Some(g);
        l.luma = luma;
        if size >= Jumps::KEEP {
            l.changed = t;
        }
        Jump { region: i, t, size, used }
    }
}

pub struct Tap {
    regions: Vec<Region>,
    /// Two CPU-readable textures used in turn, each holding every region side by side (region i
    /// at x = i * SIZE), so one map reads them all.
    staging: [ID3D11Texture2D; 2],
    /// Per texture: the frame time and each region's side, while a copy is waiting to be read.
    pending: [Option<i64>; 2],
    sides: [Vec<u32>; 2],
    next: usize,
}

impl Tap {
    pub fn new(gpu: &Gpu, regions: &[Region]) -> windows::core::Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: SIZE * regions.len().max(1) as u32,
            Height: SIZE,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mk = || -> windows::core::Result<ID3D11Texture2D> {
            let mut t = None;
            unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut t))? };
            Ok(t.unwrap())
        };
        let n = regions.len();
        Ok(Self { regions: regions.to_vec(), staging: [mk()?, mk()?], pending: [None, None], sides: [vec![0; n], vec![0; n]], next: 0 })
    }

    /// Queues a copy of each region from this frame and reads back the copies queued on the
    /// previous call (a frame later, so the GPU is never waited on). `out[i]` gets region i.
    pub fn sample(&mut self, gpu: &Gpu, src: &ID3D11Texture2D, w: u32, h: u32, t: i64, out: &[Samples]) {
        self.read(gpu, src, w, h, t, |k, data, at, stride, side, tj| {
            if let Some(o) = out.get(k) {
                o.push(tj, measure(data, at, stride, side));
            }
        });
    }

    /// The same for how much each region changed since the last call.
    pub fn changes(&mut self, gpu: &Gpu, src: &ID3D11Texture2D, w: u32, h: u32, t: i64, looks: &mut Looks, out: &Jumps) {
        self.read(gpu, src, w, h, t, |k, data, at, stride, side, tj| out.push(looks.change(k, data, at, stride, side, tj)));
    }

    /// `f(region, pixels, offset, stride, side, frame time)` for each region.
    fn read(&mut self, gpu: &Gpu, src: &ID3D11Texture2D, w: u32, h: u32, t: i64, mut f: impl FnMut(usize, &[u8], usize, usize, usize, i64)) {
        let i = self.next;
        self.next ^= 1;
        let j = i ^ 1;
        unsafe {
            for (k, r) in self.regions.iter().enumerate() {
                let (left, top, side) = r.rect(w, h, SIZE);
                let bx = D3D11_BOX { left, top, front: 0, right: left + side, bottom: top + side, back: 1 };
                gpu.context.CopySubresourceRegion(&self.staging[i], 0, k as u32 * SIZE, 0, 0, src, 0, Some(&bx));
                self.sides[i][k] = side;
            }
            self.pending[i] = Some(t);
            let Some(tj) = self.pending[j].take() else { return };
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            if gpu.context.Map(&self.staging[j], 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut m)).is_err() {
                return;
            }
            // The rows of the texture (the last one only as wide as the regions).
            let len = ((SIZE - 1) * m.RowPitch) as usize + (SIZE * 4) as usize * self.regions.len();
            let data = std::slice::from_raw_parts(m.pData as *const u8, len);
            for (k, side) in self.sides[j].iter().enumerate() {
                f(k, data, k * SIZE as usize * 4, m.RowPitch as usize, *side as usize, tj);
            }
            gpu.context.Unmap(&self.staging[j], 0);
        }
    }
}

/// Arena phase from the icon above the round timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Shop,
    Fight,
}

/// Turns phase-icon measurements into debounced phase changes.
#[derive(Default)]
pub struct PhaseTracker {
    pub phase: Option<Phase>,
    candidate: Option<(Phase, i64)>,
    last_t: i64,
}

impl PhaseTracker {
    /// Time of the newest sample fed so far.
    pub fn last_t(&self) -> i64 {
        self.last_t
    }

    /// Feeds samples; returns the phase changes as (time the new look began, new phase).
    pub fn feed(&mut self, samples: &[(i64, Measure)]) -> Vec<(i64, Phase)> {
        const HOLD: i64 = 7_500_000; // the new look must last 0.75 s
        let mut changes = Vec::new();
        for &(t, m) in samples {
            if t <= self.last_t {
                continue;
            }
            self.last_t = t;
            let seen = if m.yellow > 0.10 {
                Some(Phase::Shop)
            } else if m.grey > 0.06 && m.yellow < 0.03 {
                Some(Phase::Fight)
            } else {
                None
            };
            match seen {
                Some(p) if Some(p) != self.phase => match self.candidate {
                    Some((c, since)) if c == p => {
                        if t - since >= HOLD {
                            self.phase = Some(p);
                            self.candidate = None;
                            changes.push((since, p));
                        }
                    }
                    _ => self.candidate = Some((p, t)),
                },
                Some(_) => self.candidate = None,
                None => {}
            }
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_seen_once() {
        let (side, stride) = (30usize, 96 * 4);
        let pic = |v: u8| vec![v; stride * 96];
        let mut l = Looks::new(1);
        let mut d = |p: &[u8], t: i64| {
            let j = l.change(0, p, 0, stride, side, t * 10_000);
            (j.size, j.used)
        };
        // Ready, used (darker), then ready again (lighter).
        assert_eq!((d(&pic(100), 1000), d(&pic(100), 1016), d(&pic(40), 1033), d(&pic(40), 1050)), ((0.0, false), (0.0, false), (60.0, true), (0.0, false)));
        assert_eq!(d(&pic(100), 3000), (60.0, false));
        // Pressed on cooldown: a blink lighter and back is no use.
        assert_eq!((d(&pic(150), 4000), d(&pic(100), 4050)), ((50.0, false), (50.0, false)));
        // Smaller than the grid: still every cell has a pixel.
        let mut l = Looks::new(1);
        l.change(0, &pic(0), 0, stride, 4, 0);
        assert_eq!(l.change(0, &pic(9), 0, stride, 4, 1).size, 9.0);
    }

    #[test]
    fn phases_debounce() {
        let shop = Measure { yellow: 0.3, ..Default::default() };
        let fight = Measure { grey: 0.2, ..Default::default() };
        let mut s = Vec::new();
        for k in 0..40 {
            // 4 Hz: shop for 4 s, one fight-looking blip, shop again, then fight.
            let m = if k == 10 || k >= 20 { fight } else { shop };
            s.push((k as i64 * 2_500_000 + 1, m));
        }
        let mut p = PhaseTracker::default();
        let ch = p.feed(&s);
        assert_eq!(ch.len(), 2);
        assert_eq!(ch[0].1, Phase::Shop);
        assert_eq!(ch[1], (20 * 2_500_000 + 1, Phase::Fight));
    }
}
