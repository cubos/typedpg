//! Parsing and orchestration for the `sql!` proc macro.
//!
//! Parses the macro input, builds a cached [`PgCatalog`] from migrations,
//! runs static analysis, and generates typed Rust code.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::file_stamp::{Stamp, StampedCache};

use proc_macro2::{Span, TokenStream};
use syn::parse::{Parse, ParseStream};
use syn::{Expr, Ident, LitStr, Token};
use typedpg_analyzer::PgCatalog;

use crate::codegen::{self, ParamAssignment};

// ---------------------------------------------------------------------------
// PgCatalog caching
// ---------------------------------------------------------------------------

struct CachedPgCatalog {
    /// The catalog, or how building it failed: a broken migration is
    /// reported in full by the first `sql!` that builds the catalog, and
    /// in one line by the others (see [`get_or_build_pg_catalog`]).
    catalog: Result<PgCatalog, CatalogFailure>,
    /// Cache key: migration hash.
    migration_hash: String,
    /// Cache key: the runner's `use_transaction` setting.
    use_transaction: bool,
    /// The catalog with each set of analysis settings applied, shared by
    /// the queries analyzed with them: cloning a catalog costs far more
    /// than analyzing a query (the seed's thousands of rows).
    configured: Vec<(AnalysisSettings, Rc<PgCatalog>)>,
}

/// The settings of a database that the analysis reads from its catalog.
#[derive(PartialEq)]
struct AnalysisSettings {
    /// The types whose parameters are finite.
    finite: Vec<typedpg_core::QualifiedName>,
    simplify: typedpg_analyzer::SimplifyOptions,
}

/// How many catalogs [`CACHED_PG_CATALOG`] keeps: a crate whose `sql!`s use
/// several databases (`db = …`) analyzes each against its own, in any
/// order, and a long-lived macro server (an IDE's) serves several crates.
/// The least recently used one goes first.
pub(crate) const CACHED_CATALOGS: usize = 4;

thread_local! {
    /// The catalogs built, the most recently used last.
    static CACHED_PG_CATALOG: RefCell<Vec<CachedPgCatalog>> = const { RefCell::new(Vec::new()) };
}

/// A migration the catalog could not be built past.
#[derive(Clone)]
struct CatalogFailure {
    /// The full diagnostic: the statement's message, `--> file:line:col`,
    /// the snippet.
    full: String,
    /// The message's first line, for the one-line repeat.
    summary: String,
    /// The migration's path, as shown in the diagnostic.
    filename: String,
}

/// Build (or retrieve from cache) a [`PgCatalog`] from migration files,
/// with `settings` applied. `use_transaction` is the migration runner's
/// setting: whether it wraps each migration in a transaction.
///
/// A migration that fails fails every `sql!` of the crate. The first one
/// to build the catalog reports the full diagnostic; the cached failure
/// makes the others report a one-line summary — the same snippet at every
/// query of the crate would bury everything else.
fn get_or_build_pg_catalog(
    migrations_dirs: &[&Path],
    migration_hash: &str,
    use_transaction: bool,
    settings: AnalysisSettings,
) -> Result<Rc<PgCatalog>, syn::Error> {
    CACHED_PG_CATALOG.with(|cell| {
        let mut cache = cell.borrow_mut();
        let found = cache.iter().position(|c| {
            c.migration_hash == migration_hash && c.use_transaction == use_transaction
        });
        let mut cached = match found {
            Some(i) => {
                let cached = cache.remove(i);
                if let Err(failure) = &cached.catalog {
                    let error = syn::Error::new(
                        Span::call_site(),
                        format!(
                            "migration {} failed: {} (reported in full at the first sql! of \
                             this crate)",
                            failure.filename, failure.summary
                        ),
                    );
                    cache.push(cached);
                    return Err(error);
                }
                cached
            }
            None => {
                let catalog = build_pg_catalog(migrations_dirs, use_transaction)?;
                let failure = catalog.as_ref().err().map(|f| f.full.clone());
                if cache.len() >= CACHED_CATALOGS {
                    cache.remove(0);
                }
                cache.push(CachedPgCatalog {
                    catalog,
                    migration_hash: migration_hash.to_string(),
                    use_transaction,
                    configured: Vec::new(),
                });
                if let Some(full) = failure {
                    return Err(syn::Error::new(Span::call_site(), full));
                }
                cache.pop().expect("just pushed")
            }
        };
        let result = match cached.configured.iter().find(|(s, _)| *s == settings) {
            Some((_, catalog)) => Ok(Rc::clone(catalog)),
            None => {
                let Ok(base) = &cached.catalog else {
                    unreachable!("a failed build returned above")
                };
                let mut catalog = base.clone();
                match catalog.assume_finite_parameters(&settings.finite) {
                    Ok(()) => {
                        catalog.set_simplify_options(settings.simplify.clone());
                        let catalog = Rc::new(catalog);
                        cached.configured.push((settings, Rc::clone(&catalog)));
                        Ok(catalog)
                    }
                    Err(e) => Err(syn::Error::new(Span::call_site(), e)),
                }
            }
        };
        cache.push(cached);
        result
    })
}

/// The catalog the migrations in `migrations_dirs` build, or the failure of
/// the first one that fails.
fn build_pg_catalog(
    migrations_dirs: &[&Path],
    use_transaction: bool,
) -> Result<Result<PgCatalog, CatalogFailure>, syn::Error> {
    let migrations = collect_migration_files(migrations_dirs)?;
    let mut catalog = PgCatalog::new().map_err(|e| {
        syn::Error::new(
            Span::call_site(),
            format!("failed to load embedded PG catalog seed: {e}"),
        )
    })?;
    catalog.set_migrations_use_transaction(use_transaction);
    for (filename, sql) in &migrations {
        if let Err(e) = catalog.apply_migration(filename, sql) {
            let full = e.to_string();
            let summary = full.lines().next().unwrap_or_default().to_owned();
            return Ok(Err(CatalogFailure {
                full,
                summary,
                filename: filename.clone(),
            }));
        }
    }
    Ok(Ok(catalog))
}

/// Collect all migration SQL files from the given directories.
///
/// Returns `(path, content)` pairs sorted by file name (whatever the
/// directory), `path` in the form diagnostics show.
fn collect_migration_files(dirs: &[&Path]) -> Result<Vec<(String, String)>, syn::Error> {
    let mut files = Vec::new();

    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let entries = std::fs::read_dir(dir).map_err(|e| {
            syn::Error::new(
                Span::call_site(),
                format!("failed to read migrations dir '{}': {e}", dir.display()),
            )
        })?;
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            let name = path.to_string_lossy().to_string();
            if name.ends_with(".sql") && !name.ends_with(".down.sql") {
                // Shown in diagnostics (`--> migrations/0002_more.sql:9:12`):
                // the path from the crate root when it is under it, as
                // rustc's own paths are.
                let filename = display_path(&path);
                // A file edited on Windows starts with a BOM, which the
                // parser rejects as a syntax error.
                let content = typedpg_core::migration_marker::strip_bom(
                    &std::fs::read_to_string(&path).map_err(|e| {
                        syn::Error::new(
                            Span::call_site(),
                            format!("failed to read migration '{}': {e}", path.display()),
                        )
                    })?,
                )
                .to_owned();
                files.push((entry.file_name(), filename, content));
            }
        }
    }

    // The migrations are applied in the order the runner applies them: by
    // their numeric prefix, not by their name.
    files.sort_by(|a, b| {
        typedpg_core::migrations::compare_migration_names(
            &a.0.to_string_lossy(),
            &b.0.to_string_lossy(),
        )
    });
    Ok(files
        .into_iter()
        .map(|(_, path, sql)| (path, sql))
        .collect())
}

/// `path` relative to the crate being compiled when it is under it — the
/// form rustc prints its own source paths in — else as configured.
fn display_path(path: &Path) -> String {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let shown = path
        .strip_prefix(&manifest_dir)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned();
    shown.strip_prefix("./").map(str::to_owned).unwrap_or(shown)
}

// ---------------------------------------------------------------------------
// Macro input parsing
// ---------------------------------------------------------------------------

/// Parsed representation of `sql!([db = name,] [role = "role",] executor, "SQL", param = value, ...)`.
pub struct QueryInput {
    pub db_name: Option<Ident>,
    /// The role this statement is checked against, replacing the database's
    /// configured `roles` (a prefix, like `db = name`).
    pub role: Option<LitStr>,
    pub executor: Expr,
    pub sql: LitStr,
    pub assignments: Vec<ParamAssignment>,
    /// The span of each assignment's name, parallel to `assignments`.
    pub assignment_spans: Vec<Span>,
}

/// The optional `db = <name>,` and `role = "<role>",` prefixes of `sql!`
/// and `copy_in!`, in either order. Both are prefixes — a suffix would
/// clash with `sql!`'s named parameters (`name = value`).
pub(crate) fn parse_prefixes(input: ParseStream) -> syn::Result<(Option<Ident>, Option<LitStr>)> {
    let mut db_name = None;
    let mut role = None;
    loop {
        if !input.peek(Ident) {
            break;
        }
        let fork = input.fork();
        let ident: Ident = fork.parse()?;
        if !fork.peek(Token![=]) {
            break;
        }
        match ident.to_string().as_str() {
            "db" => {
                // Consume from the real stream.
                let _: Ident = input.parse()?;
                input.parse::<Token![=]>()?;
                let name: Ident = input.parse()?;
                input.parse::<Token![,]>()?;
                if db_name.replace(name).is_some() {
                    return Err(syn::Error::new(
                        ident.span(),
                        "duplicate `db = <name>` prefix: the database is chosen once",
                    ));
                }
            }
            "role" => {
                let _: Ident = input.parse()?;
                input.parse::<Token![=]>()?;
                let value: LitStr = input.parse()?;
                input.parse::<Token![,]>()?;
                if role.replace(value).is_some() {
                    return Err(syn::Error::new(
                        ident.span(),
                        "duplicate `role = \"<role>\"` prefix: the role is chosen once",
                    ));
                }
            }
            _ => break,
        }
    }
    Ok((db_name, role))
}

impl Parse for QueryInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let (db_name, role) = parse_prefixes(input)?;
        let executor: Expr = input.parse()?;
        input.parse::<Token![,]>()?;
        let sql: LitStr = input.parse()?;

        let mut assignments = Vec::new();
        let mut assignment_spans = Vec::new();
        while input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            let name: Ident = input.parse()?;
            assignment_spans.push(name.span());
            if input.peek(Token![=]) {
                input.parse::<Token![=]>()?;
                let expr: Expr = input.parse()?;
                assignments.push(ParamAssignment {
                    name: name.to_string(),
                    expr: Some(expr),
                });
            } else {
                assignments.push(ParamAssignment {
                    name: name.to_string(),
                    expr: None,
                });
            }
        }

        Ok(Self {
            db_name,
            role,
            executor,
            sql,
            assignments,
            assignment_spans,
        })
    }
}

// ---------------------------------------------------------------------------
// Orchestration
// ---------------------------------------------------------------------------

/// Parse a Rust string literal preserving line continuations as newlines.
///
/// Rust's normal string processing collapses `\<newline><leading_ws>` to
/// nothing — so a SQL literal written across multiple source lines arrives
/// at the analyzer as one long line, and diagnostic snippets can't show
/// the user's original layout. Here we keep the line break (emitting a
/// real `\n`) and let the leading whitespace flow through, so the snippet
/// renders the SQL the way it was written.
///
/// This text is for diagnostics only: the statement analyzed and sent is
/// the literal's value, as Rust defines it. A continuation inside a SQL
/// string or comment, or between two tokens it joins, changes what the SQL
/// means (`'a\<newline>  b'` is `'ab'`).
///
/// All other Rust escapes (`\n`, `\t`, `\x{..}`, `\u{..}`, …) follow the
/// usual rules. Raw strings (`r"…"`, `r#"…"#`) pass through unchanged
/// because they have no escapes to begin with.
fn parse_sql_literal_preserving_linebreaks(lit: &LitStr) -> String {
    let raw = lit.token().to_string();
    let bytes = raw.as_bytes();
    // Detect a raw-string prefix (`r"…"` or `r#…"…"#…`). Those have no
    // escapes — fall through to LitStr::value().
    if bytes.first() == Some(&b'r') {
        return lit.value();
    }
    // Regular string: strip surrounding `"` and process escapes.
    let inner = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
    let Some(inner) = inner else {
        return lit.value();
    };

    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\n') => {
                // Line continuation. Rust would discard the newline and any
                // leading whitespace on the next line; we keep the newline
                // and let the whitespace flow so the original layout
                // survives in the SQL.
                out.push('\n');
            }
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some('\'') => out.push('\''),
            Some('"') => out.push('"'),
            Some('0') => out.push('\0'),
            Some('x') => {
                let hi = chars.next().unwrap_or('0');
                let lo = chars.next().unwrap_or('0');
                let h: String = [hi, lo].iter().collect();
                if let Ok(n) = u8::from_str_radix(&h, 16) {
                    out.push(n as char);
                }
            }
            Some('u') if chars.peek() == Some(&'{') => {
                chars.next();
                let mut hex = String::new();
                for p in chars.by_ref() {
                    if p == '}' {
                        break;
                    }
                    hex.push(p);
                }
                if let Ok(cp) = u32::from_str_radix(&hex, 16)
                    && let Some(c) = char::from_u32(cp)
                {
                    out.push(c);
                }
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

thread_local! {
    /// The configs read, each under its `Cargo.toml`'s path with the file's
    /// stamp: every `sql!` of a crate reads the same one, and parsing it
    /// again at each one costs about a millisecond in an unoptimized macro
    /// (a second over a thousand queries). As many as [`CACHED_CATALOGS`]: a
    /// macro server serves several crates.
    static CONFIGS: RefCell<StampedCache<PathBuf, Rc<typedpg_core::config::Config>>> =
        const { RefCell::new(StampedCache::new(CACHED_CATALOGS)) };
}

/// The project's `[package.metadata.typedpg]` config.
pub(crate) fn load_config() -> Result<Rc<typedpg_core::config::Config>, syn::Error> {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").map_err(|_| {
        syn::Error::new(
            Span::call_site(),
            "CARGO_MANIFEST_DIR not set — are you running inside cargo build?",
        )
    })?;
    config_at(
        &Path::new(&manifest_dir).join("Cargo.toml"),
        std::time::SystemTime::now(),
    )
}

/// The config of the `Cargo.toml` at `cargo_toml_path`, read from `read_at`
/// on: the one read before while the file's stamp does not change.
fn config_at(
    cargo_toml_path: &Path,
    read_at: std::time::SystemTime,
) -> Result<Rc<typedpg_core::config::Config>, syn::Error> {
    // Without a stamp the file cannot be read either: `from_cargo_toml`
    // reports why.
    let stamp = Stamp::of(cargo_toml_path).ok();
    let key = cargo_toml_path.to_path_buf();
    if let Some(stamp) = &stamp
        && let Some(config) =
            CONFIGS.with(|cache| cache.borrow_mut().get(&key, std::slice::from_ref(stamp)))
    {
        return Ok(config);
    }
    let config = Rc::new(
        typedpg_core::config::Config::from_cargo_toml(cargo_toml_path).map_err(|e| {
            syn::Error::new(Span::call_site(), format!("failed to load config: {e}"))
        })?,
    );
    if let Some(stamp) = stamp {
        CONFIGS.with(|cache| {
            cache
                .borrow_mut()
                .insert(key, vec![stamp], Rc::clone(&config), read_at)
        });
    }
    Ok(config)
}

/// The catalog a database's migrations build, and what to tell the user
/// about how it was built.
pub(crate) struct BuiltCatalog<'c> {
    /// Shared with the other queries of the database (see
    /// [`get_or_build_pg_catalog`]).
    pub catalog: Rc<PgCatalog>,
    pub resolved: typedpg_core::config::ResolvedConfig<'c>,
    /// Set when a configured migrations directory does not exist — a
    /// missing directory counts as no migrations, so a typo in the path
    /// shows up as every table being missing. Appended to analysis errors.
    pub missing_dirs_note: Option<String>,
    /// The migration files the analysis reads, so that the generated code
    /// can record them as dependencies: a change to one must re-run the
    /// analysis (see [`tracked_migrations`]).
    pub tracked_migrations: Vec<PathBuf>,
}

impl BuiltCatalog<'_> {
    /// `error` with the [`Self::missing_dirs_note`], if any.
    pub(crate) fn annotate(&self, error: String) -> String {
        match &self.missing_dirs_note {
            Some(note) => format!("{}\n  note: {note}", error.trim_end()),
            None => error,
        }
    }
}

/// The database `db_name` names (the default one without it) and the
/// catalog its migrations build.
pub(crate) fn catalog_for<'c>(
    config: &'c typedpg_core::config::Config,
    db_name: Option<&Ident>,
) -> Result<BuiltCatalog<'c>, syn::Error> {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let manifest_path = Path::new(&manifest_dir);
    let db_name_str = db_name.map(|i| i.to_string());
    let resolved = config.resolve(db_name_str.as_deref()).map_err(|e| {
        syn::Error::new(
            db_name.map(|i| i.span()).unwrap_or(Span::call_site()),
            e.to_string(),
        )
    })?;

    // Build (or reuse cached) PgCatalog from migrations.
    let migrations_dir = resolved.migrations_dir(manifest_path);
    let extra_dirs = resolved.extra_migrations_dirs(manifest_path);
    let mut all_dirs: Vec<&Path> = vec![migrations_dir.as_path()];
    all_dirs.extend(extra_dirs.iter().map(|p| p.as_path()));

    let migration_hash = crate::migrations_hash::hash_migrations_dirs(&all_dirs).map_err(|e| {
        syn::Error::new(Span::call_site(), format!("failed to hash migrations: {e}"))
    })?;

    // A parameter bound from a chrono date or timestamp is never infinite.
    let finite: Vec<typedpg_core::QualifiedName> = typedpg_core::config::FINITE_PARAMETER_TYPES
        .iter()
        .map(|t| typedpg_core::QualifiedName::new("pg_catalog", *t))
        .filter(|q| !resolved.types.contains_key(q))
        .collect();
    // The selected database's runner setting, not the top-level one.
    let catalog = get_or_build_pg_catalog(
        &all_dirs,
        &migration_hash,
        resolved.migrations_use_transaction(),
        AnalysisSettings {
            finite,
            simplify: typedpg_analyzer::SimplifyOptions::from_config(&resolved.simplify),
        },
    )?;
    let missing: Vec<String> = all_dirs
        .iter()
        .filter(|d| !d.is_dir())
        .map(|d| format!("'{}'", display_path(d)))
        .collect();
    let section = match &db_name_str {
        Some(name) => format!("[package.metadata.typedpg.databases.{name}.database]"),
        None => "[package.metadata.typedpg.database]".to_owned(),
    };
    let missing_dirs_note = (!missing.is_empty()).then(|| {
        format!(
            "no migrations were loaded from {}: the directory does not exist (see {section} \
             in Cargo.toml)",
            missing.join(", ")
        )
    });
    Ok(BuiltCatalog {
        catalog,
        resolved,
        missing_dirs_note,
        tracked_migrations: migration_file_paths(&all_dirs),
    })
}

/// The migration files the analysis reads, sorted.
///
/// The generated code records them as dependencies (`include_str!`), so
/// that a change to one re-runs the analysis: the macro reads them at
/// expansion time, and Cargo would otherwise never learn the crate
/// depends on them — leaving the analysis frozen at the schema of the
/// last build.
pub(crate) fn migration_file_paths(dirs: &[&Path]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            let name = path.to_string_lossy();
            // The down migrations do not change the schema the analysis
            // sees; the runtime reads them from disk.
            if name.ends_with(".sql") && !name.ends_with(".down.sql") {
                paths.push(path);
            }
        }
    }
    paths.sort();
    paths
}

/// The `include_str!` items that record the migration files as
/// dependencies of the generated code.
///
/// The items are anonymous constants, so the migrations' contents do not
/// end up in the binary — only the dependency Cargo needs does. They do
/// land in the crate's metadata, though, so they are emitted once per
/// crate: every query would otherwise carry a copy of the migrations. Each
/// path is named relative to the crate (see [`crate::include_path`]), so
/// the expansion does not change with the checkout.
pub(crate) fn tracked_migrations_items(paths: &[PathBuf]) -> Vec<TokenStream> {
    // The crates whose migrations are already recorded: the macro server
    // serves every crate of a build, so the set is keyed by the crate.
    let mut tracked = TRACKED.lock().unwrap_or_else(|e| e.into_inner());
    let Some(crate_dir) = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from) else {
        // No crate to key on: record them every time.
        return items(paths, None);
    };
    if !tracked.insert(crate_dir.clone()) {
        return Vec::new();
    }
    items(paths, Some(&crate_dir))
}

/// The crates whose migrations are already recorded as dependencies.
static TRACKED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// The `include_str!` items for each path, relative to `manifest_dir`.
fn items(paths: &[PathBuf], manifest_dir: Option<&Path>) -> Vec<TokenStream> {
    paths
        .iter()
        // A path that is not UTF-8 cannot be written as a literal: the
        // dependency is not recorded, but the analysis still reads the file.
        .filter(|path| path.to_str().is_some())
        .map(|path| {
            let include = match manifest_dir {
                Some(dir) => crate::include_path::include_str(path, dir),
                // Without a crate to resolve against, keep the spelling the
                // analysis read: the dependency is still recorded.
                None => {
                    let literal = syn::LitStr::new(&path.to_string_lossy(), Span::call_site());
                    quote::quote! { ::core::include_str!(#literal) }
                }
            };
            quote::quote! { const _: &str = #include; }
        })
        .collect()
}

/// Analyze `sql_str`, the statement of `input`, as the roles it runs as.
fn analyze_statement(
    built: &BuiltCatalog<'_>,
    input: &QueryInput,
    sql_str: &str,
) -> Result<typedpg_analyzer::AnalyzedQuery, syn::Error> {
    // Analyze the SQL (lex + type inference in one pass).
    //
    // The role the statement runs as, or the database's configured ones. A
    // call-site role replaces them for this statement. The generated code is
    // built from the analysis as that role: its search path decides what an
    // unqualified name means, and so the types of the columns and
    // parameters. Only without roles is the plain analysis (the schema
    // owner's) the one generated from.
    let resolved = &built.resolved;
    let roles: Vec<String> = match &input.role {
        Some(role) => vec![role.value()],
        None => resolved.roles().to_vec(),
    };
    if roles.is_empty() {
        built
            .catalog
            .analyze(sql_str)
            .map_err(|e| syn::Error::new(input.sql.span(), built.annotate(e.to_string())))
    } else {
        let mut analyses = Vec::with_capacity(roles.len());
        for role in &roles {
            match built.catalog.analyze_as(sql_str, role) {
                Ok(analysis) => analyses.push((role.clone(), analysis)),
                // A role the call site names and the migrations don't create
                // is reported at the role literal: it is the token that names
                // the missing role. Everything else is about the statement.
                Err(e) => {
                    let span = match &input.role {
                        Some(literal) if !built.catalog.role_exists(role) => literal.span(),
                        _ => input.sql.span(),
                    };
                    return Err(syn::Error::new(span, built.annotate(e.to_string())));
                }
            }
        }
        // One analysis is generated from, so every role must resolve the
        // statement to the same types. A difference means the roles'
        // search paths resolve an unqualified name to different objects.
        let (first_role, first) = &analyses[0];
        for (role, analysis) in &analyses[1..] {
            if let Some(difference) = typedpg_analyzer::first_difference(first, analysis) {
                return Err(syn::Error::new(
                    input.sql.span(),
                    built.annotate(difference.message(first_role, role)),
                ));
            }
        }
        Ok(analyses.remove(0).1)
    }
}

/// `error`, the analysis error of `sql`, with its snippet laid out the way
/// the literal is written: a literal continued across lines (`\` at the
/// end of a line) is analyzed again with its line breaks kept, and that
/// rendering is reported when it is the same error.
fn with_source_layout(
    error: syn::Error,
    built: &BuiltCatalog<'_>,
    input: &QueryInput,
    sql: &str,
) -> syn::Error {
    let layout = parse_sql_literal_preserving_linebreaks(&input.sql);
    if layout == sql {
        return error;
    }
    let message = error.to_string();
    match analyze_statement(built, input, &layout) {
        Err(laid_out) if laid_out.to_string().lines().next() == message.lines().next() => {
            syn::Error::new(error.span(), laid_out.to_string())
        }
        _ => error,
    }
}

/// Execute the full `sql!` pipeline and return the generated `TokenStream`.
pub fn expand(input: QueryInput) -> Result<proc_macro2::TokenStream, syn::Error> {
    // The statement is the literal's value, as Rust defines it.
    let sql_str = input.sql.value();
    let config = load_config()?;
    let built = catalog_for(&config, input.db_name.as_ref())?;
    let resolved = &built.resolved;

    let analyzed = match analyze_statement(&built, &input, &sql_str) {
        Ok(analyzed) => analyzed,
        Err(error) => return Err(with_source_layout(error, &built, &input, &sql_str)),
    };

    // A native `$1` placeholder is a valid PG parameter, but it has no name
    // an argument could bind to.
    if let Some(p) = analyzed
        .params
        .iter()
        .find(|p| p.name.starts_with(|c: char| c.is_ascii_digit()))
    {
        return Err(syn::Error::new(
            input.sql.span(),
            format!(
                "positional placeholder `${}` is not supported in sql!: name the parameter \
                 (e.g. `$id`) so it can be bound",
                p.name
            ),
        ));
    }

    // An argument binds its parameter once: a second one would be ignored.
    for (i, (assignment, span)) in input
        .assignments
        .iter()
        .zip(&input.assignment_spans)
        .enumerate()
    {
        if input.assignments[..i]
            .iter()
            .any(|a| a.name == assignment.name)
        {
            return Err(syn::Error::new(
                *span,
                format!(
                    "parameter `{}` is bound more than once: an argument binds its parameter \
                     once",
                    assignment.name
                ),
            ));
        }
    }

    // 4. Validate that all assignments match SQL params/spreads.
    for (assignment, span) in input.assignments.iter().zip(&input.assignment_spans) {
        if !analyzed.params.iter().any(|p| p.name == assignment.name)
            && !analyzed.spreads.iter().any(|s| s.name == assignment.name)
        {
            let available: Vec<String> = analyzed
                .params
                .iter()
                .map(|p| format!("${}", p.name))
                .chain(analyzed.spreads.iter().map(|s| format!("$..{}", s.name)))
                .collect();
            let available_str = if available.is_empty() {
                "none".to_string()
            } else {
                available.join(", ")
            };
            // The names an argument can bind; the closest is suggested.
            let names = analyzed
                .params
                .iter()
                .map(|p| p.name.as_str())
                .chain(analyzed.spreads.iter().map(|s| s.name.as_str()));
            let suggestion = typedpg_analyzer::suggest_similar(&assignment.name, names)
                .map(|s| {
                    let sigil = if analyzed.spreads.iter().any(|sp| sp.name == s) {
                        "$.."
                    } else {
                        "$"
                    };
                    format!("\n  help: did you mean `{s}`, the SQL's `{sigil}{s}`?")
                })
                .unwrap_or_default();
            return Err(syn::Error::new(
                *span,
                format!(
                    "unknown parameter `{}` — not found in SQL. Available parameters: \
                     {available_str}{suggestion}",
                    assignment.name,
                ),
            ));
        }
    }

    // 5. Validate spread constraints: field names must be unique within each spread.
    for spread in &analyzed.spreads {
        let mut seen = std::collections::HashSet::new();
        for field in &spread.fields {
            if !seen.insert(field.name.as_str()) {
                return Err(syn::Error::new(
                    input.sql.span(),
                    format!(
                        "duplicate field '{}' in $..{} spread",
                        field.name, spread.name,
                    ),
                ));
            }
        }
    }

    // 6. Generate typed Rust code.
    let generated = codegen::generate(
        &analyzed,
        &built.catalog,
        resolved,
        &input.executor,
        &input.assignments,
    )?;

    // Cargo must know the crate depends on the migration files: the macro
    // reads them at expansion time, so without this a change to one would
    // leave the analysis frozen at the schema of the last build. The
    // `include_str!` records the dependency, the way `embed_migrations!`
    // does — and its contents stay out of the binary.
    let tracked = tracked_migrations_items(&built.tracked_migrations);

    Ok(quote::quote! {{
        #(#tracked)*
        #generated
    }})
}

#[cfg(test)]
mod catalog_tests {
    use std::rc::Rc;

    use super::{AnalysisSettings, get_or_build_pg_catalog};

    fn settings() -> AnalysisSettings {
        AnalysisSettings {
            finite: Vec::new(),
            simplify: typedpg_analyzer::SimplifyOptions::default(),
        }
    }

    /// Every query of a database shares one catalog, even when the queries
    /// of two databases alternate: cloning or rebuilding the catalog per
    /// query cost more than analyzing it.
    #[test]
    fn queries_share_the_catalog_across_databases() {
        let a = tempfile::tempdir().unwrap();
        std::fs::write(a.path().join("0001_a.sql"), "CREATE TABLE a ();").unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::write(b.path().join("0001_b.sql"), "CREATE TABLE b ();").unwrap();
        let first_a = get_or_build_pg_catalog(&[a.path()], "share-a", true, settings()).unwrap();
        let first_b = get_or_build_pg_catalog(&[b.path()], "share-b", true, settings()).unwrap();
        let again_a = get_or_build_pg_catalog(&[a.path()], "share-a", true, settings()).unwrap();
        let again_b = get_or_build_pg_catalog(&[b.path()], "share-b", true, settings()).unwrap();
        assert!(Rc::ptr_eq(&first_a, &again_a));
        assert!(Rc::ptr_eq(&first_b, &again_b));
        assert!(!Rc::ptr_eq(&first_a, &first_b));

        // Other settings: the same migrations, configured apart.
        let no_simplify = AnalysisSettings {
            simplify: typedpg_analyzer::SimplifyOptions {
                enabled: false,
                ..typedpg_analyzer::SimplifyOptions::default()
            },
            ..settings()
        };
        let other = get_or_build_pg_catalog(&[a.path()], "share-a", true, no_simplify).unwrap();
        assert!(!Rc::ptr_eq(&first_a, &other));
    }

    /// Every `sql!` reads the same `Cargo.toml`: it is parsed again only
    /// when it changes, and each crate's is kept.
    #[test]
    fn the_config_is_read_again_when_cargo_toml_changes() {
        use std::time::{Duration, SystemTime};
        // Late enough for every file written here to be settled.
        let later = || SystemTime::now() + Duration::from_secs(3600);
        let manifest = |table: &str| {
            format!(
                "[package]\nname = \"x\"\n[package.metadata.typedpg.migrations]\ntable = \"{table}\"\n"
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Cargo.toml");
        std::fs::write(&path, manifest("public.aa")).unwrap();
        let first = super::config_at(&path, later()).unwrap();
        assert!(Rc::ptr_eq(
            &first,
            &super::config_at(&path, later()).unwrap()
        ));

        // Another crate's is kept beside it.
        let other_dir = tempfile::tempdir().unwrap();
        let other = other_dir.path().join("Cargo.toml");
        std::fs::write(&other, manifest("public.zz")).unwrap();
        let second = super::config_at(&other, later()).unwrap();
        assert_eq!(second.migrations.table, "public.zz");
        assert!(Rc::ptr_eq(
            &first,
            &super::config_at(&path, later()).unwrap()
        ));
        assert!(Rc::ptr_eq(
            &second,
            &super::config_at(&other, later()).unwrap()
        ));

        // Same length, new content.
        std::fs::write(&path, manifest("public.bb")).unwrap();
        let edited = super::config_at(&path, later()).unwrap();
        assert_eq!(edited.migrations.table, "public.bb");

        // Read just after a change: not kept.
        std::fs::write(&path, manifest("public.cc")).unwrap();
        let now = super::config_at(&path, SystemTime::now()).unwrap();
        assert!(!Rc::ptr_eq(
            &now,
            &super::config_at(&path, SystemTime::now()).unwrap()
        ));
    }

    /// The macro reads the migrations at expansion time, so Cargo must
    /// learn the crate depends on them: without that, a change to one
    /// leaves the analysis frozen at the schema of the last build.
    #[test]
    fn the_migration_files_are_recorded_as_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("0001_a.sql"), "CREATE TABLE a ();").unwrap();
        std::fs::write(dir.path().join("0002_b.sql"), "CREATE TABLE b ();").unwrap();
        // The down migrations do not change the schema the analysis sees.
        std::fs::write(dir.path().join("0002_b.down.sql"), "DROP TABLE b;").unwrap();

        let paths = super::migration_file_paths(&[dir.path()]);
        assert_eq!(
            paths
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["0001_a.sql", "0002_b.sql"]
        );

        let items = super::tracked_migrations_items(&paths);
        assert_eq!(items.len(), 2);
        let text: String = items.iter().map(|i| i.to_string()).collect();
        assert!(text.contains("include_str"), "{text}");
        assert!(text.contains("0001_a.sql"), "{text}");
        // An anonymous constant: the migrations' contents stay out of the
        // binary.
        assert!(text.contains("const _"), "{text}");
    }

    /// The dependency items are part of the crate's expansion, so they must
    /// not name the checkout either: the same crate in two worktrees has to
    /// expand to the same tokens.
    #[test]
    fn the_dependency_items_name_the_migrations_relative_to_the_crate() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("0001_a.sql"), "CREATE TABLE a ();").unwrap();
        let paths = super::migration_file_paths(&[dir.path()]);

        let text: String = super::items(&paths, Some(dir.path()))
            .iter()
            .map(|i| i.to_string())
            .collect();
        assert!(!text.contains(&dir.path().display().to_string()), "{text}");
        assert!(text.contains("CARGO_MANIFEST_DIR"), "{text}");
        assert!(text.contains("0001_a.sql"), "{text}");
        assert!(text.contains("const _"), "{text}");
    }

    #[test]
    fn a_failing_migration_is_reported_in_full_once() {
        let dir = std::env::temp_dir().join(format!(
            "typedpg-macros-failing-migration-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("0001_init.sql"), "CREATE TABLE t (id int);\n").unwrap();
        std::fs::write(
            dir.join("0002_view.sql"),
            "CREATE VIEW v AS\n    SELECT idd FROM t;\n",
        )
        .unwrap();
        let first = get_or_build_pg_catalog(&[dir.as_path()], "failing", true, settings())
            .err()
            .expect("the migration fails")
            .to_string();
        let second = get_or_build_pg_catalog(&[dir.as_path()], "failing", true, settings())
            .err()
            .expect("the failure is cached")
            .to_string();
        std::fs::remove_dir_all(&dir).unwrap();

        let path = dir.join("0002_view.sql").display().to_string();
        assert_eq!(
            first,
            format!(
                "column \"idd\" does not exist (while analyzing view 'public.v')
  --> {path}:2:12
  ╭────
2 │     SELECT idd FROM t;
  ·            ─┬─
  ·             ╰─ column does not exist
  ╰────
  help: Perhaps you meant to reference the column \"t.id\"."
            )
        );
        assert_eq!(
            second,
            format!(
                "migration {path} failed: column \"idd\" does not exist (while analyzing view \
                 'public.v') (reported in full at the first sql! of this crate)"
            )
        );
    }
}

#[cfg(test)]
mod input_tests {
    use super::QueryInput;

    fn parse(src: &str) -> syn::Result<QueryInput> {
        syn::parse_str(src)
    }

    #[test]
    fn parses_db_and_role_prefixes_in_either_order() {
        let input = parse(r#"db = analytics, role = "app_role", db, "SELECT 1""#).unwrap();
        assert_eq!(input.db_name.unwrap().to_string(), "analytics");
        assert_eq!(input.role.unwrap().value(), "app_role");

        let input = parse(r#"role = "app_role", db = analytics, db, "SELECT 1""#).unwrap();
        assert_eq!(input.db_name.unwrap().to_string(), "analytics");
        assert_eq!(input.role.unwrap().value(), "app_role");

        let input = parse(r#"role = "app_role", db, "SELECT 1""#).unwrap();
        assert!(input.db_name.is_none());
        assert_eq!(input.role.unwrap().value(), "app_role");
    }

    #[test]
    fn the_role_is_a_string_literal() {
        assert!(parse(r#"role = 42, db, "SELECT 1""#).is_err());
        assert!(parse(r#"role = app_role, db, "SELECT 1""#).is_err());
    }

    /// `role` after the SQL is a named parameter, not the prefix.
    #[test]
    fn a_role_named_parameter_still_binds() {
        let input = parse(r#"db, "SELECT $role", role = "app_role""#).unwrap();
        assert!(input.role.is_none());
        assert_eq!(input.assignments.len(), 1);
        assert_eq!(input.assignments[0].name, "role");
    }

    #[test]
    fn a_prefix_cannot_be_repeated() {
        assert!(parse(r#"db = a, db = b, db, "SELECT 1""#).is_err());
        assert!(parse(r#"role = "a", role = "b", db, "SELECT 1""#).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::parse_sql_literal_preserving_linebreaks;
    use syn::LitStr;

    /// Parse a Rust source fragment as a string literal so tests can express
    /// the *exact* token text — including backslash-newline continuations.
    fn lit(src: &str) -> LitStr {
        syn::parse_str::<LitStr>(src).expect("test input must be a valid Rust string literal")
    }

    #[test]
    fn plain_string_passes_through() {
        let l = lit("\"SELECT 1\"");
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "SELECT 1");
    }

    #[test]
    fn line_continuation_preserved_as_newline() {
        // Source: "foo \\\n   bar"  →  LitStr::value() would give "foo bar"
        //                                we want "foo \n   bar"
        let l = lit("\"foo \\\n   bar\"");
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "foo \n   bar");
    }

    #[test]
    fn multiple_continuations_all_preserved() {
        let l = lit("\"a \\\n b \\\n c\"");
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "a \n b \n c");
    }

    #[test]
    fn continuation_keeps_indentation() {
        // Realistic SQL layout: each line continues with eight spaces.
        let l = lit("\"SELECT id \\\n        FROM users\"");
        assert_eq!(
            parse_sql_literal_preserving_linebreaks(&l),
            "SELECT id \n        FROM users",
        );
    }

    #[test]
    fn standard_escape_n_still_works() {
        let l = lit("\"a\\nb\"");
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "a\nb");
    }

    #[test]
    fn standard_escape_t_still_works() {
        let l = lit("\"a\\tb\"");
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "a\tb");
    }

    #[test]
    fn escape_backslash() {
        let l = lit(r#""a\\b""#);
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "a\\b");
    }

    #[test]
    fn escape_double_quote() {
        let l = lit(r#""he said \"hi\"""#);
        assert_eq!(
            parse_sql_literal_preserving_linebreaks(&l),
            "he said \"hi\"",
        );
    }

    #[test]
    fn escape_single_quote() {
        let l = lit(r#""it\'s ok""#);
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "it's ok");
    }

    #[test]
    fn escape_null_byte() {
        let l = lit(r#""a\0b""#);
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "a\0b");
    }

    #[test]
    fn escape_hex_byte() {
        // \x41 = 'A'
        let l = lit(r#""\x41BC""#);
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "ABC");
    }

    #[test]
    fn escape_unicode() {
        // \u{4E2D} = '中'
        let l = lit(r#""\u{4E2D}""#);
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "中");
    }

    #[test]
    fn escape_carriage_return() {
        let l = lit(r#""a\rb""#);
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "a\rb");
    }

    #[test]
    fn raw_string_passes_through_lit_value() {
        // Raw strings have no escapes; backslashes are literal. The
        // function detects this and falls back to LitStr::value().
        let l = lit(r##"r"a\nb""##);
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "a\\nb");
    }

    #[test]
    fn raw_string_with_hashes_passes_through() {
        let l = lit(r###"r#"with "quotes" inside"#"###);
        assert_eq!(
            parse_sql_literal_preserving_linebreaks(&l),
            r#"with "quotes" inside"#,
        );
    }

    #[test]
    fn continuation_at_start_of_line() {
        // Continuation right after the opening quote.
        let l = lit("\"\\\n  hello\"");
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "\n  hello");
    }

    #[test]
    fn continuation_mixed_with_escape_n() {
        // Continuation + an explicit \n on the same line.
        let l = lit("\"a\\nb \\\n  c\"");
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "a\nb \n  c");
    }

    #[test]
    fn empty_string() {
        let l = lit("\"\"");
        assert_eq!(parse_sql_literal_preserving_linebreaks(&l), "");
    }

    #[test]
    fn realistic_multiline_sql_matches_visual_layout() {
        // The kind of literal that originally collapsed onto a single
        // line in the diagnostic snippet (the bug this function fixes).
        let l = lit("\"SELECT id, name \\\n   FROM users \\\n  WHERE id = $id\"");
        assert_eq!(
            parse_sql_literal_preserving_linebreaks(&l),
            "SELECT id, name \n   FROM users \n  WHERE id = $id",
        );
    }
}
