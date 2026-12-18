//! `nrec record --perf`: this process's CPU, memory and per-thread CPU time and context switches,
//! read the way Task Manager does (NtQuerySystemInformation), for measuring the recorder.

use std::collections::HashMap;
use std::ffi::c_void;
use windows::core::{s, w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HMODULE};
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleExW, GetModuleHandleW, GetProcAddress, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetThreadDescription, OpenThread, THREAD_QUERY_INFORMATION, THREAD_QUERY_LIMITED_INFORMATION};

#[derive(Clone, Default)]
pub struct Thread {
    pub tid: u32,
    /// 100 ns units.
    pub cpu: i64,
    pub switches: u32,
}

#[derive(Clone, Default)]
pub struct Snap {
    /// QPC time, 100 ns.
    pub at: i64,
    pub cpu: i64,
    pub private: u64,
    pub working_set: u64,
    pub handles: u32,
    pub threads: Vec<Thread>,
}

type NtQsi = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;
type NtQit = unsafe extern "system" fn(isize, u32, *mut c_void, u32, *mut u32) -> i32;

fn ntdll<T>(name: windows::core::PCSTR) -> Option<T> {
    unsafe {
        let m = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let p = GetProcAddress(m, name)?;
        Some(std::mem::transmute_copy(&p))
    }
}

pub fn snap() -> Snap {
    let mut out = Snap { at: newrecord_core::util::now_hns(), ..Default::default() };
    let Some(q) = ntdll::<NtQsi>(s!("NtQuerySystemInformation")) else { return out };
    let me = unsafe { GetCurrentProcessId() } as usize;
    let mut buf: Vec<u64> = vec![0; 1 << 18];
    loop {
        let mut need = 0u32;
        // SystemProcessInformation = 5
        let st = unsafe { q(5, buf.as_mut_ptr() as *mut c_void, (buf.len() * 8) as u32, &mut need) };
        if st == 0 {
            break;
        }
        if buf.len() * 8 > (64 << 20) {
            return out;
        }
        buf = vec![0; (need as usize / 8 + 4096).max(buf.len() * 2)];
    }
    let base = buf.as_ptr() as *const u8;
    let rd = |p: *const u8, off: usize| -> u64 { unsafe { (p.add(off) as *const u64).read_unaligned() } };
    let rd32 = |p: *const u8, off: usize| -> u32 { unsafe { (p.add(off) as *const u32).read_unaligned() } };
    let mut p = base;
    loop {
        let next = rd32(p, 0);
        if rd(p, 0x50) as usize == me {
            let n = rd32(p, 4) as usize;
            out.cpu = (rd(p, 0x28) + rd(p, 0x30)) as i64;
            out.handles = rd32(p, 0x60);
            out.working_set = rd(p, 0x90);
            out.private = rd(p, 0xc8);
            for i in 0..n {
                let t = unsafe { p.add(0x100 + i * 80) };
                out.threads.push(Thread { tid: rd(t, 48) as u32, cpu: (rd(t, 0) + rd(t, 8)) as i64, switches: rd32(t, 64) });
            }
            break;
        }
        if next == 0 {
            break;
        }
        p = unsafe { p.add(next as usize) };
    }
    out
}

/// Thread name (SetThreadDescription) or the module its start routine is in.
pub fn thread_label(tid: u32) -> String {
    unsafe {
        let Ok(h) = OpenThread(THREAD_QUERY_INFORMATION | THREAD_QUERY_LIMITED_INFORMATION, false, tid) else { return "?".into() };
        let mut label = String::new();
        if let Ok(d) = GetThreadDescription(h) {
            if !d.is_null() {
                label = d.to_string().unwrap_or_default();
                let _ = windows::Win32::Foundation::LocalFree(windows::Win32::Foundation::HLOCAL(d.0 as *mut c_void));
            }
        }
        if label.is_empty() {
            if let Some(qit) = ntdll::<NtQit>(s!("NtQueryInformationThread")) {
                let mut start: usize = 0;
                // ThreadQuerySetWin32StartAddress = 9
                if qit(h.0 as isize, 9, &mut start as *mut usize as *mut c_void, 8, std::ptr::null_mut()) == 0 && start != 0 {
                    let mut m = HMODULE::default();
                    let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
                    if GetModuleHandleExW(flags, PCWSTR(start as *const u16), &mut m).is_ok() {
                        let mut name = [0u16; 260];
                        let n = GetModuleFileNameW(m, &mut name) as usize;
                        let full = String::from_utf16_lossy(&name[..n]);
                        label = format!("[{}+{:x}]", full.rsplit('\\').next().unwrap_or(""), start - m.0 as usize);
                    } else {
                        label = format!("[{start:x}]");
                    }
                }
            }
        }
        let _ = CloseHandle(h);
        label
    }
}

/// One line: CPU and context switches between two snapshots, and memory now.
pub fn line(a: &Snap, b: &Snap) -> String {
    let secs = ((b.at - a.at) as f64 / 1e7).max(1e-3);
    let prev: HashMap<u32, &Thread> = a.threads.iter().map(|t| (t.tid, t)).collect();
    let cs: u64 = b.threads.iter().map(|t| t.switches.wrapping_sub(prev.get(&t.tid).map(|p| p.switches).unwrap_or(0)) as u64).sum();
    format!(
        "perf: cpu {:.1} ms/s ({:.2} % of a core)  private {:.1} MB  working set {:.1} MB  threads {}  handles {}  switches {:.0}/s",
        (b.cpu - a.cpu) as f64 / 1e4 / secs,
        (b.cpu - a.cpu) as f64 / 1e5 / secs,
        b.private as f64 / 1048576.0,
        b.working_set as f64 / 1048576.0,
        b.threads.len(),
        b.handles,
        cs as f64 / secs
    )
}

/// Per-thread CPU and context switches between two snapshots, busiest first.
pub fn threads(a: &Snap, b: &Snap) -> String {
    let secs = ((b.at - a.at) as f64 / 1e7).max(1e-3);
    let prev: HashMap<u32, &Thread> = a.threads.iter().map(|t| (t.tid, t)).collect();
    let mut rows: Vec<(f64, f64, u32, String)> = b
        .threads
        .iter()
        .map(|t| {
            let p = prev.get(&t.tid);
            let cpu = (t.cpu - p.map(|p| p.cpu).unwrap_or(0)) as f64 / 1e4 / secs;
            let cs = t.switches.wrapping_sub(p.map(|p| p.switches).unwrap_or(0)) as f64 / secs;
            (cpu, cs, t.tid, thread_label(t.tid))
        })
        .collect();
    rows.sort_by(|x, y| y.0.partial_cmp(&x.0).unwrap().then(y.1.partial_cmp(&x.1).unwrap()));
    let mut s = format!("perf threads over {secs:.0} s (cpu ms/s, switches/s):\n");
    for (cpu, cs, tid, label) in rows {
        s += &format!("  {tid:>6}  {cpu:7.2}  {cs:7.1}  {label}\n");
    }
    s
}
