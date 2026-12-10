//! What tells, without reading a file, that it did not change since it was
//! last read: the macros keep what they derive from the crate's files (its
//! config, its migrations' hash) across expansions, and a long-lived macro
//! server (an editor's) sees those files change between them.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A file's path, length and modification time, and on Unix its inode and
/// status change time.
///
/// The modification time can be set back (`cp -p`, `rsync -t`, `tar -x`, a
/// `mv` over the file of one with the same length and time): the change time
/// cannot, and every write, `chmod`, rename or replacement sets it to the
/// current time; a file moved over another one also changes the inode.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Stamp {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    inode: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
}

impl Stamp {
    pub fn of(path: &Path) -> Result<Stamp, std::io::Error> {
        let meta = std::fs::metadata(path)?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Stamp {
            path: path.to_path_buf(),
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            inode: (meta.dev(), meta.ino()),
            #[cfg(unix)]
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    /// The latest of the file's modification and status change times: what
    /// the racy check compares with the time it was read. `None` when the
    /// platform reports no modification time.
    fn last_change(&self) -> Option<SystemTime> {
        #[cfg(unix)]
        {
            let (secs, nanos) = self.changed;
            let changed = u64::try_from(secs).ok().map(|s| {
                SystemTime::UNIX_EPOCH
                    + Duration::from_secs(s)
                    + Duration::from_nanos(u64::try_from(nanos).unwrap_or(0))
            });
            self.modified.map(|m| changed.map_or(m, |c| m.max(c)))
        }
        #[cfg(not(unix))]
        {
            self.modified
        }
    }
}

/// How old a file's last change must be for what was read from it to be
/// kept. A file changed this shortly before it was read may be written again
/// within the same timestamp tick (a second on some file systems, two on
/// FAT), leaving its stamp unchanged over new content (git's "racy" index
/// entries, for the same reason).
pub const RACY_WINDOW: Duration = Duration::from_secs(3);

/// Whether what was read from the files of `stamps`, from `read_at` on, may
/// be kept for as long as their stamps do not change: each file's last change
/// is at least [`RACY_WINDOW`] older than `read_at`. A file with no
/// modification time, or one in the future (a clock that went back, a file
/// from another machine), is never trusted.
pub fn settled(stamps: &[Stamp], read_at: SystemTime) -> bool {
    stamps.iter().all(|s| {
        s.last_change().is_some_and(|changed| {
            read_at
                .duration_since(changed)
                .is_ok_and(|age| age >= RACY_WINDOW)
        })
    })
}

/// Values derived from files, each under a key (the directories, the
/// manifest's path) with the stamps of the files it was read from; at most
/// `capacity`, the least recently used going first.
pub struct StampedCache<K, V> {
    entries: Vec<(K, Vec<Stamp>, V)>,
    capacity: usize,
}

impl<K: PartialEq, V: Clone> StampedCache<K, V> {
    pub const fn new(capacity: usize) -> Self {
        StampedCache {
            entries: Vec::new(),
            capacity,
        }
    }

    /// The value kept under `key`, if its files' stamps are still `stamps`.
    pub fn get(&mut self, key: &K, stamps: &[Stamp]) -> Option<V> {
        let i = self
            .entries
            .iter()
            .position(|(k, s, _)| k == key && s == stamps)?;
        let entry = self.entries.remove(i);
        let value = entry.2.clone();
        self.entries.push(entry);
        Some(value)
    }

    /// Keeps `value`, read from the files of `stamps` from `read_at` on,
    /// under `key` — unless they are not [`settled`]; either way, what was
    /// kept under `key` before is dropped.
    pub fn insert(&mut self, key: K, stamps: Vec<Stamp>, value: V, read_at: SystemTime) {
        self.entries.retain(|(k, _, _)| *k != key);
        if !settled(&stamps, read_at) {
            return;
        }
        if self.entries.len() >= self.capacity {
            self.entries.remove(0);
        }
        self.entries.push((key, stamps, value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(modified: Option<SystemTime>) -> Stamp {
        Stamp {
            path: PathBuf::from("0001_a.sql"),
            len: 1,
            modified,
            #[cfg(unix)]
            inode: (1, 1),
            // Before any modification time the tests use.
            #[cfg(unix)]
            changed: (0, 0),
        }
    }

    #[test]
    fn a_change_is_settled_from_the_racy_window_on() {
        let changed = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let stamps = [stamp(Some(changed))];
        assert!(!settled(&stamps, changed));
        assert!(!settled(
            &stamps,
            changed + RACY_WINDOW - Duration::from_nanos(1)
        ));
        assert!(settled(&stamps, changed + RACY_WINDOW));
        assert!(settled(&stamps, changed + Duration::from_secs(3600)));
    }

    #[test]
    fn a_change_in_the_future_is_not_settled() {
        let read_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let stamps = [stamp(Some(read_at + Duration::from_secs(3600)))];
        assert!(!settled(&stamps, read_at));
    }

    #[test]
    fn a_file_without_a_modification_time_is_not_settled() {
        let read_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(!settled(&[stamp(None)], read_at));
    }

    #[test]
    fn every_file_must_be_settled() {
        let read_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let old = stamp(Some(read_at - Duration::from_secs(3600)));
        let recent = stamp(Some(read_at - Duration::from_secs(1)));
        assert!(settled(std::slice::from_ref(&old), read_at));
        assert!(!settled(&[old, recent], read_at));
        assert!(settled(&[], read_at));
    }

    /// The status change time counts as a change: a file whose modification
    /// time was set back (`cp -p`) is as recent as when it was copied.
    #[cfg(unix)]
    #[test]
    fn the_status_change_time_counts_as_a_change() {
        let read_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut s = stamp(Some(read_at - Duration::from_secs(3600)));
        s.changed = (1_000_000 - 1, 0);
        assert!(!settled(&[s], read_at));
    }

    #[test]
    fn the_cache_keeps_a_value_per_key_up_to_its_capacity() {
        let read_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let old = vec![stamp(Some(read_at - Duration::from_secs(3600)))];
        let mut cache = StampedCache::new(2);
        cache.insert("a", old.clone(), 1, read_at);
        cache.insert("b", old.clone(), 2, read_at);
        assert_eq!(cache.get(&"a", &old), Some(1));
        assert_eq!(cache.get(&"b", &old), Some(2));
        // `a` is now the least recently used.
        cache.insert("c", old.clone(), 3, read_at);
        assert_eq!(cache.get(&"a", &old), None);
        assert_eq!(cache.get(&"b", &old), Some(2));
        assert_eq!(cache.get(&"c", &old), Some(3));

        // Other stamps: not answered.
        let other = vec![stamp(Some(read_at - Duration::from_secs(60)))];
        assert_eq!(cache.get(&"b", &other), None);

        // A racy value is not kept, and drops what the key held.
        let recent = vec![stamp(Some(read_at))];
        cache.insert("b", recent.clone(), 4, read_at);
        assert_eq!(cache.get(&"b", &recent), None);
        assert_eq!(cache.get(&"b", &old), None);
        assert_eq!(cache.get(&"c", &old), Some(3));
    }
}
