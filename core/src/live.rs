//! League's Live Client Data API (https://127.0.0.1:2999/liveclientdata/...), served by the game
//! itself for local tools. Read-only HTTP; the certificate is Riot's self-signed local one, so
//! certificate checks are relaxed for 127.0.0.1 only.

use crate::util::{now_hns, wide};
use anyhow::{anyhow, Result};
use serde_json::Value;
use std::ffi::c_void;
use windows::core::PCWSTR;
use windows::Win32::Networking::WinHttp::*;

const LOCAL: &str = "127.0.0.1";

pub struct LocalApi {
    session: *mut c_void,
    connect: *mut c_void,
    secure: bool,
    /// Riot's self-signed local certificate is accepted (127.0.0.1 only).
    own_cert: bool,
    prefix: &'static str,
    /// Extra request header (the League client's Basic auth), without a trailing NUL.
    header: Option<Vec<u16>>,
}

unsafe impl Send for LocalApi {}

impl LocalApi {
    pub fn new() -> Result<Self> {
        Self::open(LOCAL, 2999, true, "/liveclientdata/")
    }

    /// Plain HTTP to another local tool on 127.0.0.1 (e.g. ArenaSweats Desktop's overlay server).
    pub fn local_http(port: u16) -> Result<Self> {
        Self::open(LOCAL, port, false, "/")
    }

    /// HTTPS to the League client's local API (LCU) on 127.0.0.1:<port>, with its lockfile password.
    pub fn league_client(port: u16, password: &str) -> Result<Self> {
        let mut api = Self::open(LOCAL, port, true, "/")?;
        let auth = format!("Authorization: Basic {}", crate::util::base64(format!("riot:{password}").as_bytes()));
        api.header = Some(auth.encode_utf16().collect());
        unsafe {
            let _ = WinHttpSetTimeouts(api.session, 2000, 2000, 2000, 10000);
        }
        Ok(api)
    }

    /// GitHub's public API, for the update check: a website like any other, its certificate checked.
    pub(crate) fn github() -> Result<Self> {
        let mut api = Self::open("api.github.com", 443, true, "/")?;
        api.header = Some("Accept: application/vnd.github+json".encode_utf16().collect());
        unsafe {
            let _ = WinHttpSetTimeouts(api.session, 5000, 5000, 5000, 10000);
        }
        Ok(api)
    }

    fn open(host: &str, port: u16, secure: bool, prefix: &'static str) -> Result<Self> {
        unsafe {
            let agent = wide("newrecord");
            let session = WinHttpOpen(PCWSTR(agent.as_ptr()), if host == LOCAL { WINHTTP_ACCESS_TYPE_NO_PROXY } else { WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY }, PCWSTR::null(), PCWSTR::null(), 0);
            if session.is_null() {
                return Err(anyhow!("WinHttpOpen failed"));
            }
            let _ = WinHttpSetTimeouts(session, 1000, 1000, 1000, 2000);
            let name = wide(host);
            let connect = WinHttpConnect(session, PCWSTR(name.as_ptr()), port, 0);
            if connect.is_null() {
                let _ = WinHttpCloseHandle(session);
                return Err(anyhow!("WinHttpConnect failed"));
            }
            Ok(Self { session, connect, secure, own_cert: secure && host == LOCAL, prefix, header: None })
        }
    }

    /// GET /liveclientdata/<path>; returns parsed JSON or an error (not in game, loading, ...).
    pub fn get(&self, path: &str) -> Result<Value> {
        let body = self.get_raw(path)?;
        let v: Value = serde_json::from_slice(&body)?;
        if v.get("errorCode").is_some() || v.get("httpStatus").is_some() {
            return Err(anyhow!("api: {}", v));
        }
        Ok(v)
    }

    /// GET `<prefix><path>`; the body as bytes (HTTP status not checked beyond the transfer).
    pub fn get_raw(&self, path: &str) -> Result<Vec<u8>> {
        unsafe {
            let verb = wide("GET");
            let obj = wide(&format!("{}{path}", self.prefix));
            let req = WinHttpOpenRequest(self.connect, PCWSTR(verb.as_ptr()), PCWSTR(obj.as_ptr()), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), if self.secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) });
            if req.is_null() {
                return Err(anyhow!("open request failed"));
            }
            let flags: u32 = SECURITY_FLAG_IGNORE_UNKNOWN_CA | SECURITY_FLAG_IGNORE_CERT_CN_INVALID | SECURITY_FLAG_IGNORE_CERT_DATE_INVALID | SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;
            let r = (|| -> Result<Vec<u8>> {
                if self.own_cert {
                    WinHttpSetOption(Some(req), WINHTTP_OPTION_SECURITY_FLAGS, Some(&flags.to_le_bytes()))?;
                }
                if let Some(h) = &self.header {
                    WinHttpAddRequestHeaders(req, h, WINHTTP_ADDREQ_FLAG_ADD)?;
                }
                WinHttpSendRequest(req, None, None, 0, 0, 0)?;
                WinHttpReceiveResponse(req, std::ptr::null_mut())?;
                let mut status = 0u32;
                let mut len = 4u32;
                let _ = WinHttpQueryHeaders(req, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(), Some(&mut status as *mut u32 as *mut c_void), &mut len, std::ptr::null_mut());
                if (!self.secure || self.header.is_some()) && status != 200 {
                    return Err(anyhow!("HTTP {status}"));
                }
                let mut out = Vec::new();
                loop {
                    let mut avail = 0u32;
                    WinHttpQueryDataAvailable(req, &mut avail)?;
                    if avail == 0 {
                        break;
                    }
                    let start = out.len();
                    out.resize(start + avail as usize, 0);
                    let mut read = 0u32;
                    WinHttpReadData(req, out[start..].as_mut_ptr() as *mut c_void, avail, &mut read)?;
                    out.truncate(start + read as usize);
                    if out.len() > 16 << 20 {
                        break;
                    }
                }
                Ok(out)
            })();
            let _ = WinHttpCloseHandle(req);
            r
        }
    }

    /// Game time (seconds) and the QPC midpoint of the request (100 ns units), plus the round trip.
    pub fn game_clock(&self) -> Result<(f64, i64, i64, String)> {
        let t1 = now_hns();
        let v = self.get("gamestats")?;
        let t2 = now_hns();
        let gt = v["gameTime"].as_f64().ok_or_else(|| anyhow!("no gameTime"))?;
        let mode = v["gameMode"].as_str().unwrap_or("").to_string();
        Ok((gt, (t1 + t2) / 2, t2 - t1, mode))
    }
}

impl Drop for LocalApi {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.connect);
            let _ = WinHttpCloseHandle(self.session);
        }
    }
}

/// Maps game time to the QPC clock, using the request with the smallest round trip.
#[derive(Clone, Copy, Debug, Default)]
pub struct GameClock {
    /// QPC (100 ns) at game time 0.
    pub offset_hns: i64,
    pub rtt_hns: i64,
    pub valid: bool,
}

impl GameClock {
    pub fn update(&mut self, game_time: f64, mid_hns: i64, rtt: i64) {
        let offset = mid_hns - (game_time * 1e7) as i64;
        let jumped = (offset - self.offset_hns).abs() > 5_000_000; // > 0.5 s: pause or resync
        if !self.valid || jumped || rtt <= self.rtt_hns {
            self.offset_hns = offset;
            self.rtt_hns = rtt;
            self.valid = true;
        } else {
            // Let an old best sample age out slowly.
            self.rtt_hns += 1000;
        }
    }

    pub fn to_hns(&self, game_time: f64) -> i64 {
        self.offset_hns + (game_time * 1e7) as i64
    }
}
