//! A Station's Skills, fetched from floor-services and unpacked before the runner has a
//! Work Item: this needs only the Station and its Revision, so it can run while a snapshot
//! of the runner is made and is then shared by every runner made from it.

pub mod archive;

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::floor::{Setup, StationServices};

/// The Skills unpacked for the Station, each in `<dir>/<name>`, and its `load_on_start`.
#[derive(Debug, Clone)]
pub struct Installed {
    pub dir: PathBuf,
    pub names: Vec<String>,
    pub load_on_start: Vec<String>,
}

fn is_key(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Fetches, checks and unpacks every Skill of the Station into `dir`, which it empties
/// first. A Skill that fails any check stops it with the reason.
pub async fn prepare(station: &StationServices, dir: &Path) -> Result<Installed, String> {
    let setup: Setup = station.setup().await?;
    tracing::info!(
        station = %setup.station_id,
        floor_revision = %setup.floor_revision_id,
        skills = setup.skills.len(),
        load_on_start = ?setup.load_on_start,
        "preparing the Station's Skills"
    );
    // The file work runs off the runtime's threads, so the heartbeat goes on meanwhile, even
    // on one CPU.
    let d = dir.to_owned();
    blocking(move || {
        if d.exists() {
            std::fs::remove_dir_all(&d)
                .map_err(|e| format!("cannot empty the Skills folder {}: {e}", d.display()))?;
        }
        std::fs::create_dir_all(&d)
            .map_err(|e| format!("cannot make the Skills folder {}: {e}", d.display()))
    })
    .await?;
    let mut names = Vec::with_capacity(setup.skills.len());
    for skill in &setup.skills {
        let name = &skill.name;
        if !is_key(name) || names.contains(name) {
            return Err(format!(
                "floor-services names a Skill {name:?}, which is not a Skill name or is named twice"
            ));
        }
        let bytes = station.archive(name, skill.size).await?;
        let (name_, sha256, d) = (name.clone(), skill.sha256.clone(), dir.to_owned());
        let summary = blocking(move || {
            let name = name_;
            let got = hex(&Sha256::digest(&bytes));
            if !got.eq_ignore_ascii_case(&sha256) {
                return Err(format!(
                    "the archive of the Skill {name} hashes to {got}, not to its sha256 {sha256}"
                ));
            }
            let staging = d.join(format!(".unpacking-{name}"));
            let summary = archive::unpack(&bytes, &staging)
                .map_err(|r| format!("the archive of the Skill {name} is refused: {}", r.detail))?;
            std::fs::rename(&staging, d.join(&name))
                .map_err(|e| format!("cannot install the Skill {name}: {e}"))?;
            Ok(summary)
        })
        .await?;
        tracing::info!(skill = %name, sha256 = %skill.sha256, entries = summary.entries, unpacked_bytes = summary.unpacked_bytes, "installed a Skill");
        names.push(name.clone());
    }
    Ok(Installed {
        dir: dir.to_owned(),
        names,
        load_on_start: setup.load_on_start,
    })
}

/// Runs `f` on the blocking pool.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| format!("preparing the Skills failed: {e}"))?
}

/// The names of `load_on_start` the Station has, in order; each other one is skipped with
/// a warning.
pub fn to_load(load_on_start: &[String], has: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for name in load_on_start {
        if has.contains(name) {
            out.push(name.clone());
        } else {
            tracing::warn!(skill = %name, "load_on_start names a skill the Station does not have; skipped");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_keys() {
        for ok in ["a", "deploy", "code-review", "x9"] {
            assert!(is_key(ok), "{ok}");
        }
        for bad in ["", "A", "9a", "-a", "a/b", "..", "a b", &"a".repeat(65)] {
            assert!(!is_key(bad), "{bad}");
        }
    }

    #[test]
    fn loads_only_what_the_station_has_in_the_listed_order() {
        let has = vec!["review".to_owned(), "deploy".to_owned()];
        let want = vec!["deploy".to_owned(), "loop".to_owned(), "review".to_owned()];
        assert_eq!(to_load(&want, &has), vec!["deploy", "review"]);
        assert!(to_load(&want, &[]).is_empty());
    }
}
