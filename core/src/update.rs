//! Updates: asks GitHub which release is the latest (sending nothing but the question) and downloads
//! its installer. Certificates are checked as for any website, and the file against the SHA-256
//! GitHub lists for it.

use crate::live::LocalApi;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::path::PathBuf;

/// The latest release's installer, for the browser.
pub const DOWNLOAD: &str = "https://github.com/BelugaWhale/newrecord/releases/latest/download/newrecord-setup.exe";
const INSTALLER: &str = "newrecord-setup.exe";

/// How the downloaded installer runs: a progress bar and no questions, over the version there is, then
/// newrecord opens again.
pub const INSTALL: [&str; 3] = ["/P", "/R", "/UPDATE"];

/// A release newer than this app.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    /// Its installer's SHA-256, lowercase hex.
    sha256: String,
}

/// "0.1.5" or "v0.1.5" as numbers; anything else is not a version.
fn parts(v: &str) -> Option<[u32; 3]> {
    let mut n = v.trim().trim_start_matches('v').split('.').map(|x| x.parse().ok());
    let v = [n.next()??, n.next()??, n.next()??];
    n.next().is_none().then_some(v)
}

/// The latest release when it is newer than `mine`.
pub fn newer_than(mine: &str) -> Result<Option<Release>> {
    release(&LocalApi::website("api.github.com")?.get("repos/BelugaWhale/newrecord/releases/latest")?, mine)
}

fn release(v: &Value, mine: &str) -> Result<Option<Release>> {
    let tag = v["tag_name"].as_str().ok_or_else(|| anyhow!("no version in the answer"))?;
    let Some(version) = newer(tag, mine) else { return Ok(None) };
    let file = v["assets"].as_array().and_then(|a| a.iter().find(|f| f["name"] == INSTALLER)).ok_or_else(|| anyhow!("{version} has no installer"))?;
    let sha256 = file["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).unwrap_or_default().to_lowercase();
    Ok(Some(Release { version, sha256 }))
}

/// Downloads the release's installer and checks it. Returns the file, ready to run.
pub fn download(r: &Release) -> Result<PathBuf> {
    if r.sha256.len() != 64 {
        bail!("GitHub lists no checksum for it");
    }
    let data = LocalApi::website("github.com")?.get_raw(&format!("BelugaWhale/newrecord/releases/download/v{}/{INSTALLER}", r.version)).context("download")?;
    if sha256(&data)? != r.sha256 {
        bail!("the download is damaged");
    }
    let dir = std::env::temp_dir().join("newrecord-update");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(format!("newrecord-{}-setup.exe", r.version));
    std::fs::write(&file, &data).context("save the installer")?;
    Ok(file)
}

fn sha256(data: &[u8]) -> Result<String> {
    use windows::Win32::Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE};
    let mut h = [0u8; 32];
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut h).ok()? };
    Ok(h.iter().map(|b| format!("{b:02x}")).collect())
}

fn newer(tag: &str, mine: &str) -> Option<String> {
    let (theirs, mine) = (parts(tag)?, parts(mine)?);
    (theirs > mine).then(|| theirs.map(|n| n.to_string()).join("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_release_and_its_checksum_are_read() {
        let v = serde_json::json!({"tag_name": "v0.1.6", "assets": [{"name": "notes.txt", "digest": "sha256:00"}, {"name": "newrecord-setup.exe", "digest": "sha256:ABCD"}]});
        assert_eq!(release(&v, "0.1.5").unwrap(), Some(Release { version: "0.1.6".into(), sha256: "abcd".into() }));
        assert_eq!(release(&v, "0.1.6").unwrap(), None);
        assert!(release(&serde_json::json!({"tag_name": "v0.1.6", "assets": []}), "0.1.5").is_err());
        assert!(download(&Release { version: "0.1.6".into(), sha256: "abcd".into() }).is_err(), "never without a whole checksum");
        assert_eq!(sha256(b"abc").unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert_eq!(newer("v0.1.10", "0.1.9").as_deref(), Some("0.1.10"));
        assert_eq!(newer("v1.0.0", "0.9.9").as_deref(), Some("1.0.0"));
        assert_eq!((newer("v0.1.5", "0.1.5"), newer("v0.1.4", "0.1.5")), (None, None));
        assert_eq!((newer("nightly", "0.1.5"), newer("v0.2", "0.1.5"), newer("v0.2.0<b>", "0.1.5")), (None, None, None));
    }
}
