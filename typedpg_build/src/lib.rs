//! Build-script support for `typedpg`: with a compiler cache, a migration
//! only recompiles the crates whose queries it affects.
//!
//! `sql!` checks each query against the schema the migrations build, so the
//! crate depends on every migration, and any new one makes a compiler cache
//! miss. [`record_queries`], called from the crate's `build.rs`, checks the
//! crate's queries before it is compiled and records what they were found to
//! be. `sql!` then reads the record, and the crate depends on the record
//! alone: when a migration changes none of its queries, the record is the
//! same, and the cache returns the previous compilation.
//!
//! ```ignore
//! // build.rs
//! fn main() {
//!     typedpg_build::record_queries();
//! }
//! ```
//!
//! ```toml
//! # Cargo.toml
//! [build-dependencies]
//! typedpg_build = "0.11"
//!
//! # In the workspace's root: the check runs in the build script, which
//! # Cargo doesn't optimize by default.
//! [profile.dev.build-override]
//! opt-level = 3
//! [profile.release.build-override]
//! opt-level = 3
//! ```
//!
//! It replaces `typedpg::build::track_migrations`, which is deprecated.
//!
//! # When it helps
//!
//! Cargo itself runs `rustc` again whenever the build script does, so there
//! is a gain only with something that recognizes the same inputs:
//!
//! - **a compiler cache**, such as [sccache](https://github.com/mozilla/sccache)
//!   (`RUSTC_WRAPPER=sccache`, `CARGO_INCREMENTAL=0`);
//! - **the compiler's incremental mode**, the default of `dev` builds. A
//!   release build needs `CARGO_INCREMENTAL=1`, the `target` directory kept
//!   between builds, and accepts a possibly less optimized binary.
//!
//! [Forge](https://github.com/0xtlt/forge) works too, with nothing to
//! configure. Under it the build script runs at every build, and Cargo asks
//! Forge for the crates each time: Forge takes the content of a directory
//! that build scripts watch for an input of the crate, so the migrations' is
//! not watched. With its store off (`--no-store`) it is, as with plain Cargo.
//!
//! sccache and the incremental mode don't cache the linking of executables.
//!
//! # What keeps a crate from it
//!
//! A query the build script doesn't find in the sources is checked by `sql!`
//! as without it: always right, but the crate, and those that depend on it,
//! are then compiled again at every migration.
//!
//! - A `sql!` inside a `macro_rules!`: the build script warns. The crates
//!   calling the macro are the ones that lose, wherever it is defined.
//! - A `sql!` in code another macro or an `include!` makes, or renamed
//!   (`use typedpg::sql as query`).
//! - `embed_migrations!`, which puts the migrations in the binary. Keep it in
//!   a crate the others don't depend on.
//!
//! Queries in tests, examples and benches are always checked by `sql!`:
//! editing one doesn't recompile the library.

#[doc(hidden)]
pub mod arguments;
mod source;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use sha2::{Digest, Sha256};
use typedpg_analyzer::PgCatalog;
use typedpg_analyzer::record::{
    CopyTarget, FILE_NAME, HASH_ENV, INVENTORY_NAME, RecordBuilder, RecordedConfig, RecordedQuery,
};
use typedpg_analyzer::schema::{self, AnalysisSettings};
use typedpg_core::config::{Config, ResolvedConfig};

use crate::source::{Kind, Sources, Statement};

/// How many threads check a crate's queries: Cargo runs the build scripts of
/// several crates at once.
const MAX_THREADS: usize = 4;

/// Check the crate's queries against its migrations and record the result,
/// for `sql!` and `copy_in!` to read. Call it from the crate's `build.rs`,
/// in place of `typedpg::build::track_migrations`.
///
/// Cargo runs it again when a migration is added, changed or removed, when
/// `Cargo.toml` changes, and when a source file of the library or of a
/// binary does; under Forge, at every build.
///
/// It never fails the build: a query that is wrong, a migration that fails
/// or a configuration that can't be read are left for the macros to report,
/// where the query is.
///
/// # Panics
///
/// Outside a build script, or if `OUT_DIR` can't be written to.
pub fn record_queries() {
    let variable = |name: &str| {
        PathBuf::from(
            std::env::var_os(name).unwrap_or_else(|| panic!("{name} is set for build scripts")),
        )
    };
    let crate_dir = variable("CARGO_MANIFEST_DIR");
    let out_dir = variable("OUT_DIR");
    let output = check(&crate_dir, &out_dir, &analyzer(), under_forge());
    print!("{}", output.directives());
}

/// Whether [Forge](https://github.com/0xtlt/forge) compiles the crate and
/// keeps what it compiles. It is Cargo's wrapper, as sccache is.
///
/// A wrong answer costs time only: both ways of watching the migrations
/// ([`watch_migrations`]) notice every change.
fn under_forge() -> bool {
    let wrapper = std::env::var_os("RUSTC_WRAPPER").map(PathBuf::from);
    is_forge(wrapper.as_deref()) && std::env::var_os("__FORGE_NO_STORE").is_none()
}

fn is_forge(wrapper: Option<&Path>) -> bool {
    wrapper
        .and_then(Path::file_stem)
        .is_some_and(|name| name == "forge")
}

/// What tells this build script's executable, and so the analyzer in it,
/// from another build of it: its size and modification time. Cargo keeps
/// `OUT_DIR` when it builds the script again.
fn analyzer() -> String {
    let metadata = std::env::current_exe().and_then(std::fs::metadata);
    let stamp = metadata.and_then(|m| Ok((m.len(), m.modified()?)));
    // Without one, nothing is reused.
    stamp.map_or_else(|_| String::new(), |stamp| format!("{stamp:?}"))
}

/// What the build script does for a crate.
struct Output {
    watched: Vec<PathBuf>,
    warnings: Vec<String>,
    /// The record; none when the configuration can't be read.
    record: Option<String>,
    /// Whether the record is the one of a previous run.
    reused: bool,
}

impl Output {
    fn directives(&self) -> String {
        let mut out = String::new();
        for path in &self.watched {
            let _ = writeln!(out, "cargo:rerun-if-changed={}", path.display());
        }
        for warning in &self.warnings {
            let _ = writeln!(out, "cargo:warning={warning}");
        }
        if let Some(record) = &self.record {
            let hash = hex(Sha256::digest(record));
            let _ = writeln!(out, "cargo:rustc-env={HASH_ENV}={hash}");
        }
        out
    }
}

/// Checks the crate at `crate_dir` and writes its record to `out_dir`.
/// `analyzer` tells the analyzer from another one; empty when unknown.
/// `forge` is whether Forge compiles the crate.
fn check(crate_dir: &Path, out_dir: &Path, analyzer: &str, forge: bool) -> Output {
    let manifest = crate_dir.join("Cargo.toml");
    let sources = source::read(crate_dir);
    let mut output = Output {
        watched: vec![manifest.clone()],
        warnings: warnings(&sources, crate_dir),
        record: None,
        reused: false,
    };
    output.watched.extend(sources.files.iter().cloned());
    // The macros report a configuration that can't be read.
    let Ok(config) = Config::from_cargo_toml(&manifest) else {
        return output;
    };

    // Every database's, used or not: the macros read the migrations of the
    // queries that are not found here.
    let names = config.database_names();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for name in std::iter::once(None).chain(names.iter().map(|n| Some(n.as_str()))) {
        let Ok(resolved) = config.resolve(name) else {
            continue;
        };
        for dir in schema::migration_dirs(&resolved, crate_dir) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    output
        .watched
        .extend(watch_migrations(dirs, &manifest, out_dir, forge));

    let mut statements: BTreeMap<Option<String>, Vec<Statement>> = BTreeMap::new();
    for statement in sources.statements {
        statements
            .entry(statement.db.clone())
            .or_default()
            .push(statement);
    }
    let databases: Vec<Database<'_>> = statements
        .into_iter()
        .filter_map(|(name, statements)| Database::read(&config, name, statements, crate_dir))
        .collect();

    let kept = Kept::new(out_dir, inputs_hash(analyzer, &databases));
    if let Some(record) = kept.record() {
        output.record = Some(record);
        output.reused = true;
        return output;
    }
    let mut record = RecordBuilder::default();
    for database in &databases {
        database.check(&mut record);
    }
    let record = record.finish();
    kept.keep(&record);
    output.record = Some(record);
    output
}

/// What Cargo watches to run the build script when a migration in `dirs` is
/// added, changed or removed.
///
/// The directories themselves, whose files Cargo watches, those to come
/// included. But Forge puts the content of each watched directory in the
/// crate's key, so any migration would compile the crate again, as if
/// nothing was recorded. Under it a file is watched that is always newer
/// than the last run: the script runs at every build, and finds the
/// migrations itself. Cargo then asks for the crate at every build too,
/// which costs little only because Forge has it.
fn watch_migrations(
    dirs: Vec<PathBuf>,
    manifest: &Path,
    out_dir: &Path,
    forge: bool,
) -> Vec<PathBuf> {
    let inventory = out_dir.with_file_name(INVENTORY_NAME);
    if forge {
        let always = out_dir.with_file_name("typedpg_always");
        if keep_inventory(&inventory, &dirs, manifest).is_ok()
            && std::fs::write(&always, "").is_ok()
        {
            return vec![always];
        }
    }
    let _ = std::fs::remove_file(&inventory);
    dirs
}

/// Writes the inventory of `dirs` and the manifest ([`INVENTORY_NAME`]),
/// unless it is already what it should be: Cargo would take the crates that
/// read it for changed.
fn keep_inventory(path: &Path, dirs: &[PathBuf], manifest: &Path) -> std::io::Result<()> {
    let mut hasher = Sha256::new();
    let mut add = |name: &[u8], content: &[u8]| {
        for part in [name, content] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
    };
    add(b"", &std::fs::read(manifest)?);
    for dir in dirs {
        // A directory that doesn't exist has no migrations.
        let mut files: Vec<PathBuf> = match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .map(|e| Ok(e?.path()))
                .collect::<std::io::Result<_>>()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        files.sort();
        add(b"", &(files.len() as u64).to_le_bytes());
        for file in files {
            let name = file.file_name().unwrap_or_default();
            let content = if file.is_dir() {
                Vec::new()
            } else {
                std::fs::read(&file)?
            };
            add(name.as_encoded_bytes(), &content);
        }
    }
    let inventory = hex(hasher.finalize());
    if std::fs::read_to_string(path).ok().as_ref() != Some(&inventory) {
        std::fs::write(path, inventory)?;
    }
    Ok(())
}

fn hex(digest: impl AsRef<[u8]>) -> String {
    let mut out = String::new();
    for byte in digest.as_ref() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The hash of everything the record is made from.
fn inputs_hash(analyzer: &str, databases: &[Database<'_>]) -> Option<String> {
    if analyzer.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    // Each with its length, so that two lists never read as the same text.
    let mut add = |part: &str| {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    };
    add(analyzer);
    for database in databases {
        add(&format!(
            "{:?} {:?} {} {} {}",
            database.name,
            RecordedConfig::of(&database.config),
            database.config.migrations_use_transaction(),
            database.migrations.len(),
            database.statements.len(),
        ));
        for (path, sql) in &database.migrations {
            add(path);
            add(sql);
        }
        for statement in &database.statements {
            add(&format!("{statement:?}"));
        }
    }
    Some(hex(hasher.finalize()))
}

/// The record of the previous run, and what it was made from.
///
/// The build script runs whenever a source file changes, mostly with the
/// same queries. What the record was made from is kept beside `OUT_DIR`,
/// not in it: it changes at every migration, and a build system that takes
/// `OUT_DIR` as an input of the crate would compile it again.
struct Kept {
    record: PathBuf,
    note: PathBuf,
    inputs: Option<String>,
}

impl Kept {
    fn new(out_dir: &Path, inputs: Option<String>) -> Self {
        Kept {
            record: out_dir.join(FILE_NAME),
            note: out_dir.with_file_name("typedpg_query_record.inputs"),
            inputs,
        }
    }

    /// The note of `record` made from these inputs.
    fn note(&self, record: &str) -> Option<String> {
        let inputs = self.inputs.as_ref()?;
        Some(format!("{inputs} {}", hex(Sha256::digest(record))))
    }

    /// The previous run's record, when it was made from the same inputs and
    /// is as it was written.
    fn record(&self) -> Option<String> {
        let note = std::fs::read_to_string(&self.note).ok()?;
        let record = std::fs::read_to_string(&self.record).ok()?;
        (self.note(&record)? == note).then_some(record)
    }

    fn keep(&self, record: &str) {
        std::fs::write(&self.record, record)
            .unwrap_or_else(|e| panic!("failed to write {}: {e}", self.record.display()));
        // Without a note, the next run checks the queries again.
        let _ = match self.note(record) {
            Some(note) => std::fs::write(&self.note, note),
            None => std::fs::remove_file(&self.note),
        };
    }
}

fn warnings(sources: &Sources, crate_dir: &Path) -> Vec<String> {
    sources
        .unread
        .iter()
        .map(|unread| {
            format!(
                "{}: the queries `{}` makes can't be read before the crate is compiled: the \
                 crates that use it are compiled again at every migration",
                schema::display_path(&unread.file, crate_dir),
                unread.within
            )
        })
        .collect()
}

/// What a statement was found to be.
enum Checked {
    Query(RecordedQuery),
    CopyIn(CopyTarget),
}

/// A database with statements to check, and all their analysis reads.
struct Database<'c> {
    name: Option<String>,
    config: ResolvedConfig<'c>,
    /// The migrations, `(path, content)`, in the order they apply.
    migrations: Vec<(String, String)>,
    statements: Vec<Statement>,
}

impl<'c> Database<'c> {
    /// `None` when the database or its migrations can't be read, which the
    /// macros report.
    fn read(
        config: &'c Config,
        name: Option<String>,
        statements: Vec<Statement>,
        crate_dir: &Path,
    ) -> Option<Self> {
        let config = config.resolve(name.as_deref()).ok()?;
        let dirs = schema::migration_dirs(&config, crate_dir);
        let dirs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
        let migrations = schema::collect_migration_files(&dirs, crate_dir).ok()?;
        Some(Database {
            name,
            config,
            migrations,
            statements,
        })
    }

    /// Records the statements that are right.
    fn check(&self, record: &mut RecordBuilder) {
        // A panic of the analyzer's is the macros' to report too.
        let catalog = catch_unwind(AssertUnwindSafe(|| {
            let use_transaction = self.config.migrations_use_transaction();
            let catalog = schema::apply_migrations(&self.migrations, use_transaction)
                .ok()?
                .ok()?;
            AnalysisSettings::of(&self.config).apply(&catalog).ok()
        }));
        let Ok(Some(catalog)) = catalog else {
            return;
        };

        let roles = |statement: &Statement| match &statement.role {
            Some(role) => vec![role.clone()],
            None => self.config.roles().to_vec(),
        };
        let next = AtomicUsize::new(0);
        let found = Mutex::new(Vec::with_capacity(self.statements.len()));
        let work = || {
            while let Some(statement) = self.statements.get(next.fetch_add(1, Ordering::Relaxed)) {
                let roles = roles(statement);
                let checked = catch_unwind(AssertUnwindSafe(|| {
                    check_statement(&catalog, statement, &roles)
                }));
                if let Ok(Some(checked)) = checked {
                    let mut found = found.lock().expect("no thread panics holding it");
                    found.push((roles, statement, checked));
                }
            }
        };
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        std::thread::scope(|scope| {
            for _ in 1..threads.min(MAX_THREADS).min(self.statements.len()) {
                // The stack of the thread rustc expands macros in.
                let _ = std::thread::Builder::new()
                    .stack_size(8 << 20)
                    .spawn_scoped(scope, work);
            }
            work();
        });

        let name = self.name.as_deref();
        let config = RecordedConfig::of(&self.config);
        for (roles, statement, checked) in found.into_inner().expect("no thread panics holding it")
        {
            let text = statement.text.clone();
            match checked {
                Checked::Query(query) => record.query(name, &config, roles, text, query),
                Checked::CopyIn(target) => record.copy_in(name, &config, roles, text, target),
            }
        }
    }
}

fn check_statement(
    catalog: &PgCatalog,
    statement: &Statement,
    roles: &[String],
) -> Option<Checked> {
    match statement.kind {
        Kind::Sql => {
            let query = schema::analyze_query(catalog, &statement.text, roles).ok()?;
            Some(Checked::Query(RecordedQuery::new(query, catalog)))
        }
        Kind::CopyIn => {
            let target = schema::analyze_copy_in(catalog, &statement.text, roles).ok()?;
            Some(Checked::CopyIn(target.into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "[package]\nname = \"x\"\n";
    const LIB: &str = "fn f() { sql!(pool, \"SELECT id FROM t\"); }";

    struct Crate(tempfile::TempDir);

    impl Crate {
        fn new() -> Self {
            let made = Crate(tempfile::tempdir().unwrap());
            made.write("Cargo.toml", MANIFEST);
            made.write("src/lib.rs", LIB);
            made.write("migrations/0001_t.sql", "CREATE TABLE t (id int NOT NULL);");
            std::fs::create_dir_all(made.0.path().join("target/out")).unwrap();
            made
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.0.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn check(&self, out_dir: &str, analyzer: &str, forge: bool) -> Output {
            check(self.0.path(), &self.0.path().join(out_dir), analyzer, forge)
        }

        /// Whether the record is reused; what it says is always what a
        /// first run would.
        fn reuses(&self, analyzer: &str) -> bool {
            let output = self.check("target/out", analyzer, false);
            let fresh = self.0.path().join("fresh/out");
            std::fs::create_dir_all(&fresh).unwrap();
            let first = self.check("fresh/out", "", false);
            assert!(!first.reused);
            assert_eq!(output.directives(), first.directives());
            assert_eq!(
                std::fs::read_to_string(self.0.path().join("target/out").join(FILE_NAME)).ok(),
                output.record
            );
            output.reused
        }
    }

    #[test]
    fn the_queries_are_checked_again_only_when_something_they_depend_on_changes() {
        let made = Crate::new();
        assert!(!made.reuses("a"));
        assert!(made.reuses("a"));
        // Code around the same query.
        made.write("src/lib.rs", &format!("fn g() {{}}\n{LIB}"));
        assert!(made.reuses("a"));

        let change = |path: &str, text: &str| {
            made.write(path, text);
            assert!(!made.reuses("a"), "{path}: {text}");
            assert!(made.reuses("a"), "{path}: {text}");
        };
        change(
            "src/lib.rs",
            &LIB.replace("SELECT id", "SELECT id + 1 AS n"),
        );
        change("src/lib.rs", LIB);
        change("migrations/0002_u.sql", "CREATE TABLE u ();");
        change(
            "migrations/0002_u.sql",
            "ALTER TABLE t ALTER id DROP NOT NULL;",
        );
        for configuration in [
            "simplify = false",
            "types = { mood = \"crate::Mood\" }",
            "migrations = { use_transaction = false }",
            "database = { roles = [\"pg_monitor\"] }",
        ] {
            let manifest = format!("{MANIFEST}[package.metadata.typedpg]\n{configuration}\n");
            change("Cargo.toml", &manifest);
        }
        change("Cargo.toml", MANIFEST);

        // A query that is wrong is not recorded, and stays so.
        change("migrations/0003_v.sql", "DROP TABLE t;");
        std::fs::remove_file(made.0.path().join("migrations/0003_v.sql")).unwrap();
        assert!(!made.reuses("a"));
    }

    /// Every database's migrations count, the `extra_migrations` too, and a
    /// reused record comes with the same warnings.
    #[test]
    fn every_database_counts_and_the_warnings_are_repeated() {
        let made = Crate::new();
        made.write(
            "Cargo.toml",
            &format!(
                "{MANIFEST}[package.metadata.typedpg.database]\nextra_migrations = [\"extra\"]\n\
                 [package.metadata.typedpg.databases.other.database]\nmigrations = \"other\"\n"
            ),
        );
        made.write(
            "src/lib.rs",
            &format!(
                "{LIB} fn g() {{ sql!(db = other, pool, \"SELECT 1 AS n\"); }}\n\
                 macro_rules! m {{ ($p:expr) => {{ sql!($p, \"SELECT 1\") }}; }}"
            ),
        );
        assert!(!made.reuses("a"));
        assert!(made.reuses("a"));
        let again = made.check("target/out", "a", false);
        assert!(again.reused);
        assert!(again.directives().contains("macro_rules! m"));
        for path in ["extra/0002_e.sql", "other/0001_o.sql"] {
            made.write(path, "CREATE TABLE more ();");
            assert!(!made.reuses("a"), "{path}");
            assert!(made.reuses("a"), "{path}");
        }
    }

    #[test]
    fn a_record_from_another_analyzer_or_altered_is_not_reused() {
        let made = Crate::new();
        assert!(!made.reuses("a"));
        assert!(!made.reuses("b"));
        assert!(made.reuses("b"));
        made.write(&format!("target/out/{FILE_NAME}"), "{}");
        assert!(!made.reuses("b"));
        std::fs::remove_file(made.0.path().join("target/out").join(FILE_NAME)).unwrap();
        assert!(!made.reuses("b"));
        // Unknown: never.
        assert!(!made.reuses(""));
        assert!(!made.reuses(""));
    }

    #[test]
    fn forge_is_told_by_the_name_of_the_wrapper() {
        let told = |wrapper: &str| is_forge(Some(Path::new(wrapper)));
        assert!(told("/home/me/.forge/bin/forge"));
        assert!(told("forge.exe"));
        assert!(!told("/home/me/.forge/bin/sccache"));
        assert!(!told("rust-analyzer"));
        assert!(!told(""));
        assert!(!is_forge(None));
    }

    /// Under Forge no directory is watched, and the inventory follows what
    /// the directories hold; the record is the same either way.
    #[test]
    fn under_forge_the_script_always_runs_and_keeps_an_inventory() {
        let made = Crate::new();
        let root = made.0.path().to_owned();
        let inventory = root.join("target").join(INVENTORY_NAME);
        let read = || std::fs::read_to_string(&inventory).unwrap();

        let plain = made.check("target/out", "a", false);
        assert!(plain.watched.contains(&root.join("./migrations")));
        assert!(!inventory.exists());

        let forge = made.check("target/out", "a", true);
        assert_eq!(forge.record, plain.record);
        assert!(
            forge.watched.iter().all(|w| w.is_file()),
            "{:?}",
            forge.watched
        );
        let always = root.join("target/typedpg_always");
        assert!(forge.watched.contains(&always));

        // The same inventory is not written again; the other file is.
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        for file in [&inventory, &always] {
            let file = std::fs::File::options().write(true).open(file).unwrap();
            file.set_modified(old).unwrap();
        }
        let modified = |file: &Path| file.metadata().unwrap().modified().unwrap();
        made.check("target/out", "a", true);
        assert_eq!(modified(&inventory), old);
        assert!(modified(&always) > old);

        let mut seen = vec![read()];
        let mut changed = |what: &str| {
            made.check("target/out", "a", true);
            assert!(!seen.contains(&read()), "{what}");
            seen.push(read());
        };
        made.write("migrations/0002_u.sql", "CREATE TABLE u ();");
        changed("added");
        made.write("migrations/0002_u.sql", "CREATE TABLE uu ();");
        changed("edited");
        std::fs::rename(
            root.join("migrations/0002_u.sql"),
            root.join("migrations/0003_u.sql"),
        )
        .unwrap();
        changed("renamed");
        made.write("migrations/0003_u.down.sql", "DROP TABLE uu;");
        changed("a down migration, which embed_migrations! embeds");
        made.write(
            "Cargo.toml",
            &format!("{MANIFEST}[package.metadata.typedpg]\nsimplify = false\n"),
        );
        changed("configured");

        // Back to plain Cargo.
        let plain = made.check("target/out", "a", false);
        assert!(plain.watched.contains(&root.join("./migrations")));
        assert!(!inventory.exists());
    }
}
