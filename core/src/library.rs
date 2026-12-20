//! The recordings library on disk: one folder per match (match.mp4, match.json, clips/), the
//! storage quota, favourites and the "Recently deleted" bin.
//!
//! Rules (as Outplayed): only non-favourite full matches count toward the quota; clips and
//! favourites are protected; when over quota the oldest matches move to Recently deleted, which is
//! emptied after `keep_days` calendar days. Moving is a rename on the same drive.

use crate::session::{read_match, write_match, MatchInfo};
use anyhow::{bail, Context, Result};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DELETED_DIR: &str = "_Recently deleted";
const DELETED_INFO: &str = "deleted.json";
pub const GIB: u64 = 1 << 30;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StorageConfig {
    /// Space full matches may use before the oldest are moved to Recently deleted.
    pub quota_bytes: u64,
    /// Calendar days a deleted match is kept before it is removed for good.
    pub keep_days: u32,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self { quota_bytes: 20 * GIB, keep_days: 3 }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Clip {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    /// Just saved with the key presses drawn in (not known for clips found on disk).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub keys: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Entry {
    pub folder: PathBuf,
    pub info: MatchInfo,
    /// Size of the full match video.
    pub video_bytes: u64,
    pub clips: Vec<Clip>,
    /// True when ArenaSweats' overlay was recorded with this match (overlay.jsonl).
    pub overlay: bool,
    /// True when key presses were recorded with this match (keys.jsonl).
    pub keys: bool,
    /// Unix seconds when it was moved to Recently deleted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<u64>,
    /// Unix seconds when a deleted entry will be removed for good.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct DeletedInfo {
    deleted_at: u64,
    reason: String,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// End of the last kept calendar day (UTC), like Outplayed.
fn expiry(deleted_at: u64, keep_days: u32) -> u64 {
    (deleted_at / 86_400 + keep_days as u64 + 1) * 86_400 - 1
}

fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn load(folder: &Path) -> Option<Entry> {
    let info = read_match(folder).ok()?;
    let video_bytes = file_len(&folder.join(&info.video));
    let mut clips = Vec::new();
    if let Ok(rd) = std::fs::read_dir(folder.join("clips")) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x.eq_ignore_ascii_case("mp4")).unwrap_or(false) {
                let name = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                clips.push(Clip { keys: false, name, size_bytes: file_len(&p), path: p });
            }
        }
    }
    clips.sort_by(|a, b| a.name.cmp(&b.name));
    let overlay = folder.join(crate::overlay::LOG_FILE).exists();
    let keys = folder.join(crate::keys::FILE).exists();
    Some(Entry { folder: folder.to_path_buf(), info, video_bytes, clips, overlay, keys, deleted_at: None, expires_at: None })
}

/// Matches in the library, newest first.
pub fn list(root: &Path) -> Vec<Entry> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('_') || name.starts_with('.') || !e.path().is_dir() {
                continue;
            }
            if let Some(en) = load(&e.path()) {
                out.push(en);
            }
        }
    }
    // Folder names start with the local start time, so they sort by age.
    out.sort_by(|a, b| b.folder.file_name().cmp(&a.folder.file_name()));
    out
}

/// Matches in Recently deleted, most recently deleted first.
pub fn list_deleted(root: &Path, cfg: &StorageConfig) -> Vec<Entry> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root.join(DELETED_DIR)) {
        for e in rd.flatten() {
            if let Some(mut en) = load(&e.path()) {
                let at = std::fs::read(e.path().join(DELETED_INFO)).ok().and_then(|d| serde_json::from_slice::<DeletedInfo>(&d).ok()).map(|d| d.deleted_at).unwrap_or_else(now);
                en.deleted_at = Some(at);
                en.expires_at = Some(expiry(at, cfg.keep_days));
                out.push(en);
            }
        }
    }
    out.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at));
    out
}

/// Bytes counted toward the quota: full videos of matches that are not favourites.
pub fn quota_usage(entries: &[Entry]) -> u64 {
    entries.iter().filter(|e| !e.info.favorite).map(|e| e.video_bytes).sum()
}

fn unique(dir: &Path, name: &str) -> PathBuf {
    let mut p = dir.join(name);
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{name} ({n})"));
        n += 1;
    }
    p
}

/// Moves a match to Recently deleted.
pub fn delete(root: &Path, folder: &Path, reason: &str) -> Result<PathBuf> {
    let bin = root.join(DELETED_DIR);
    std::fs::create_dir_all(&bin)?;
    let name = folder.file_name().context("bad folder")?.to_string_lossy().into_owned();
    let dst = unique(&bin, &name);
    std::fs::rename(folder, &dst).with_context(|| format!("move {} to Recently deleted", folder.display()))?;
    std::fs::write(dst.join(DELETED_INFO), serde_json::to_vec(&DeletedInfo { deleted_at: now(), reason: reason.into() })?)?;
    Ok(dst)
}

/// Brings a match back from Recently deleted.
pub fn restore(root: &Path, deleted_folder: &Path) -> Result<PathBuf> {
    let name = deleted_folder.file_name().context("bad folder")?.to_string_lossy().into_owned();
    let dst = unique(root, &name);
    std::fs::rename(deleted_folder, &dst)?;
    let _ = std::fs::remove_file(dst.join(DELETED_INFO));
    Ok(dst)
}

/// Removes a match from Recently deleted for good.
pub fn delete_forever(root: &Path, deleted_folder: &Path) -> Result<()> {
    if deleted_folder.parent() != Some(root.join(DELETED_DIR).as_path()) {
        bail!("only items in Recently deleted can be removed for good");
    }
    std::fs::remove_dir_all(deleted_folder)?;
    Ok(())
}

pub fn set_favorite(folder: &Path, favorite: bool) -> Result<()> {
    let mut info = read_match(folder)?;
    info.favorite = favorite;
    write_match(folder, &info)
}

/// What a cleanup did.
#[derive(Debug, Default, Serialize)]
pub struct Cleanup {
    pub moved_to_bin: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub usage_bytes: u64,
}

/// Empties expired items from Recently deleted, then moves the oldest non-favourite matches there
/// until the library is within its quota. `keep` (the match being recorded) is never touched.
pub fn cleanup(root: &Path, cfg: &StorageConfig, keep: Option<&Path>) -> Cleanup {
    let mut c = Cleanup::default();
    let t = now();
    for e in list_deleted(root, cfg) {
        if e.expires_at.map(|x| t > x).unwrap_or(false) {
            match std::fs::remove_dir_all(&e.folder) {
                Ok(()) => c.removed.push(e.folder),
                Err(err) => warn!("remove {}: {err}", e.folder.display()),
            }
        }
    }
    let mut entries = list(root);
    let mut usage = quota_usage(&entries);
    // Oldest first.
    entries.reverse();
    for e in entries {
        if usage <= cfg.quota_bytes {
            break;
        }
        if e.info.favorite || Some(e.folder.as_path()) == keep {
            continue;
        }
        match delete(root, &e.folder, "storage limit") {
            Ok(p) => {
                usage -= e.video_bytes;
                info!("storage limit: moved {} to Recently deleted", e.folder.display());
                c.moved_to_bin.push(p);
            }
            Err(err) => warn!("{err:#}"),
        }
    }
    c.usage_bytes = usage;
    c
}

/// Saves `from..to` seconds of a match as a clip in its clips folder: copied as it is, or with the
/// key presses drawn in, which encodes it again (a plain clip if this PC can't do that).
pub fn make_clip(folder: &Path, from: f64, to: f64, name: &str, keys: Option<&crate::clip::KeyArt>) -> Result<Clip> {
    let info = read_match(folder)?;
    let dir = folder.join("clips");
    std::fs::create_dir_all(&dir)?;
    let base: String = name.chars().filter(|c| !r#"<>:"/\|?*"#.contains(*c) && !c.is_control()).collect::<String>().trim().to_string();
    let base = if base.is_empty() { format!("Clip {:.0}s", from) } else { base };
    let mut path = dir.join(format!("{base}.mp4"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{base} ({n}).mp4"));
        n += 1;
    }
    let src = folder.join(&info.video);
    let with_keys = keys.is_some_and(|k| match crate::clip::cut_with_keys(&src, &path, from, to, k) {
        Ok(_) => true,
        Err(e) => {
            warn!("clip with key presses: {e:#}");
            false
        }
    });
    if !with_keys {
        crate::mp4::cut(&src, &path, from, to)?;
    }
    Ok(Clip { keys: with_keys, name: path.file_stem().unwrap().to_string_lossy().into_owned(), size_bytes: file_len(&path), path })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_is_end_of_last_day() {
        // Deleted 2026-12-09 15:00 UTC, kept 3 days: removed after 2026-12-12 23:59:59 UTC.
        let deleted = 1_796_828_400; // 2026-12-09 15:00:00 UTC
        assert_eq!(expiry(deleted, 3), 1_797_119_999);
    }

    #[test]
    fn quota_moves_oldest_unprotected() {
        let root = std::env::temp_dir().join(format!("nr-lib-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mk = |name: &str, bytes: usize, fav: bool| {
            let f = root.join(name);
            std::fs::create_dir_all(&f).unwrap();
            std::fs::write(f.join("match.mp4"), vec![0u8; bytes]).unwrap();
            let info = MatchInfo { video: "match.mp4".into(), favorite: fav, ..Default::default() };
            write_match(&f, &info).unwrap();
        };
        mk("2026-12-01 10-00-00 Arena A", 400, false);
        mk("2026-12-02 10-00-00 Arena B", 400, true);
        mk("2026-12-03 10-00-00 Arena C", 400, false);
        mk("2026-12-04 10-00-00 Arena D", 400, false);
        let cfg = StorageConfig { quota_bytes: 900, keep_days: 3 };
        let c = cleanup(&root, &cfg, None);
        let left: Vec<String> = list(&root).iter().map(|e| e.folder.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(c.moved_to_bin.len(), 1);
        assert_eq!(left, vec!["2026-12-04 10-00-00 Arena D", "2026-12-03 10-00-00 Arena C", "2026-12-02 10-00-00 Arena B"]);
        assert_eq!(c.usage_bytes, 800);
        let bin = list_deleted(&root, &cfg);
        assert_eq!(bin.len(), 1);
        restore(&root, &bin[0].folder).unwrap();
        assert_eq!(list(&root).len(), 4);
        let _ = std::fs::remove_dir_all(&root);
    }
}
