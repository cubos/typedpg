//! Migration file hashing for cache key computation.

use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::file_stamp::{self, Stamp};

/// Reads all `.sql` files in `path` (sorted by name) and returns the
/// hex-encoded SHA-256 hash of the concatenated `filename + content` strings.
///
/// If the directory does not exist, returns the hash of an empty input
/// (equivalent to zero migrations).
#[cfg(test)]
pub fn hash_migrations_dir(path: &Path) -> Result<String, std::io::Error> {
    hash_migrations_dirs(&[path])
}

/// A hash, with the directories and the migrations' stamps it was computed for.
type StampedHash = (Vec<PathBuf>, Vec<Stamp>, String);

thread_local! {
    /// The last hash, with the directories and the migrations' stamps it was
    /// computed for. Every `sql!` of a crate asks for the same hash; reading
    /// and hashing every migration again at each one was most of the macro's
    /// time in a crate with many queries (an unoptimized SHA-256 over every
    /// migration, per query). The stamps keep it right in a long-lived macro
    /// server (an editor's), where the files change between expansions.
    static LAST_HASH: RefCell<Option<StampedHash>> = const { RefCell::new(None) };
}

/// The `.sql` files (not `.down.sql`) of the existing directories among
/// `paths`, each directory sorted by name, directories in order.
fn migration_files(paths: &[&Path]) -> Result<Vec<PathBuf>, std::io::Error> {
    let mut files = Vec::new();
    for path in paths {
        if !path.is_dir() {
            continue;
        }
        let mut entries: Vec<_> = fs::read_dir(path)?
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let path = entry.path();
                let name = path.to_string_lossy();
                name.ends_with(".sql") && !name.ends_with(".down.sql")
            })
            .collect();
        entries.sort_by_key(|e| e.file_name());
        files.extend(entries.into_iter().map(|e| e.path()));
    }
    Ok(files)
}

/// Reads all `.sql` files across multiple directories (each sorted by name)
/// and returns the hex-encoded SHA-256 hash. Directories are processed in
/// order, and non-existent directories are skipped. While no file was added,
/// removed, resized or modified since the last call for the same directories,
/// the last hash is returned without reading them.
pub fn hash_migrations_dirs(paths: &[&Path]) -> Result<String, std::io::Error> {
    let dirs: Vec<PathBuf> = paths.iter().map(|p| p.to_path_buf()).collect();
    let files = migration_files(paths)?;
    let stamps = files
        .iter()
        .map(|f| Stamp::of(f))
        .collect::<Result<Vec<_>, _>>()?;
    let cached = LAST_HASH.with(|last| {
        last.borrow()
            .as_ref()
            .filter(|(d, s, _)| *d == dirs && *s == stamps)
            .map(|(_, _, hash)| hash.clone())
    });
    if let Some(hash) = cached {
        return Ok(hash);
    }
    let read_at = SystemTime::now();
    let hash = hash_files(&files)?;
    let keep = file_stamp::settled(&stamps, read_at);
    LAST_HASH.with(|last| *last.borrow_mut() = keep.then(|| (dirs, stamps, hash.clone())));
    Ok(hash)
}

/// The hex-encoded SHA-256 of each file's name and content, in order.
fn hash_files(files: &[PathBuf]) -> Result<String, std::io::Error> {
    let mut hasher = Sha256::new();

    for file_path in files {
        let name = file_path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        let content = fs::read_to_string(file_path)?;
        hasher.update(name.as_bytes());
        hasher.update(content.as_bytes());
    }

    let result = hasher.finalize();
    Ok(result
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_stamp::test_support::write_at;
    use std::time::Duration;

    #[test]
    fn hash_migrations_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("0001_create_users.sql"),
            "CREATE TABLE test_users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);",
        )
        .unwrap();

        let h1 = hash_migrations_dir(dir.path()).unwrap();
        let h2 = hash_migrations_dir(dir.path()).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64); // SHA-256 hex
    }

    #[test]
    fn cached_hash_follows_file_changes() {
        let long_ago = SystemTime::now() - Duration::from_secs(3600);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("0001_a.sql");
        write_at(&file, "SELECT 1;", long_ago);
        let h1 = hash_migrations_dir(dir.path()).unwrap();
        assert_eq!(hash_migrations_dir(dir.path()).unwrap(), h1);

        // Same length, new content: the modification time differs.
        write_at(&file, "SELECT 2;", long_ago + Duration::from_secs(1));
        let h2 = hash_migrations_dir(dir.path()).unwrap();
        assert_ne!(h1, h2);

        // A new migration, then a `.down.sql` (ignored).
        write_at(&dir.path().join("0002_b.sql"), "SELECT 3;", long_ago);
        let h3 = hash_migrations_dir(dir.path()).unwrap();
        assert_ne!(h2, h3);
        write_at(&dir.path().join("0002_b.down.sql"), "SELECT 4;", long_ago);
        assert_eq!(hash_migrations_dir(dir.path()).unwrap(), h3);

        // Another directory is not answered from this one's cache.
        let other = tempfile::tempdir().unwrap();
        write_at(&other.path().join("0001_a.sql"), "SELECT 2;", long_ago);
        assert_ne!(hash_migrations_dir(other.path()).unwrap(), h3);
    }

    #[test]
    fn recently_modified_files_are_read_again() {
        // A file written within the timestamp granularity may change again
        // without its length or modification time changing.
        let now = SystemTime::now();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("0001_a.sql");
        write_at(&file, "SELECT 1;", now);
        let h1 = hash_migrations_dir(dir.path()).unwrap();
        write_at(&file, "SELECT 2;", now);
        let h2 = hash_migrations_dir(dir.path()).unwrap();
        assert_ne!(h1, h2);

        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("0001_a.sql"), "SELECT 2;").unwrap();
        assert_eq!(hash_migrations_dir(other.path()).unwrap(), h2);
    }

    #[test]
    fn cached_hash_equals_a_fresh_one() {
        let long_ago = SystemTime::now() - Duration::from_secs(3600);
        let dir = tempfile::tempdir().unwrap();
        write_at(&dir.path().join("0001_a.sql"), "SELECT 1;", long_ago);
        write_at(&dir.path().join("0002_b.sql"), "SELECT 22;", long_ago);
        let fresh = hash_files(&migration_files(&[dir.path()]).unwrap()).unwrap();
        assert_eq!(hash_migrations_dir(dir.path()).unwrap(), fresh);
        assert_eq!(hash_migrations_dir(dir.path()).unwrap(), fresh);
    }

    #[test]
    fn hash_changes_with_content() {
        let dir1 = tempfile::tempdir().unwrap();
        std::fs::write(dir1.path().join("0001_a.sql"), "SELECT 1;").unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        std::fs::write(dir2.path().join("0001_a.sql"), "SELECT 2;").unwrap();

        let h1 = hash_migrations_dir(dir1.path()).unwrap();
        let h2 = hash_migrations_dir(dir2.path()).unwrap();
        assert_ne!(h1, h2);
    }
}
