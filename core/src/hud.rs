//! Replay HUD: a small always-on-top window that plays the last minute over the game.
//! A normal topmost window (no injection), never takes keyboard focus, hidden from screen capture.

use crate::mp4::Snapshot;
use anyhow::{anyhow, Context, Result};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use windows::core::{implement, w, Interface, BSTR, HRESULT, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Graphite chrome bar on top (drag handle) and the slim control strip below the video.
const TOP: i32 = 14;
const BOTTOM: i32 = 26;
const TIMER_ID: usize = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkerKind {
    Kill,
    Death,
    Assist,
    Ult,
    Flash,
    Other,
}

#[derive(Clone, Debug)]
pub struct Marker {
    /// Seconds into the snapshot.
    pub t: f64,
    pub kind: MarkerKind,
}

#[derive(Clone, Debug)]
pub struct HudOptions {
    /// Window rectangle (screen pixels); the video fills the space between the two strips.
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// Keep the HUD out of screen captures (on by default; off only for testing screenshots).
    pub hide_from_capture: bool,
    pub muted: bool,
    pub markers: Vec<Marker>,
}

impl HudOptions {
    /// A HUD half as wide as the game window, centred near its top.
    pub fn over_window(game: RECT) -> Self {
        let gw = (game.right - game.left).max(640);
        let width = (gw / 2).clamp(640, 1600);
        let height = width * 9 / 16 + TOP + BOTTOM;
        Self {
            x: game.left + (gw - width) / 2,
            y: game.top + (game.bottom - game.top) / 12,
            width,
            height,
            hide_from_capture: true,
            muted: true,
            markers: Vec::new(),
        }
    }
}

/// Handle to an open HUD; closing it (or dropping) closes the window.
pub struct Hud {
    hwnd: isize,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Hud {
    /// Opens the HUD on its own thread and returns once the window exists.
    pub fn open(snap: Snapshot, opts: HudOptions) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<Result<isize>>();
        let thread = std::thread::Builder::new().name("nr-hud".into()).spawn(move || {
            if let Err(e) = run(snap, opts, &tx) {
                let _ = tx.send(Err(e));
            }
        })?;
        let hwnd = rx.recv().map_err(|_| anyhow!("HUD thread ended"))??;
        Ok(Self { hwnd, thread: Some(thread) })
    }

    pub fn is_open(&self) -> bool {
        unsafe { IsWindow(HWND(self.hwnd as *mut _)).as_bool() }
    }

    pub fn close(mut self) {
        self.close_inner();
    }

    fn close_inner(&mut self) {
        unsafe {
            let _ = PostMessageW(HWND(self.hwnd as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    /// Blocks until the user closes the window.
    pub fn wait(mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Hud {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.close_inner();
        }
    }
}

/// The snapshot as a COM stream for Media Foundation. Reads come from the recording file as the
/// replay plays, so the last minute is never held in memory. Emptied when the HUD closes, so no
/// late reference keeps the recording open.
type Shared = Arc<Mutex<Option<Snapshot>>>;

#[implement(IStream)]
struct SnapStream {
    snap: Shared,
    pos: Mutex<u64>,
    len: u64,
}

impl ISequentialStream_Impl for SnapStream_Impl {
    fn Read(&self, pv: *mut core::ffi::c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        let mut pos = self.pos.lock().unwrap();
        let buf = unsafe { std::slice::from_raw_parts_mut(pv as *mut u8, cb as usize) };
        let n = match self.snap.lock().unwrap().as_ref().map(|s| s.read_at(*pos, buf)) {
            Some(Ok(n)) => n,
            _ => return E_FAIL,
        };
        *pos += n as u64;
        if !pcbread.is_null() {
            unsafe { *pcbread = n as u32 };
        }
        if n < cb as usize {
            S_FALSE
        } else {
            S_OK
        }
    }

    fn Write(&self, _pv: *const core::ffi::c_void, _cb: u32, _pcbwritten: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for SnapStream_Impl {
    fn Seek(&self, dlibmove: i64, dworigin: STREAM_SEEK, plibnewposition: *mut u64) -> windows::core::Result<()> {
        let mut pos = self.pos.lock().unwrap();
        let base = match dworigin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => *pos as i64,
            STREAM_SEEK_END => self.len as i64,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let p = base.checked_add(dlibmove).filter(|&p| p >= 0).ok_or(windows::core::Error::from(STG_E_INVALIDFUNCTION))?;
        *pos = p as u64;
        if !plibnewposition.is_null() {
            unsafe { *plibnewposition = *pos };
        }
        Ok(())
    }

    fn SetSize(&self, _libnewsize: u64) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(&self, _pstm: Option<&IStream>, _cb: u64, _pcbread: *mut u64, _pcbwritten: *mut u64) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Commit(&self, _grfcommitflags: &STGC) -> windows::core::Result<()> {
        Ok(())
    }

    fn Revert(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn LockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: &LOCKTYPE) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _liboffset: u64, _cb: u64, _dwlocktype: u32) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, pstatstg: *mut STATSTG, _grfstatflag: &STATFLAG) -> windows::core::Result<()> {
        if pstatstg.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *pstatstg = STATSTG { r#type: STGTY_STREAM.0 as u32, cbSize: self.len, ..Default::default() } };
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

#[implement(IMFMediaEngineNotify)]
struct Notify(isize);

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, _event: u32, _p1: usize, _p2: u32) -> windows::core::Result<()> {
        unsafe { invalidate_strip(HWND(self.0 as *mut _)) };
        Ok(())
    }
}

/// Marks the bottom control strip for repainting (play state, position); the top bar changes
/// only on hover.
unsafe fn invalidate_strip(hwnd: HWND) {
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let _ = InvalidateRect(hwnd, Some(&RECT { top: rc.bottom - BOTTOM, ..rc }), false);
}

struct State {
    engine: IMFMediaEngine,
    /// The snapshot the stream reads; emptied on close.
    snap: Shared,
    video: HWND,
    markers: Vec<Marker>,
    duration: f64,
    dragging: bool,
    hover_close: bool,
    /// Mouse over the HUD: only then is the X shown.
    hover: bool,
    muted: bool,
    gdi: Gdi,
}

/// GDI objects kept for the life of the window: the strips repaint about 10 times a second.
struct Gdi {
    /// Memory DC holding both strips (top bar, then the control strip), `w` wide.
    dc: HDC,
    bmp: HBITMAP,
    old_bmp: HGDIOBJ,
    w: i32,
    brushes: Vec<((u8, u8, u8), HBRUSH)>,
    /// 2 px pens: dim, bright.
    pens: [HPEN; 2],
    font: HFONT,
}

impl Gdi {
    unsafe fn new() -> Self {
        Self {
            dc: HDC::default(),
            bmp: HBITMAP::default(),
            old_bmp: HGDIOBJ::default(),
            w: 0,
            brushes: Vec::new(),
            pens: [CreatePen(PS_SOLID, 2, c(DIM)), CreatePen(PS_SOLID, 2, c(TEXT))],
            font: CreateFontW(-12, 0, 0, 0, 600, 0, 0, 0, 0, 0, 0, 5, 0, w!("Consolas")),
        }
    }

    fn brush(&mut self, col: (u8, u8, u8)) -> HBRUSH {
        if let Some(b) = self.brushes.iter().find(|b| b.0 == col) {
            return b.1;
        }
        let b = unsafe { CreateSolidBrush(c(col)) };
        self.brushes.push((col, b));
        b
    }

    /// The memory DC, with a bitmap for strips `w` wide.
    unsafe fn target(&mut self, screen: HDC, w: i32) -> HDC {
        if self.dc.is_invalid() {
            self.dc = CreateCompatibleDC(screen);
        }
        if w != self.w {
            if !self.bmp.is_invalid() {
                SelectObject(self.dc, self.old_bmp);
                let _ = DeleteObject(self.bmp);
            }
            self.bmp = CreateCompatibleBitmap(screen, w, TOP + BOTTOM);
            self.old_bmp = SelectObject(self.dc, self.bmp);
            self.w = w;
        }
        self.dc
    }
}

impl Drop for Gdi {
    fn drop(&mut self) {
        unsafe {
            if !self.dc.is_invalid() {
                SelectObject(self.dc, self.old_bmp);
                let _ = DeleteDC(self.dc);
            }
            if !self.bmp.is_invalid() {
                let _ = DeleteObject(self.bmp);
            }
            for b in &self.brushes {
                let _ = DeleteObject(b.1);
            }
            for p in self.pens {
                let _ = DeleteObject(p);
            }
            let _ = DeleteObject(self.font);
        }
    }
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

// ArenaSweats Pages palette (NEON v2/v3): graphite chrome, gold progress, red for deaths/close.
const CHROME: (u8, u8, u8) = (31, 32, 35);
const CHROME_TOP: (u8, u8, u8) = (52, 53, 58);
const CHROME_BOT: (u8, u8, u8) = (24, 25, 28);
const CHROME_HI: (u8, u8, u8) = (44, 45, 49);
const CHROME_LO: (u8, u8, u8) = (6, 6, 7);
const STRIP: (u8, u8, u8) = (20, 21, 23);
const TEXT: (u8, u8, u8) = (242, 243, 245);
const DIM: (u8, u8, u8) = (154, 156, 162);
const GOLD: (u8, u8, u8) = (235, 179, 69);
const RED: (u8, u8, u8) = (217, 102, 90);
const TRACK: (u8, u8, u8) = (61, 62, 67);

fn c(t: (u8, u8, u8)) -> COLORREF {
    rgb(t.0, t.1, t.2)
}

fn run(snap: Snapshot, opts: HudOptions, ready: &Sender<Result<isize>>) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
        let inst = GetModuleHandleW(None)?;
        let class = w!("newrecord.hud");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let vclass = w!("newrecord.hud.video");
        let vwc = WNDCLASSW { lpfnWndProc: Some(video_proc), hInstance: inst.into(), lpszClassName: vclass, hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0), ..Default::default() };
        RegisterClassW(&vwc);

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            w!("newrecord replay"),
            WS_POPUP | WS_CLIPCHILDREN,
            opts.x,
            opts.y,
            opts.width,
            opts.height,
            None,
            None,
            inst,
            None,
        )?;
        let video = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            vclass,
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE | WS_DISABLED,
            0,
            TOP,
            opts.width,
            opts.height - TOP - BOTTOM,
            hwnd,
            None,
            inst,
            None,
        )?;
        if opts.hide_from_capture {
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        }

        // Media Foundation's media engine renders straight into the child window (it decodes on
        // the GPU by itself).
        let factory: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_ALL)?;
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 3)?;
        let attrs = attrs.unwrap();
        let notify: IMFMediaEngineNotify = Notify(hwnd.0 as isize).into();
        attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        attrs.SetUINT64(&MF_MEDIA_ENGINE_PLAYBACK_HWND, video.0 as u64)?;
        attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
        let engine = factory.CreateInstance(0, &attrs).context("media engine")?;
        let ex: IMFMediaEngineEx = engine.cast()?;
        let duration = snap.duration;
        let len = snap.len;
        let shared: Shared = Arc::new(Mutex::new(Some(snap)));
        let stream: IStream = SnapStream { snap: shared.clone(), pos: Mutex::new(0), len }.into();
        let bytes = MFCreateMFByteStreamOnStream(&stream)?;
        ex.SetSourceFromByteStream(&bytes, &BSTR::from("replay.mp4"))?;
        engine.SetMuted(opts.muted)?;
        engine.SetAutoPlay(true)?;
        engine.Play()?;

        let state = Box::new(State { engine, snap: shared, video, markers: opts.markers.clone(), duration, dragging: false, hover_close: false, hover: false, muted: opts.muted, gdi: Gdi::new() });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
        SetTimer(hwnd, TIMER_ID, 100, None);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = ready.send(Ok(hwnd.0 as isize));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Ok(())
    }
}

unsafe fn state<'a>(hwnd: HWND) -> Option<&'a mut State> {
    let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
    p.as_mut()
}

fn close_rect(w: i32) -> RECT {
    RECT { left: w - 30, top: 0, right: w, bottom: TOP }
}

fn bar_rect(w: i32, h: i32) -> RECT {
    RECT { left: 36, top: h - BOTTOM + 5, right: w - 92, bottom: h - 6 }
}

fn play_rect(h: i32) -> RECT {
    RECT { left: 6, top: h - BOTTOM, right: 30, bottom: h }
}

fn speaker_rect(w: i32, h: i32) -> RECT {
    RECT { left: w - 34, top: h - BOTTOM, right: w - 6, bottom: h }
}

fn inside(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

unsafe fn seek_to(st: &mut State, w: i32, h: i32, x: i32) {
    let b = bar_rect(w, h);
    let f = ((x - b.left) as f64 / (b.right - b.left).max(1) as f64).clamp(0.0, 1.0);
    let d = st.engine.GetDuration();
    let d = if d.is_finite() && d > 0.0 { d } else { st.duration };
    let _ = st.engine.SetCurrentTime(f * d);
}

unsafe fn paint(hwnd: HWND, st: &mut State) {
    let mut ps = PAINTSTRUCT::default();
    let hdc0 = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let (w, h) = (rc.right, rc.bottom);
    // Only the strips that need it are drawn: the timer and the player repaint the bottom one.
    let (top_dirty, bottom_dirty) = (ps.rcPaint.top < TOP, ps.rcPaint.bottom > h - BOTTOM);
    // Double-buffered in one bitmap: the top bar, then the control strip. No text anywhere but the time.
    let g = &mut st.gdi;
    let hdc = g.target(hdc0, w);
    let fill = |r: RECT, b: HBRUSH| {
        FillRect(hdc, &r, b);
    };
    let white = g.brush(TEXT);
    let oldb = SelectObject(hdc, white);
    let oldp = SelectObject(hdc, g.pens[st.hover_close as usize]);

    if top_dirty {
        // Top chrome: brushed graphite (a light-to-dark ramp with alternating rows), a highlight
        // edge, a dark seam, and the X at the right end. Nothing else.
        for y in 0..TOP {
            let f = y as f32 / (TOP - 1).max(1) as f32;
            let lift = if y % 2 == 0 { 4.0 } else { 0.0 };
            let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * f + lift).clamp(0.0, 255.0) as u8;
            fill(RECT { left: 0, top: y, right: w, bottom: y + 1 }, g.brush((mix(CHROME_TOP.0, CHROME_BOT.0), mix(CHROME_TOP.1, CHROME_BOT.1), mix(CHROME_TOP.2, CHROME_BOT.2))));
        }
        fill(RECT { left: 0, top: 0, right: w, bottom: 1 }, g.brush(CHROME_HI));
        fill(RECT { left: 0, top: TOP - 1, right: w, bottom: TOP }, g.brush(CHROME_LO));
        let cr = close_rect(w);
        if st.hover_close {
            fill(cr, g.brush(RED));
        }
        let (cx, cy) = ((cr.left + cr.right) / 2, TOP / 2);
        let _ = MoveToEx(hdc, cx - 4, cy - 4, None);
        let _ = LineTo(hdc, cx + 5, cy + 5);
        let _ = MoveToEx(hdc, cx + 4, cy - 4, None);
        let _ = LineTo(hdc, cx - 5, cy + 5);
        let _ = BitBlt(hdc0, 0, 0, w, TOP, hdc, 0, 0, SRCCOPY);
    }

    if bottom_dirty {
        // Bottom strip: play/pause, slim scrub bar with event ticks, speaker. Drawn in window
        // coordinates, shifted into the bitmap below the top bar.
        let mut org = POINT::default();
        let _ = SetViewportOrgEx(hdc, 0, TOP - (h - BOTTOM), Some(&mut org as *mut POINT));
        fill(RECT { left: 0, top: h - BOTTOM, right: w, bottom: h }, g.brush(STRIP));
        fill(RECT { left: 0, top: h - BOTTOM, right: w, bottom: h - BOTTOM + 1 }, g.brush(CHROME_HI));
        fill(RECT { left: 0, top: h - 2, right: w, bottom: h }, g.brush(CHROME));
        let pos = st.engine.GetCurrentTime();
        let d = st.engine.GetDuration();
        let dur = if d.is_finite() && d > 0.0 { d } else { st.duration };
        let paused = st.engine.IsPaused().as_bool() || st.engine.IsEnded().as_bool();
        let nopen = SelectObject(hdc, GetStockObject(NULL_PEN));
        let pr = play_rect(h);
        let (px, py) = ((pr.left + pr.right) / 2, (pr.top + pr.bottom) / 2 - 1);
        if paused {
            let _ = Polygon(hdc, &[POINT { x: px - 4, y: py - 6 }, POINT { x: px - 4, y: py + 6 }, POINT { x: px + 6, y: py }]);
        } else {
            fill(RECT { left: px - 5, top: py - 5, right: px - 1, bottom: py + 6 }, white);
            fill(RECT { left: px + 2, top: py - 5, right: px + 6, bottom: py + 6 }, white);
        }
        let b = bar_rect(w, h);
        let mid = (b.top + b.bottom) / 2;
        fill(RECT { left: b.left, top: mid - 1, right: b.right, bottom: mid + 2 }, g.brush(TRACK));
        let span = (b.right - b.left) as f64;
        let xpos = b.left + (span * (pos / dur.max(0.001)).clamp(0.0, 1.0)) as i32;
        fill(RECT { left: b.left, top: mid - 1, right: xpos, bottom: mid + 2 }, g.brush(GOLD));
        for m in &st.markers {
            let x = b.left + (span * (m.t / dur.max(0.001)).clamp(0.0, 1.0)) as i32;
            let col = match m.kind {
                MarkerKind::Kill => GOLD,
                MarkerKind::Death => RED,
                MarkerKind::Assist => (166, 203, 255),
                MarkerKind::Ult => (216, 182, 255),
                MarkerKind::Flash => (91, 140, 255),
                MarkerKind::Other => DIM,
            };
            fill(RECT { left: x - 1, top: mid - 5, right: x + 2, bottom: mid + 6 }, g.brush(col));
        }
        fill(RECT { left: xpos - 2, top: mid - 6, right: xpos + 2, bottom: mid + 7 }, white);
        // Time left, e.g. "-0:42".
        let oldf = SelectObject(hdc, g.font);
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, c(DIM));
        let left = (dur - pos).max(0.0) as i64;
        let mut label: Vec<u16> = format!("-{}:{:02}", left / 60, left % 60).encode_utf16().collect();
        let mut tr = RECT { left: w - 88, top: h - BOTTOM, right: w - 38, bottom: h - 1 };
        DrawTextW(hdc, &mut label, &mut tr, DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
        SelectObject(hdc, oldf);
        // Speaker: a small box and cone, with a slash when muted.
        let sr = speaker_rect(w, h);
        let (sx, sy) = ((sr.left + sr.right) / 2 - 3, (sr.top + sr.bottom) / 2 - 1);
        let _ = Polygon(hdc, &[POINT { x: sx - 6, y: sy - 3 }, POINT { x: sx - 3, y: sy - 3 }, POINT { x: sx + 2, y: sy - 7 }, POINT { x: sx + 2, y: sy + 7 }, POINT { x: sx - 3, y: sy + 3 }, POINT { x: sx - 6, y: sy + 3 }]);
        SelectObject(hdc, nopen);
        if st.muted {
            let _ = MoveToEx(hdc, sx + 5, sy - 4, None);
            let _ = LineTo(hdc, sx + 12, sy + 4);
            let _ = MoveToEx(hdc, sx + 12, sy - 4, None);
            let _ = LineTo(hdc, sx + 5, sy + 4);
        } else {
            let _ = MoveToEx(hdc, sx + 6, sy - 3, None);
            let _ = LineTo(hdc, sx + 6, sy + 4);
            let _ = MoveToEx(hdc, sx + 10, sy - 6, None);
            let _ = LineTo(hdc, sx + 10, sy + 7);
        }
        let _ = SetViewportOrgEx(hdc, org.x, org.y, None);
        let _ = BitBlt(hdc0, 0, h - BOTTOM, w, BOTTOM, hdc, 0, TOP, SRCCOPY);
    }
    SelectObject(hdc, oldb);
    SelectObject(hdc, oldp);
    let _ = EndPaint(hwnd, &ps);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let x = (lp.0 & 0xffff) as i16 as i32;
    let y = ((lp.0 >> 16) & 0xffff) as i16 as i32;
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let (w, h) = (rc.right, rc.bottom);
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => {
            let mut p = POINT { x, y };
            let _ = ScreenToClient(hwnd, &mut p);
            let e = 6;
            let (l, r, t, b) = (p.x < e, p.x >= w - e, p.y < e, p.y >= h - e);
            let code = match (l, r, t, b) {
                (true, _, true, _) => HTTOPLEFT,
                (_, true, true, _) => HTTOPRIGHT,
                (true, _, _, true) => HTBOTTOMLEFT,
                (_, true, _, true) => HTBOTTOMRIGHT,
                (true, ..) => HTLEFT,
                (_, true, ..) => HTRIGHT,
                (_, _, true, _) => HTTOP,
                (.., true) => HTBOTTOM,
                _ if p.y < TOP && !inside(&close_rect(w), p.x, p.y) => HTCAPTION,
                _ => HTCLIENT,
            };
            return LRESULT(code as isize);
        }
        WM_SIZING => {
            // Keep the video 16:9 while resizing.
            let r = &mut *(lp.0 as *mut RECT);
            let vw = (r.right - r.left).max(480);
            let want_h = vw * 9 / 16 + TOP + BOTTOM;
            let edge = wp.0 as u32;
            if edge == WMSZ_TOP || edge == WMSZ_TOPLEFT || edge == WMSZ_TOPRIGHT {
                r.top = r.bottom - want_h;
            } else {
                r.bottom = r.top + want_h;
            }
            return LRESULT(1);
        }
        WM_SIZE => {
            if let Some(st) = state(hwnd) {
                let vh = (h - TOP - BOTTOM).max(1);
                let _ = MoveWindow(st.video, 0, TOP, w, vh, true);
                if let Ok(ex) = st.engine.cast::<IMFMediaEngineEx>() {
                    let dst = RECT { left: 0, top: 0, right: w, bottom: vh };
                    let _ = ex.UpdateVideoStream(None, Some(&dst), None);
                }
            }
            let _ = InvalidateRect(hwnd, None, false);
        }
        WM_TIMER => {
            if let Some(st) = state(hwnd) {
                let mut p = POINT::default();
                let mut wr = RECT::default();
                let _ = GetCursorPos(&mut p);
                let _ = GetWindowRect(hwnd, &mut wr);
                st.hover = inside(&wr, p.x, p.y);
                if !st.hover && st.hover_close {
                    st.hover_close = false;
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            invalidate_strip(hwnd);
        }
        WM_PAINT => {
            if let Some(st) = state(hwnd) {
                paint(hwnd, st);
                return LRESULT(0);
            }
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_MOUSEMOVE => {
            if let Some(st) = state(hwnd) {
                let hc = inside(&close_rect(w), x, y);
                if hc != st.hover_close {
                    st.hover_close = hc;
                    let _ = InvalidateRect(hwnd, None, false);
                }
                if st.dragging {
                    seek_to(st, w, h, x);
                }
            }
        }
        WM_LBUTTONDOWN => {
            if let Some(st) = state(hwnd) {
                if inside(&close_rect(w), x, y) {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                if inside(&speaker_rect(w, h), x, y) {
                    st.muted = !st.muted;
                    let _ = st.engine.SetMuted(st.muted);
                } else if inside(&play_rect(h), x, y) {
                    if st.engine.IsPaused().as_bool() || st.engine.IsEnded().as_bool() {
                        if st.engine.IsEnded().as_bool() {
                            let _ = st.engine.SetCurrentTime(0.0);
                        }
                        let _ = st.engine.Play();
                    } else {
                        let _ = st.engine.Pause();
                    }
                } else if y >= h - BOTTOM {
                    st.dragging = true;
                    SetCapture(hwnd);
                    seek_to(st, w, h, x);
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        WM_LBUTTONUP => {
            if let Some(st) = state(hwnd) {
                if st.dragging {
                    st.dragging = false;
                    let _ = ReleaseCapture();
                }
            }
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        WM_DESTROY => {
            let _ = KillTimer(hwnd, TIMER_ID);
            let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
            if !p.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let st = Box::from_raw(p);
                let _ = st.engine.Shutdown();
                // Close the recording file now, whatever Media Foundation still holds.
                st.snap.lock().unwrap().take();
                drop(st);
            }
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

unsafe extern "system" fn video_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// True when Windows can decode AV1 (Microsoft's AV1 Video Extension, or a GPU's own decoder):
/// the replay HUD plays through Media Foundation, so AV1 is recorded only where this holds.
pub fn can_play_av1() -> bool {
    unsafe {
        if MFStartup(MF_VERSION, MFSTARTUP_LITE).is_err() {
            return false;
        }
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_AV1 };
        let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
        let ok = MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, flags, Some(&input), None, &mut acts, &mut n).is_ok();
        if !acts.is_null() {
            for i in 0..n as usize {
                drop(std::ptr::read(acts.add(i)));
            }
            CoTaskMemFree(Some(acts as *const _));
        }
        let _ = MFShutdown();
        ok && n > 0
    }
}

/// Decodes the first `frames` video frames of `path` through Media Foundation, as the HUD does
/// (a check that Windows plays a recording's format). Returns the frames decoded.
pub fn decode_check(path: &std::path::Path, frames: u32) -> Result<u32> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
        let run = || -> Result<u32> {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.ok_or_else(|| anyhow!("no attributes"))?;
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            let r = MFCreateSourceReaderFromURL(&windows::core::HSTRING::from(path.as_os_str()), &attrs).context("open")?;
            let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            r.SetCurrentMediaType(stream, None, &t).context("no decoder for this video")?;
            let mut got = 0;
            while got < frames {
                let (mut flags, mut sample) = (0u32, None);
                r.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample)).context("decode")?;
                got += sample.is_some() as u32;
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    break;
                }
            }
            Ok(got)
        };
        let res = run();
        let _ = MFShutdown();
        res
    }
}
