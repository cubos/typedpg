//! Migration file hashing for cache key computation.

use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::file_stamp::{Stamp, StampedCache};
use crate::query_macro::CACHED_CATALOGS;

/// Reads all `.sql` files in `path` (sorted by name) and returns the
/// hex-encoded SHA-256 hash of the concatenated `filename + content` strings.
///
/// If the directory does not exist, returns the hash of an empty input
/// (equivalent to zero migrations).
#[cfg(test)]
pub fn hash_migrations_dir(path: &Path) -> Result<String, std::io::Error> {
    hash_migrations_dirs(&[path])
}

thread_local! {
    /// The hashes computed, each under its directories with the stamps of
    /// the migrations it read. Every `sql!` of a crate asks for the same
    /// hash; reading and hashing every migration again at each one was most
    /// of the macro's time in a crate with many queries (an unoptimized
    /// SHA-256 over every migration, per query). The stamps keep it right in
    /// a long-lived macro server (an editor's), where the files change
    /// between expansions. As many as [`CACHED_CATALOGS`]: a crate whose
    /// `sql!`s use several databases asks for each one's directories in turn,
    /// and a macro server serves several crates.
    static HASHES: RefCell<StampedCache<Vec<PathBuf>, String>> =
        const { RefCell::new(StampedCache::new(CACHED_CATALOGS)) };
}

#[cfg(test)]
thread_local! {
    /// How many times [`hash_files`] read the migrations.
    static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
/// removed, renamed or changed since a call for the same directories, that
/// call's hash is returned without reading them.
pub fn hash_migrations_dirs(paths: &[&Path]) -> Result<String, std::io::Error> {
    hash_migrations_dirs_read_at(paths, SystemTime::now())
}

/// [`hash_migrations_dirs`], the files being read from `read_at` on: whether
/// the hash may be kept depends on how long before that they changed.
fn hash_migrations_dirs_read_at(
    paths: &[&Path],
    read_at: SystemTime,
) -> Result<String, std::io::Error> {
    let dirs: Vec<PathBuf> = paths.iter().map(|p| p.to_path_buf()).collect();
    let files = migration_files(paths)?;
    let stamps = files
        .iter()
        .map(|f| Stamp::of(f))
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(hash) = HASHES.with(|cache| cache.borrow_mut().get(&dirs, &stamps)) {
        return Ok(hash);
    }
    let hash = hash_files(&files)?;
    HASHES.with(|cache| {
        cache
            .borrow_mut()
            .insert(dirs, stamps, hash.clone(), read_at)
    });
    Ok(hash)
}

/// The hex-encoded SHA-256 of each file's name and content, in order.
fn hash_files(files: &[PathBuf]) -> Result<String, std::io::Error> {
    #[cfg(test)]
    READS.with(|reads| reads.set(reads.get() + 1));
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
    use std::time::Duration;

    /// The hash of `dirs`, read late enough for every file the tests write
    /// to be settled, so that it is kept.
    fn hash(dirs: &[&Path]) -> String {
        let later = SystemTime::now() + Duration::from_secs(3600);
        hash_migrations_dirs_read_at(dirs, later).unwrap()
    }

    fn reads() -> usize {
        READS.with(|reads| reads.get())
    }

    /// Two migrations directories, with a down migration and a file that is
    /// not a migration.
    fn golden_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("migrations");
        let b = root.path().join("extra");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(
            a.join("0001_users.sql"),
            "CREATE TABLE users (id int PRIMARY KEY, name text NOT NULL);\n",
        )
        .unwrap();
        std::fs::write(
            a.join("0002_posts.sql"),
            "-- café\nCREATE TABLE posts (id int, user_id int REFERENCES users);\n",
        )
        .unwrap();
        std::fs::write(a.join("0002_posts.down.sql"), "DROP TABLE posts;\n").unwrap();
        std::fs::write(a.join("notes.txt"), "not a migration").unwrap();
        std::fs::write(
            b.join("0001_extra.sql"),
            "CREATE INDEX ON posts (user_id);\n",
        )
        .unwrap();
        (root, a, b)
    }

    /// What the code before the cache (`typedpg_macros` 0.9.1, `main` at
    /// bed45e81) computed for [`golden_fixture`]: the cache must not change
    /// the hash, byte for byte.
    const GOLDEN_A_B: &str = "2cd94f6962adf70a78078e68effe9982763626363dcae58fa7e4766b0c9c7530";
    const GOLDEN_B_A: &str = "3404304c0656c35fde0cbf2449023e587c24edff201e0ce9ffe91223e1af70e1";
    const GOLDEN_EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn the_hash_is_the_one_before_the_cache() {
        let (_root, a, b) = golden_fixture();
        // Read now (not kept), then late (kept), then from the cache.
        assert_eq!(hash_migrations_dirs(&[&a, &b]).unwrap(), GOLDEN_A_B);
        assert_eq!(hash(&[&a, &b]), GOLDEN_A_B);
        assert_eq!(hash(&[&a, &b]), GOLDEN_A_B);
        // The directories' order matters, and is not answered from the
        // other order's entry.
        assert_eq!(hash(&[&b, &a]), GOLDEN_B_A);
        assert_eq!(hash(&[]), GOLDEN_EMPTY);
        assert_eq!(hash(&[&a.join("missing")]), GOLDEN_EMPTY);
    }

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
    fn unchanged_migrations_are_not_read_again() {
        let (_root, a, b) = golden_fixture();
        let before = reads();
        hash(&[&a, &b]);
        assert_eq!(reads(), before + 1);
        hash(&[&a, &b]);
        hash(&[&a, &b]);
        assert_eq!(reads(), before + 1);
    }

    #[test]
    fn recently_changed_migrations_are_read_every_time() {
        let (_root, a, b) = golden_fixture();
        let before = reads();
        hash_migrations_dirs(&[&a, &b]).unwrap();
        hash_migrations_dirs(&[&a, &b]).unwrap();
        assert_eq!(reads(), before + 2);
    }

    /// A crate whose `sql!`s alternate between databases keeps each one's
    /// hash.
    #[test]
    fn several_sets_of_directories_are_kept() {
        let (_root, a, b) = golden_fixture();
        let before = reads();
        for _ in 0..3 {
            assert_eq!(hash(&[&a, &b]), GOLDEN_A_B);
            assert_eq!(hash(&[&b, &a]), GOLDEN_B_A);
            hash(&[&a]);
        }
        assert_eq!(reads(), before + 3);
    }

    #[test]
    fn an_edited_migration_is_read_again() {
        let (_root, a, b) = golden_fixture();
        let h1 = hash(&[&a, &b]);
        // Same length.
        std::fs::write(
            a.join("0001_users.sql"),
            "CREATE TABLE users (id int PRIMARY KEY, name text NULL    );\n",
        )
        .unwrap();
        let h2 = hash(&[&a, &b]);
        assert_ne!(h1, h2);
        assert_eq!(
            h2,
            hash_files(&migration_files(&[&a, &b]).unwrap()).unwrap()
        );
    }

    /// Sets `path`'s modification time to `modified`.
    #[cfg(unix)]
    fn set_modified(path: &Path, modified: SystemTime) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(modified).unwrap();
    }

    /// `cp -p`, `rsync -t`, `tar -x`, `mv`: the same length and the same
    /// modification time over new content. The change time and the inode
    /// tell.
    #[cfg(unix)]
    #[test]
    fn a_replacement_with_the_same_length_and_modification_time_is_read_again() {
        let (_root, a, b) = golden_fixture();
        let file = a.join("0001_users.sql");
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        let h1 = hash(&[&a, &b]);

        // Rewritten in place, its modification time set back.
        std::fs::write(
            &file,
            "CREATE TABLE users (id int PRIMARY KEY, name text NULL    );\n",
        )
        .unwrap();
        set_modified(&file, modified);
        let h2 = hash(&[&a, &b]);
        assert_ne!(h1, h2);

        // Replaced by another file (`mv`) with the same modification time.
        let staged = a.join("staged");
        std::fs::write(
            &staged,
            "CREATE TABLE users (id int PRIMARY KEY, name text NOT NULL);\n",
        )
        .unwrap();
        set_modified(&staged, modified);
        std::fs::rename(&staged, &file).unwrap();
        assert_eq!(hash(&[&a, &b]), h1);
    }

    #[test]
    fn added_removed_renamed_and_moved_migrations_are_read_again() {
        let (_root, a, b) = golden_fixture();
        let fresh = || hash_files(&migration_files(&[&a, &b]).unwrap()).unwrap();
        assert_eq!(hash(&[&a, &b]), GOLDEN_A_B);

        // Added.
        std::fs::write(a.join("0003_tags.sql"), "CREATE TABLE tags ();\n").unwrap();
        let added = hash(&[&a, &b]);
        assert_ne!(added, GOLDEN_A_B);
        assert_eq!(added, fresh());

        // A down migration is not one.
        std::fs::write(a.join("0003_tags.down.sql"), "DROP TABLE tags;\n").unwrap();
        assert_eq!(hash(&[&a, &b]), added);

        // Removed: back to the start.
        std::fs::remove_file(a.join("0003_tags.sql")).unwrap();
        assert_eq!(hash(&[&a, &b]), GOLDEN_A_B);

        // Renamed: the name is hashed.
        std::fs::rename(a.join("0002_posts.sql"), a.join("0002_articles.sql")).unwrap();
        let renamed = hash(&[&a, &b]);
        assert_ne!(renamed, GOLDEN_A_B);
        assert_eq!(renamed, fresh());

        // Moved to the other directory: the order changes.
        std::fs::rename(b.join("0001_extra.sql"), a.join("0001_extra.sql")).unwrap();
        let moved = hash(&[&a, &b]);
        assert_ne!(moved, renamed);
        assert_eq!(moved, fresh());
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
