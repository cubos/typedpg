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
//! Linking the executables is never cached.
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
    CopyTarget, FILE_NAME, HASH_ENV, RecordBuilder, RecordedConfig, RecordedQuery,
};
use typedpg_analyzer::schema::{self, AnalysisSettings};
use typedpg_core::config::Config;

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
/// binary does.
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
    let path = variable("OUT_DIR").join(FILE_NAME);
    let output = check(&crate_dir);
    if let Some(record) = &output.record {
        std::fs::write(&path, record)
            .unwrap_or_else(|e| panic!("failed to write {}: {e}", path.display()));
    }
    print!("{}", output.directives());
}

/// What the build script does for a crate.
struct Output {
    watched: Vec<PathBuf>,
    warnings: Vec<String>,
    /// The record; none when the configuration can't be read.
    record: Option<String>,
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
            let _ = write!(out, "cargo:rustc-env={HASH_ENV}=");
            for byte in Sha256::digest(record.as_bytes()).iter() {
                let _ = write!(out, "{byte:02x}");
            }
            out.push('\n');
        }
        out
    }
}

fn check(crate_dir: &Path) -> Output {
    let manifest = crate_dir.join("Cargo.toml");
    let sources = source::read(crate_dir);
    let mut watched = vec![manifest.clone()];
    watched.extend(sources.files.iter().cloned());
    let warnings = warnings(&sources, crate_dir);
    // The macros report a configuration that can't be read.
    let Ok(config) = Config::from_cargo_toml(&manifest) else {
        return Output {
            watched,
            warnings,
            record: None,
        };
    };

    // Every database's, used or not: the macros read the migrations of the
    // queries that are not found here.
    let names = config.database_names();
    for name in std::iter::once(None).chain(names.iter().map(|n| Some(n.as_str()))) {
        let Ok(resolved) = config.resolve(name) else {
            continue;
        };
        for dir in schema::migration_dirs(&resolved, crate_dir) {
            // Cargo watches a directory's files, those to come included.
            if !watched.contains(&dir) {
                watched.push(dir);
            }
        }
    }

    let mut databases: BTreeMap<Option<String>, Vec<Statement>> = BTreeMap::new();
    for statement in sources.statements {
        databases
            .entry(statement.db.clone())
            .or_default()
            .push(statement);
    }
    let mut record = RecordBuilder::default();
    for (name, statements) in &databases {
        check_database(&config, name.as_deref(), statements, crate_dir, &mut record);
    }
    Output {
        watched,
        warnings,
        record: Some(record.finish()),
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

/// Records those of `statements`, all of the database `name`, that are
/// right.
fn check_database(
    config: &Config,
    name: Option<&str>,
    statements: &[Statement],
    crate_dir: &Path,
    record: &mut RecordBuilder,
) {
    let Ok(resolved) = config.resolve(name) else {
        return;
    };
    let dirs = schema::migration_dirs(&resolved, crate_dir);
    let dirs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    // A panic of the analyzer's is the macros' to report too.
    let catalog = catch_unwind(|| {
        let use_transaction = resolved.migrations_use_transaction();
        let catalog = schema::build_catalog(&dirs, crate_dir, use_transaction)
            .ok()?
            .ok()?;
        AnalysisSettings::of(&resolved).apply(&catalog).ok()
    });
    let Ok(Some(catalog)) = catalog else {
        return;
    };

    let roles = |statement: &Statement| match &statement.role {
        Some(role) => vec![role.clone()],
        None => resolved.roles().to_vec(),
    };
    let next = AtomicUsize::new(0);
    let found = Mutex::new(Vec::with_capacity(statements.len()));
    let work = || {
        while let Some(statement) = statements.get(next.fetch_add(1, Ordering::Relaxed)) {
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
        for _ in 1..threads.min(MAX_THREADS).min(statements.len()) {
            // The stack of the thread rustc expands macros in.
            let _ = std::thread::Builder::new()
                .stack_size(8 << 20)
                .spawn_scoped(scope, work);
        }
        work();
    });

    let config = RecordedConfig::of(&resolved);
    for (roles, statement, checked) in found.into_inner().expect("no thread panics holding it") {
        let text = statement.text.clone();
        match checked {
            Checked::Query(query) => record.query(name, &config, roles, text, query),
            Checked::CopyIn(target) => record.copy_in(name, &config, roles, text, target),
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
