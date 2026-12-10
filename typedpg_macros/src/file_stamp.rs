//! What tells, without reading a file, that it did not change since it was
//! last read: the macros keep what they derive from the crate's files (its
//! config, its migrations' hash) across expansions, and a long-lived macro
//! server (an editor's) sees those files change between them.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A file's path, length and modification time.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Stamp {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    pub fn of(path: &Path) -> Result<Stamp, std::io::Error> {
        let meta = std::fs::metadata(path)?;
        Ok(Stamp {
            path: path.to_path_buf(),
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

/// How old a modification time must be for what was read from the file to
/// be kept. A file modified this shortly before it was read may be written
/// again within the same timestamp tick (a second on some file systems, two
/// on FAT), leaving its length and modification time unchanged over new
/// content (git's "racy" index entries, for the same reason).
const RACY_WINDOW: Duration = Duration::from_secs(3);

/// Whether what was read from the files of `stamps`, from `read_at` on, may
/// be kept for as long as their stamps do not change.
pub fn settled(stamps: &[Stamp], read_at: SystemTime) -> bool {
    stamps.iter().all(|s| {
        s.modified.is_some_and(|m| {
            read_at
                .duration_since(m)
                .is_ok_and(|age| age >= RACY_WINDOW)
        })
    })
}

#[cfg(test)]
pub mod test_support {
    use std::path::Path;
    use std::time::SystemTime;

    /// Writes `content` to `path` with the modification time `modified`.
    pub fn write_at(path: &Path, content: &str, modified: SystemTime) {
        std::fs::write(path, content).unwrap();
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(modified).unwrap();
    }
}
