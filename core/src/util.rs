use std::sync::OnceLock;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

fn qpc_freq() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        unsafe { QueryPerformanceFrequency(&mut f).ok() };
        f.max(1)
    })
}

/// Current time on the QPC clock, in 100 ns units (the unit WASAPI and Windows Graphics Capture use).
pub fn now_hns() -> i64 {
    let mut c = 0i64;
    unsafe { QueryPerformanceCounter(&mut c).ok() };
    let f = qpc_freq();
    ((c as i128 * 10_000_000) / f as i128) as i64
}

/// Standard base64 with padding (for an HTTP Basic auth header).
pub fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Wrapper to move COM objects and raw pointers into a worker thread that owns them from then on.
pub struct SendBox<T>(pub T);
unsafe impl<T> Send for SendBox<T> {}

/// Text kept out of the binary in plain form: XOR-ed at compile time, decoded when used (see `hidden!`).
pub struct Hidden<const N: usize>(pub [u8; N]);

impl<const N: usize> Hidden<N> {
    pub const fn new(s: &str) -> Self {
        let b = s.as_bytes();
        let mut o = [0u8; N];
        let mut i = 0;
        while i < N {
            o[i] = b[i] ^ Self::key(i);
            i += 1;
        }
        Hidden(o)
    }

    const fn key(i: usize) -> u8 {
        (0x5a ^ (i as u8).wrapping_mul(29)).wrapping_add(0x33)
    }

    pub fn text(&self) -> String {
        String::from_utf8(self.0.iter().enumerate().map(|(i, b)| b ^ Self::key(i)).collect()).unwrap_or_default()
    }
}

/// A string literal that doesn't appear as plain text in the binary.
#[macro_export]
macro_rules! hidden {
    ($s:expr) => {{
        const H: $crate::util::Hidden<{ $s.len() }> = $crate::util::Hidden::new($s);
        H.text()
    }};
}
