//! Is there a newer newrecord? Asks GitHub which release is the latest, and sends nothing but the
//! question. Certificates are checked as for any website.

use anyhow::{anyhow, Result};

/// The latest release's installer.
pub const DOWNLOAD: &str = "https://github.com/BelugaWhale/newrecord/releases/latest/download/newrecord-setup.exe";

/// "0.1.5" or "v0.1.5" as numbers; anything else is not a version.
fn parts(v: &str) -> Option<[u32; 3]> {
    let mut n = v.trim().trim_start_matches('v').split('.').map(|x| x.parse().ok());
    let v = [n.next()??, n.next()??, n.next()??];
    n.next().is_none().then_some(v)
}

/// The latest release's version when it is newer than `mine`.
pub fn newer_than(mine: &str) -> Result<Option<String>> {
    let v = crate::live::LocalApi::github()?.get("repos/BelugaWhale/newrecord/releases/latest")?;
    let tag = v["tag_name"].as_str().ok_or_else(|| anyhow!("no version in the answer"))?;
    Ok(newer(tag, mine))
}

fn newer(tag: &str, mine: &str) -> Option<String> {
    let (theirs, mine) = (parts(tag)?, parts(mine)?);
    (theirs > mine).then(|| theirs.map(|n| n.to_string()).join("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_numbers() {
        assert_eq!(newer("v0.1.10", "0.1.9").as_deref(), Some("0.1.10"));
        assert_eq!(newer("v1.0.0", "0.9.9").as_deref(), Some("1.0.0"));
        assert_eq!((newer("v0.1.5", "0.1.5"), newer("v0.1.4", "0.1.5")), (None, None));
        assert_eq!((newer("nightly", "0.1.5"), newer("v0.2", "0.1.5"), newer("v0.2.0<b>", "0.1.5")), (None, None, None));
    }
}
