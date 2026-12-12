//! `cargo typedpg lint`: the same report as the TypeScript CLI's
//! `typedpg lint`, built from the `sql!` and `copy_in!` invocations of a
//! Rust crate and the migrations its `[package.metadata.typedpg]` config
//! names — or of every crate of a Cargo workspace (`--workspace`,
//! `--package`), building each distinct database once.
//!
//! The migrations are collected exactly as the `sql!` macro collects them
//! (the configured directory's files are reported, the extra directories'
//! are applied but not reported), so the catalog a query is analyzed
//! against is the one it was compiled against. Every configured database is
//! linted, whether or not a query names it.
//!
//! A run goes in three phases: each distinct database's migrations are
//! linted on a thread of its own (crates whose databases resolve to the
//! same migrations, applied and linted the same way, share one), while
//! every crate's sources are scanned; then every crate's statements are
//! analyzed across the machine's cores against the catalog of the database
//! they name; then the report is assembled. One crate alone goes through
//! the same code, as a workspace of one.

mod bindings;
mod labels;
mod scan;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use typedpg_analyzer::PgCatalog;
use typedpg_core::QualifiedName;
use typedpg_core::config::{Config, FINITE_PARAMETER_TYPES, WorkspaceLint};
use typedpg_core::migrations::compare_migration_names;
use typedpg_lint::parallel;
use typedpg_lint::report::{
    Entry, Failure, Format, Origin, Position, Report, WorkspaceSummary, position, stderr_colors,
    stdout_colors,
};
use typedpg_lint::{
    Call as LintCall, CallFinding, CallMethod, Decoding, DeployedKind, DeployedQuery, Deployment,
    Finding, IgnoreSet, Language, LintOptions, MigrationFile, MigrationLint, NewSchema, Rule,
    RustLabels, Severity, deployed_query_breakage, lint_migrations, lint_query_called_as,
};

/// The directories under the manifest's directory that hold Rust sources.
const SOURCE_DIRS: &[&str] = &["src", "tests", "examples", "benches"];

/// What a run lints.
#[derive(Debug, Clone, Copy)]
pub enum Target<'a> {
    /// One crate, by its `Cargo.toml`: the report of a crate alone.
    Crate(&'a Path),
    /// The members of a Cargo workspace with typedpg configuration
    /// (`--workspace`), or the members `packages` names (`--package`). The
    /// workspace is the one `manifest` is in (as cargo finds it), else the
    /// current directory's.
    Workspace {
        manifest: Option<&'a Path>,
        packages: &'a [String],
    },
}

/// One `sql!` site, with the file text its offsets are in.
struct Site {
    path: PathBuf,
    file: String,
    db: Option<String>,
    /// The call site's `role = "name"`.
    role: Option<String>,
    sql: String,
    literal: scan::Literal,
    bindings: Vec<scan::Binding>,
    /// The methods called on the query, as the call-site rules read them.
    calls: Vec<scan::Call>,
    /// A use the scan cannot see as a method call: `unused_returning` stays
    /// quiet for the site.
    escapes: bool,
}

/// A finding's fix, pending the `lint.ignore` retain and `--fix`.
struct PendingFix {
    /// The file the edits apply to, as scanned.
    path: PathBuf,
    /// The path the report shows.
    shown: String,
    /// The crate and database of the finding, in a workspace run.
    origin: Option<Origin>,
    /// The scanned file text the edits' offsets are in.
    scanned: String,
    /// File byte ranges and their replacements.
    edits: Vec<(Range<usize>, String)>,
}

/// One `copy_in!` target, with the file text its offsets are in.
struct CopySite {
    path: PathBuf,
    file: String,
    db: Option<String>,
    /// The call site's `role = "name"`.
    role: Option<String>,
    target: String,
    literal: scan::Literal,
}

/// What the sources hold, and the failures reading them already found.
#[derive(Default)]
struct Sources {
    sites: Vec<Site>,
    copies: Vec<CopySite>,
    failures: Vec<Failure>,
}

/// One source file as read and scanned, or why it could not be.
struct ScannedFile {
    path: PathBuf,
    /// Its text, empty when it could not be read.
    file: String,
    /// Its `sql!` and `copy_in!` sites, or the position (none for a read
    /// error) and message of the error that kept it from being scanned.
    scan: Result<scan::Scan, (Option<Position>, String)>,
}

/// A statement's analysis error: its message and byte offset.
type AnalysisError = (String, Option<usize>);

/// A statement's findings or error.
type LintResult = Result<Vec<CallFinding>, AnalysisError>;

/// A COPY target's analysis outcome.
type CopyResult = Result<(), AnalysisError>;

/// The crates a run lints, and where its paths are shown from.
struct Plan {
    /// The workspace root, canonical, in a workspace run: every path the
    /// report shows is relative to it. `None` for a crate alone, whose
    /// paths are relative to its manifest's directory, as written.
    root: Option<PathBuf>,
    /// Each crate: its package name (empty for a crate alone) and its
    /// manifest.
    members: Vec<(String, PathBuf)>,
    /// The workspace members left out for having no typedpg configuration.
    skipped: usize,
}

impl Plan {
    /// The path the report shows for `path`, a file of a crate whose
    /// configuration resolves against `base`.
    fn show(&self, path: &Path, base: &Path) -> String {
        match &self.root {
            None => relative(path, base),
            Some(root) => relative_to(path, root),
        }
    }

    /// The directory failures' sources are read from.
    fn report_root(&self) -> PathBuf {
        match &self.root {
            Some(root) => root.clone(),
            None => manifest_dir(&self.members[0].1),
        }
    }

    /// The origin of something of crate `name` (in `database`), in a
    /// workspace run.
    fn crate_origin(&self, name: &str, database: Option<&str>) -> Option<Origin> {
        self.root
            .as_ref()
            .map(|_| Origin::of_crate(name, database.map(str::to_owned)))
    }
}

/// Lint `target`; whether no analysis failed and no finding reaches
/// `fail_on`. The report goes to stdout, the summary to stderr. A
/// workspace that can't be read, or a `--package` that names no member with
/// typedpg configuration, is an error.
///
/// With `previous_deployment`, migration files identical to that git ref
/// have their statement rules skipped; the schema rules still report on the
/// statements that created the schema's objects. The queries of the code at
/// that ref are checked against the new migrations
/// (`deployed_query_breakage`).
///
/// With `fix`, the findings that have edits are applied to their files, and
/// the report is built again from the fixed text so its positions match.
pub fn run(
    target: Target<'_>,
    format: Format,
    previous_deployment: Option<&str>,
    fix: bool,
) -> Result<bool, String> {
    let start = Instant::now();
    let plan = match target {
        Target::Crate(manifest) => Plan {
            root: None,
            members: vec![(String::new(), manifest.to_path_buf())],
            skipped: 0,
        },
        Target::Workspace { manifest, packages } => workspace_plan(manifest, packages)?,
    };
    let (report, options, pending) = build(&plan, previous_deployment, start);
    if !fix || pending.is_empty() {
        return Ok(finish(&report, &options, format));
    }
    let outcome = apply_fixes(&pending);
    eprintln!(
        "fixed {} {} in {} {}",
        outcome.fixed,
        if outcome.fixed == 1 {
            "finding"
        } else {
            "findings"
        },
        outcome.files,
        if outcome.files == 1 { "file" } else { "files" }
    );
    // The findings' positions were in the text before the fixes; build the
    // report from the files as they are now.
    let (mut report, options, _) = build(&plan, previous_deployment, start);
    report.failures.extend(outcome.failures);
    report.load_failure_sources(&plan.report_root());
    report.sort();
    Ok(finish(&report, &options, format))
}

/// The members of the workspace `manifest` (or the current directory) is
/// in, read with `cargo metadata --no-deps`: every one with typedpg
/// configuration, or the ones `packages` names.
fn workspace_plan(manifest: Option<&Path>, packages: &[String]) -> Result<Plan, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let mut command = std::process::Command::new(cargo);
    command.args(["metadata", "--no-deps", "--format-version", "1"]);
    if let Some(manifest) = manifest {
        command.arg("--manifest-path").arg(manifest);
    }
    let output = command
        .output()
        .map_err(|error| format!("failed to run cargo metadata: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("failed to read cargo metadata's output: {error}"))?;
    let root = metadata["workspace_root"]
        .as_str()
        .ok_or("cargo metadata did not say the workspace root")?;
    let root = std::fs::canonicalize(root)
        .map_err(|error| format!("failed to resolve the workspace root {root}: {error}"))?;
    let member_ids: HashSet<&str> = metadata["workspace_members"]
        .as_array()
        .map(|ids| ids.iter().filter_map(|id| id.as_str()).collect())
        .unwrap_or_default();
    let mut members: Vec<(String, PathBuf, bool)> = Vec::new();
    for package in metadata["packages"].as_array().into_iter().flatten() {
        let (Some(id), Some(name), Some(manifest)) = (
            package["id"].as_str(),
            package["name"].as_str(),
            package["manifest_path"].as_str(),
        ) else {
            continue;
        };
        if !member_ids.contains(id) {
            continue;
        }
        let configured = package["metadata"]
            .get("typedpg")
            .is_some_and(|typedpg| !typedpg.is_null());
        members.push((name.to_owned(), PathBuf::from(manifest), configured));
    }
    members.sort_by(|a, b| a.0.cmp(&b.0));
    if packages.is_empty() {
        let skipped = members.iter().filter(|member| !member.2).count();
        return Ok(Plan {
            root: Some(root),
            members: members
                .into_iter()
                .filter(|member| member.2)
                .map(|(name, manifest, _)| (name, manifest))
                .collect(),
            skipped,
        });
    }
    let mut chosen = Vec::new();
    for name in packages {
        let Some((_, manifest, configured)) = members.iter().find(|member| member.0 == *name)
        else {
            return Err(format!(
                "package `{name}` is not a member of the workspace at {}",
                root.display()
            ));
        };
        if !configured {
            return Err(format!(
                "package `{name}` has no typedpg configuration \
                 ([package.metadata.typedpg] in {})",
                relative_to(manifest, &root)
            ));
        }
        if !chosen.iter().any(|(chosen, _)| chosen == name) {
            chosen.push((name.clone(), manifest.clone()));
        }
    }
    chosen.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Plan {
        root: Some(root),
        members: chosen,
        skipped: 0,
    })
}

/// How a crate's `lint.ignore` patterns and its workspace's match a file:
/// each set is relative to the directory of the block that lists it.
struct CrateIgnore {
    /// The crate's own patterns, relative to its manifest's directory.
    own: IgnoreSet,
    /// The crate's directory, absolute.
    dir: PathBuf,
    /// The workspace's patterns, with the workspace root (absolute).
    workspace: Option<(IgnoreSet, PathBuf)>,
}

impl CrateIgnore {
    /// Whether findings in the file the report shows as `shown` are
    /// dropped. Outside a workspace run, the crate's patterns match the
    /// shown path itself, as they always did.
    fn is_ignored(&self, plan: &Plan, shown: &str) -> bool {
        let absolute = match &plan.root {
            Some(root) => root.join(shown),
            None => normalize(&self.dir.join(shown)),
        };
        let own = match &plan.root {
            None => self.own.is_ignored(shown),
            Some(_) => self.own.is_ignored(&relative_to(&absolute, &self.dir)),
        };
        own || self
            .workspace
            .as_ref()
            .is_some_and(|(set, root)| set.is_ignored(&relative_to(&absolute, root)))
    }
}

/// A crate of the run, its configuration read.
struct CrateRun {
    /// Its package name; empty for a crate alone.
    name: String,
    manifest: PathBuf,
    /// The directory its configuration's paths resolve against.
    base: PathBuf,
    config: Config,
    options: LintOptions,
    /// Its options' index in the run's distinct options.
    options_id: usize,
    ignore: CrateIgnore,
    /// Per database it configures (the default first): the catalog its
    /// statements are analyzed against, an index into the run's
    /// [`Variant`]s; `None` when the database could not be resolved or
    /// built.
    dbs: Vec<(Option<String>, Option<usize>)>,
}

impl CrateRun {
    /// The variant database `db` (as a statement names it) is analyzed
    /// against: `Err` when the crate doesn't configure it, `Ok(None)` when
    /// it could not be built.
    fn variant(&self, db: &Option<String>) -> Result<Option<usize>, ()> {
        self.dbs
            .iter()
            .find(|(name, _)| name == db)
            .map(|(_, variant)| *variant)
            .ok_or(())
    }
}

/// What makes two crates' databases one: the same migrations, applied the
/// same way and linted the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DbKey {
    /// A crate alone keeps each database it configures apart, as it always
    /// did: its name.
    name: Option<Option<String>>,
    /// The migrations directory and the extra ones, in order (canonical in
    /// a workspace run).
    dirs: Vec<PathBuf>,
    use_transaction: bool,
    /// The levels of the rules a migration's findings depend on
    /// ([`typedpg_lint::MIGRATION_RULES`]): the query rules' levels don't
    /// split a database.
    migration_levels: Vec<(Rule, Option<Severity>)>,
    /// The severity its migrations' findings fail the run at.
    fail_on: Severity,
    /// The reported migration files `lint.ignore` matches.
    ignored: BTreeSet<String>,
}

/// One distinct database of the run.
struct DbUnit {
    key: DbKey,
    /// The name the report gives it: its migrations directory in a
    /// workspace run, else `default` or its configured name.
    name: String,
    /// Its migrations directory, as the report shows it.
    shown_dir: String,
    /// Its files, or why they could not be read.
    files: MigrationFiles,
    /// The crates that use it.
    crates: Vec<usize>,
    /// What linting its migrations built.
    built: Option<Result<(PgCatalog, NewMigrations), String>>,
    /// The options its migrations are linted with: the first crate's, whose
    /// migration levels and `fail_on` every crate using it shares.
    options: LintOptions,
}

/// A database's catalog set up for one crate's queries: the parameter
/// types it assumes finite depend on the crate's `types`.
struct Variant {
    unit: usize,
    finite: Vec<QualifiedName>,
    catalog: Result<PgCatalog, String>,
}

/// Scan the crates and lint them, returning the report, the options it is
/// judged with (a workspace run's findings carry their own), and the fixes
/// its findings could apply.
fn build(
    plan: &Plan,
    previous_deployment: Option<&str>,
    start: Instant,
) -> (Report, LintOptions, Vec<PendingFix>) {
    let workspace = plan.root.is_some();
    let mut report = Report {
        previous_deployment: previous_deployment.map(str::to_owned),
        ..Report::default()
    };

    // The crates' configurations.
    let mut crates: Vec<CrateRun> = Vec::new();
    let mut distinct_options: Vec<LintOptions> = Vec::new();
    for (name, manifest) in &plan.members {
        let base = match &plan.root {
            Some(_) => std::fs::canonicalize(manifest_dir(manifest))
                .unwrap_or_else(|_| normalize(&absolute(&manifest_dir(manifest)))),
            None => manifest_dir(manifest),
        };
        let read = read_crate_config(manifest);
        let (config, options, ignore) = match read {
            Ok(read) => read,
            Err(error) => {
                if !workspace {
                    return (
                        config_error_report(error, manifest, &base, start),
                        LintOptions::default(),
                        Vec::new(),
                    );
                }
                report.failures.push(Failure {
                    path: plan.show(manifest, &base),
                    start: None,
                    message: error,
                    origin: plan.crate_origin(name, None),
                });
                continue;
            }
        };
        let options_id = match distinct_options.iter().position(|o| *o == options) {
            Some(id) => id,
            None => {
                distinct_options.push(options.clone());
                distinct_options.len() - 1
            }
        };
        crates.push(CrateRun {
            name: name.clone(),
            manifest: manifest.clone(),
            ignore: CrateIgnore {
                own: ignore.0,
                dir: std::fs::canonicalize(&base).unwrap_or_else(|_| normalize(&absolute(&base))),
                workspace: ignore.1,
            },
            base,
            config,
            options,
            options_id,
            dbs: Vec::new(),
        });
    }

    // Phase 1: the distinct databases.
    let mut units: Vec<DbUnit> = Vec::new();
    let mut variants: Vec<Variant> = Vec::new();
    let mut usages: Vec<(usize, usize, Option<String>, Vec<QualifiedName>)> = Vec::new();
    let mut read_dirs: Vec<(Vec<PathBuf>, MigrationFiles)> = Vec::new();
    for (index, krate) in crates.iter_mut().enumerate() {
        let mut databases: Vec<Option<String>> = vec![None];
        databases.extend(krate.config.database_names().into_iter().map(Some));
        for db in databases {
            let resolved = match krate.config.resolve(db.as_deref()) {
                Ok(resolved) => resolved,
                Err(error) => {
                    report.failures.push(Failure {
                        path: plan.show(&krate.manifest, &krate.base),
                        start: None,
                        message: error.to_string(),
                        origin: plan.crate_origin(&krate.name, None),
                    });
                    krate.dbs.push((db, None));
                    continue;
                }
            };
            let mut dirs = vec![resolved.migrations_dir(&krate.base)];
            dirs.extend(resolved.extra_migrations_dirs(&krate.base));
            if workspace {
                dirs = dirs
                    .into_iter()
                    .map(|dir| {
                        std::fs::canonicalize(&dir).unwrap_or_else(|_| normalize(&absolute(&dir)))
                    })
                    .collect();
            }
            let files = match read_dirs.iter().find(|(read, _)| *read == dirs) {
                Some((_, files)) => files.clone(),
                None => {
                    let listed: Vec<(PathBuf, bool)> = dirs
                        .iter()
                        .enumerate()
                        .map(|(i, dir)| (dir.clone(), i == 0))
                        .collect();
                    let files =
                        collect_migration_files(&listed, &|path| plan.show(path, &krate.base));
                    read_dirs.push((dirs.clone(), files.clone()));
                    files
                }
            };
            let ignored: BTreeSet<String> = files
                .iter()
                .flatten()
                .filter(|(_, file)| {
                    file.lint == MigrationLint::All && krate.ignore.is_ignored(plan, &file.path)
                })
                .map(|(_, file)| file.path.clone())
                .collect();
            let key = DbKey {
                name: (!workspace).then(|| db.clone()),
                dirs: dirs.clone(),
                use_transaction: resolved.migrations_use_transaction(),
                migration_levels: krate.options.migration_levels(),
                fail_on: krate.options.fail_on(),
                ignored,
            };
            let unit = match units.iter().position(|unit| unit.key == key) {
                Some(unit) => unit,
                None => {
                    units.push(DbUnit {
                        name: match &plan.root {
                            Some(_) => plan.show(&dirs[0], &krate.base),
                            None => db.clone().unwrap_or_else(|| "default".to_owned()),
                        },
                        shown_dir: plan.show(&dirs[0], &krate.base),
                        key,
                        files,
                        crates: Vec::new(),
                        built: None,
                        options: krate.options.clone(),
                    });
                    units.len() - 1
                }
            };
            if !units[unit].crates.contains(&index) {
                units[unit].crates.push(index);
            }
            let finite: Vec<QualifiedName> = FINITE_PARAMETER_TYPES
                .iter()
                .map(|name| QualifiedName::new("pg_catalog", *name))
                .filter(|name| !resolved.types.contains_key(name))
                .collect();
            usages.push((index, unit, db, finite));
        }
    }
    if workspace {
        // Two databases of one directory (other extras, or linted another
        // way) are told apart.
        let names: Vec<String> = units.iter().map(|unit| unit.name.clone()).collect();
        for (i, unit) in units.iter_mut().enumerate() {
            let same = names.iter().filter(|name| **name == names[i]).count();
            if same > 1 {
                let nth = names[..=i].iter().filter(|name| **name == names[i]).count();
                unit.name = format!("{} ({nth})", names[i]);
            }
        }
    }

    let mut migration_paths = HashSet::new();
    let mut prepared = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        let origin = plan.root.as_ref().map(|_| Origin::of_database(&unit.name));
        let files = match &unit.files {
            Ok(files) => files.clone(),
            Err(error) => {
                report.failures.push(Failure {
                    path: unit.shown_dir.clone(),
                    start: None,
                    message: error.clone(),
                    origin,
                });
                continue;
            }
        };
        match prepare_migrations(
            unit,
            files,
            previous_deployment,
            &mut migration_paths,
            &mut report,
            origin,
        ) {
            Ok(migrations) => prepared.push((index, migrations)),
            Err(_) => continue,
        }
    }
    let crate_dirs: Vec<(usize, PathBuf)> = crates
        .iter()
        .enumerate()
        .map(|(index, krate)| (index, krate.base.clone()))
        .collect();
    let (mut sources, linted) = std::thread::scope(|scope| {
        let running: Vec<_> = prepared
            .into_iter()
            .map(|(index, migrations)| {
                let unit = &units[index];
                let linting = std::thread::Builder::new()
                    .stack_size(parallel::STACK)
                    .spawn_scoped(scope, move || lint_database(migrations, &unit.options))
                    .expect("failed to spawn a thread");
                (index, linting)
            })
            .collect();
        let sources = scan_sources(&crate_dirs, &|path, base| plan.show(path, base));
        let linted: Vec<_> = running
            .into_iter()
            .map(|(index, linting)| {
                let linted = linting
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                (index, linted)
            })
            .collect();
        (sources, linted)
    });
    for (index, linted) in linted {
        let unit = &mut units[index];
        let fail_on = unit.options.fail_on();
        let origin = plan
            .root
            .as_ref()
            .map(|_| Origin::of_database(&unit.name).failing_on(fail_on));
        report
            .entries
            .extend(linted.entries.into_iter().map(|mut entry| {
                entry.origin = origin.clone();
                entry
            }));
        report
            .failures
            .extend(linted.failures.into_iter().map(|mut failure| {
                failure.origin = origin.clone();
                failure
            }));
        unit.built = Some(linted.catalog);
    }

    // Each database's catalog, set up for each crate that uses it.
    for (krate, unit, db, finite) in usages {
        let existing = variants
            .iter()
            .position(|variant| variant.unit == unit && variant.finite == finite);
        let variant = match existing {
            Some(variant) => Some(variant),
            None => match &units[unit].built {
                Some(Ok((catalog, _))) => {
                    let mut catalog = catalog.clone();
                    let catalog = match catalog.assume_finite_parameters(&finite) {
                        Ok(()) => Ok(catalog),
                        Err(error) => {
                            report.failures.push(Failure {
                                path: units[unit].shown_dir.clone(),
                                start: None,
                                message: error.clone(),
                                origin: plan
                                    .root
                                    .as_ref()
                                    .map(|_| Origin::of_database(&units[unit].name)),
                            });
                            Err(error)
                        }
                    };
                    variants.push(Variant {
                        unit,
                        finite,
                        catalog,
                    });
                    Some(variants.len() - 1)
                }
                _ => None,
            },
        };
        let usable = variant.filter(|variant| variants[*variant].catalog.is_ok());
        crates[krate].dbs.push((db, usable));
    }
    let mut failed_databases = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        let ok = matches!(unit.built, Some(Ok(_)))
            && variants
                .iter()
                .filter(|variant| variant.unit == index)
                .all(|variant| variant.catalog.is_ok());
        if ok {
            if let Some(Ok((catalog, _))) = &unit.built {
                report
                    .schemas
                    .push((unit.name.clone(), catalog.user_object_counts()));
            }
        } else {
            let mut names: Vec<String> = unit
                .crates
                .iter()
                .map(|krate| crates[*krate].name.clone())
                .collect();
            names.sort();
            failed_databases.push((unit.name.clone(), names));
        }
    }

    // `lint.ignore` drops findings only: a failure still fails the run. A
    // matching migration file is linted schema-only instead, so its schema
    // findings stay placed in it.
    let keep = |krate: &CrateRun, shown: &str| {
        !krate.ignore.is_ignored(plan, shown) || migration_paths.contains(shown)
    };

    if let Some(reference) = previous_deployment
        && units
            .iter()
            .any(|unit| unit.options.level(Rule::DeployedQueryBreakage).is_some())
    {
        deployed_findings(reference, plan, &crates, &units, &variants, &mut report);
    }

    // Phase 2: every crate's statements.
    let mut pending = Vec::new();
    for (index, krate_sources) in sources.iter_mut().enumerate() {
        let name = &crates[index].name;
        report
            .failures
            .extend(krate_sources.failures.drain(..).map(|mut failure| {
                failure.origin = plan.crate_origin(name, None);
                failure
            }));
    }
    let mut all_sites: Vec<(usize, &Site, SiteStatement<'_>)> = Vec::new();
    for (index, krate) in crates.iter().enumerate() {
        let krate_sources = &sources[index];
        report.queries += krate_sources.sites.len() + krate_sources.copies.len();
        for site in &krate_sources.sites {
            let variant = krate.variant(&site.db).ok().flatten();
            let roles = roles_of(&krate.config, site.db.as_deref(), site.role.as_deref());
            all_sites.push((
                index,
                site,
                site_statement(site, roles, variant, krate.options_id),
            ));
        }
    }
    let cache = lint_statements(&all_sites, &variants, &distinct_options);
    for (index, site, statement) in &all_sites {
        let krate = &crates[*index];
        let path = plan.show(&site.path, &krate.base);
        report.sources.insert(path.clone(), site.file.clone());
        let database = match krate.variant(&site.db) {
            Ok(Some(variant)) => Some(units[variants[variant].unit].name.as_str()),
            _ => None,
        };
        let origin = plan
            .crate_origin(&krate.name, database)
            .map(|origin| origin.failing_on(krate.options.fail_on()));
        let kept = keep(krate, &path);
        // The binding rules read the Rust source alone: report them even
        // when this database's catalog could not be built.
        for binding in
            bindings::binding_findings(&site.sql, &site.literal, &site.bindings, &krate.options)
        {
            if !kept {
                continue;
            }
            report.entries.push(Entry {
                path: path.clone(),
                start: position(&site.file, binding.finding.span.start),
                end: position(&site.file, binding.finding.span.end),
                finding: binding.finding,
                origin: origin.clone(),
            });
            pending.push(PendingFix {
                path: site.path.clone(),
                shown: path.clone(),
                origin: origin.clone(),
                scanned: site.file.clone(),
                edits: binding.edits,
            });
        }
        match krate.variant(&site.db) {
            Ok(Some(_)) => {}
            // A database whose catalog could not be built has no statement
            // result: the failure its build reported is in the report.
            Ok(None) => continue,
            Err(()) => {
                report.failures.push(Failure {
                    path: path.clone(),
                    start: Some(position(&site.file, site.literal.source_offset(0))),
                    message: typedpg_core::config::ConfigError::UnknownDatabase(
                        site.db.clone().unwrap_or_default(),
                    )
                    .to_string(),
                    origin: origin.clone(),
                });
                continue;
            }
        }
        match &cache[&statement.key] {
            Ok(findings) => {
                for placed in findings {
                    let finding = &placed.finding;
                    let (start, end) = match placed.call {
                        Some(index) => {
                            let call = statement.call_sites[index];
                            (
                                position(&site.file, call.span.start),
                                position(&site.file, call.span.end),
                            )
                        }
                        None => (
                            position(&site.file, site.literal.source_offset(finding.span.start)),
                            position(&site.file, site.literal.source_offset(finding.span.end)),
                        ),
                    };
                    if !kept {
                        continue;
                    }
                    report.entries.push(Entry {
                        path: path.clone(),
                        start,
                        end,
                        finding: finding.clone(),
                        origin: origin.clone(),
                    });
                    // A call-site finding is reported at the call, but its
                    // fix edits the SQL: write the file the literal is in.
                    if let Some(edits) = sql_fix_edits(finding, &site.literal) {
                        pending.push(PendingFix {
                            path: site.path.clone(),
                            shown: path.clone(),
                            origin: origin.clone(),
                            scanned: site.file.clone(),
                            edits,
                        });
                    }
                }
            }
            Err((message, offset)) => report.failures.push(Failure {
                path: path.clone(),
                start: Some(position(
                    &site.file,
                    site.literal.source_offset(offset.unwrap_or(0)),
                )),
                message: message.clone(),
                origin: origin.clone(),
            }),
        }
    }

    let mut copy_cache: HashMap<(usize, Vec<String>, String), CopyResult> = HashMap::new();
    for (index, krate_sources) in sources.iter().enumerate() {
        let krate = &crates[index];
        for copy in &krate_sources.copies {
            let path = plan.show(&copy.path, &krate.base);
            report.sources.insert(path.clone(), copy.file.clone());
            let Ok(Some(variant)) = krate.variant(&copy.db) else {
                continue;
            };
            let Ok(catalog) = &variants[variant].catalog else {
                continue;
            };
            let roles = roles_of(&krate.config, copy.db.as_deref(), copy.role.as_deref());
            let result = copy_cache
                .entry((variant, roles.clone(), copy.target.clone()))
                .or_insert_with(|| analyze_copy_in(catalog, &copy.target, &roles));
            if let Err((message, offset)) = result {
                report.failures.push(Failure {
                    path: path.clone(),
                    start: Some(position(
                        &copy.file,
                        copy.literal.source_offset(offset.unwrap_or(0)),
                    )),
                    message: message.clone(),
                    origin: plan.crate_origin(
                        &krate.name,
                        Some(units[variants[variant].unit].name.as_str()),
                    ),
                });
            }
        }
    }

    // Phase 3: the report.
    if workspace {
        report.workspace = Some(WorkspaceSummary {
            databases: units.len(),
            crates: plan.members.len(),
            skipped: plan.skipped,
            failed_databases,
        });
    }
    report.load_failure_sources(&plan.report_root());
    report.sort();
    report.elapsed = start.elapsed();
    let options = match crates.first() {
        Some(krate) if !workspace => krate.options.clone(),
        _ => LintOptions::default(),
    };
    (report, options, pending)
}

/// A crate's configuration, its lint options (joined with its workspace's
/// block) and its `lint.ignore` patterns; or the error reading them.
#[allow(clippy::type_complexity)]
fn read_crate_config(
    manifest: &Path,
) -> Result<
    (
        Config,
        LintOptions,
        (IgnoreSet, Option<(IgnoreSet, PathBuf)>),
    ),
    String,
> {
    let config = Config::from_cargo_toml(manifest).map_err(|error| error.to_string())?;
    let workspace = WorkspaceLint::find(manifest).map_err(|error| error.to_string())?;
    let lint = config
        .lint_in(workspace.as_ref())
        .map_err(|error| error.to_string())?;
    // Every database resolves the same lint table: an invalid one fails
    // here, before anything is linted.
    config.resolve(None).map_err(|error| error.to_string())?;
    let options = LintOptions::from_config(&lint);
    let own = IgnoreSet::new(&lint.ignore)?;
    let workspace_ignore = match &workspace {
        Some(workspace) => {
            let patterns = workspace.ignore();
            if patterns.is_empty() {
                None
            } else {
                Some((
                    IgnoreSet::new(&patterns)?,
                    std::fs::canonicalize(&workspace.root)
                        .unwrap_or_else(|_| normalize(&absolute(&workspace.root))),
                ))
            }
        }
        None => None,
    };
    Ok((config, options, (own, workspace_ignore)))
}

/// The roles a call site's statement runs as, as the macro checks it: the
/// call site's `role = "…"`, or database `db`'s configured `roles` (none:
/// the plain analysis).
fn roles_of(config: &Config, db: Option<&str>, role: Option<&str>) -> Vec<String> {
    match role {
        Some(role) => vec![role.to_owned()],
        None => config
            .resolve(db)
            .map(|resolved| resolved.roles().to_vec())
            .unwrap_or_default(),
    }
}

/// A statement's analysis, keyed by everything that decides its findings:
/// the catalog it is analyzed against (a [`Variant`]; `usize::MAX` for
/// none), the crate's lint options (an index into the run's distinct
/// ones), the roles it runs as, the SQL, the methods called on it and
/// whether a use escapes. The same statement is often written at several
/// sites, and in several crates.
type CacheKey = (usize, usize, Vec<String>, String, Vec<LintCall>, bool);

/// One `sql!` site's statement as the rules see it, linted once per distinct
/// [`CacheKey`] and reported at every site that has it.
struct SiteStatement<'a> {
    /// The scanned calls a call-site finding is placed at, by
    /// [`CallFinding::call`].
    call_sites: Vec<&'a scan::Call>,
    key: CacheKey,
}

/// `site`'s statement, as the rules see it and as the cache keys it: run as
/// `roles`, against `variant`, with the crate's options `options_id`.
fn site_statement(
    site: &Site,
    roles: Vec<String>,
    variant: Option<usize>,
    options_id: usize,
) -> SiteStatement<'_> {
    let mut calls = Vec::new();
    let mut call_sites = Vec::new();
    let mut escapes = site.escapes;
    for call in &site.calls {
        match call_method(&call.method) {
            Some(method) => {
                calls.push(LintCall {
                    method,
                    name: call.method.clone(),
                    language: Language::Rust,
                    stringified: Vec::new(),
                });
                call_sites.push(call);
            }
            // A method the rules do not know still uses the query, so
            // `unused_returning` cannot be sure every use is an
            // `execute()`.
            None => escapes = true,
        }
    }
    let key = (
        variant.unwrap_or(usize::MAX),
        options_id,
        roles,
        site.sql.clone(),
        calls,
        escapes,
    );
    SiteStatement { call_sites, key }
}

/// Lint every distinct statement of `sites` across the machine's cores,
/// keyed by what it was linted from: the report reads them in site order.
fn lint_statements(
    sites: &[(usize, &Site, SiteStatement<'_>)],
    variants: &[Variant],
    options: &[LintOptions],
) -> HashMap<CacheKey, LintResult> {
    let mut seen = HashSet::new();
    let mut distinct = Vec::new();
    for (_, _, statement) in sites {
        if !seen.insert(&statement.key) {
            continue;
        }
        // A database whose catalog could not be built has nothing to lint:
        // its sites report the failure the catalog's build already gave.
        if let Some(Variant {
            catalog: Ok(catalog),
            ..
        }) = variants.get(statement.key.0)
        {
            distinct.push((&statement.key, catalog));
        }
    }
    let results = parallel::map(&distinct, |&(key, catalog)| {
        let (_, options_id, roles, sql, calls, escapes) = key;
        lint_query(catalog, sql, calls, *escapes, roles, &options[*options_id])
    });
    distinct
        .into_iter()
        .map(|(key, _)| key.clone())
        .zip(results)
        .collect()
}

/// Lint one statement as the macro checks it: as each of `roles`, the rules
/// reading the first one's analysis. An `escapes` statement's calls can't tell
/// that its value is unused.
fn lint_query(
    catalog: &PgCatalog,
    sql: &str,
    calls: &[LintCall],
    escapes: bool,
    roles: &[String],
    options: &LintOptions,
) -> LintResult {
    let mut options = options.clone();
    if escapes {
        options = options.with_rule_off(Rule::UnusedReturning);
    }
    lint_query_called_as(catalog, sql, calls, roles, &options)
        .map_err(|error| (error.error.to_string(), error.offset))
}

/// A `copy_in!` target analyzed as the macro analyzes it: as each of
/// `roles`, each resolving the target to the same table and columns (or
/// plainly, without roles).
fn analyze_copy_in(catalog: &PgCatalog, target: &str, roles: &[String]) -> CopyResult {
    let located = |error: typedpg_analyzer::LocatedError| (error.error.to_string(), error.offset);
    if roles.is_empty() {
        return catalog
            .analyze_copy_in_located(target)
            .map(|_| ())
            .map_err(located);
    }
    let mut first: Option<(&str, String)> = None;
    for role in roles {
        let analyzed = catalog
            .analyze_copy_in_as(target, role)
            .map_err(|error| (error.to_string(), None))?;
        match &first {
            None => first = Some((role, analyzed.copy_sql)),
            Some((first_role, first_sql)) if *first_sql != analyzed.copy_sql => {
                return Err((
                    format!(
                        "copy target resolves differently for roles {first_role:?} and {role:?}: \
                         `{first_sql}` for the first and `{}` for the second (the roles' \
                         search_path settings differ)",
                        analyzed.copy_sql
                    ),
                    None,
                ));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// The report of a configuration that could not be read: one failure.
fn config_error_report(
    error: impl std::fmt::Display,
    manifest: &Path,
    base: &Path,
    start: Instant,
) -> Report {
    let mut report = Report {
        elapsed: start.elapsed(),
        config_error: true,
        ..Report::default()
    };
    report.failures.push(Failure {
        path: relative(manifest, base),
        start: None,
        message: error.to_string(),
        origin: None,
    });
    report
}

/// The file edits that apply a query finding's SQL fix, or `None` when the
/// finding has none or its literal cannot hold the replacement text.
///
/// The edits' ranges are in the analyzed SQL text; they are mapped into the
/// file text through `literal`, which also tells a raw string (no escapes to
/// decode) from a normal one. A replacement written into a normal literal
/// escapes `\` and `"`; a raw literal cannot hold a `"` without changing its
/// terminator, so a fix containing one is not applied there.
fn sql_fix_edits(
    finding: &Finding,
    literal: &scan::Literal,
) -> Option<Vec<(Range<usize>, String)>> {
    if finding.fix.is_empty() {
        return None;
    }
    let mut edits = Vec::with_capacity(finding.fix.len());
    for edit in &finding.fix {
        let text = if literal.raw_string {
            if edit.text.contains('"') {
                return None;
            }
            edit.text.clone()
        } else {
            escape_in_normal_literal(&edit.text)
        };
        edits.push((
            literal.source_offset(edit.range.start)..literal.source_offset(edit.range.end),
            text,
        ));
    }
    Some(edits)
}

/// `text` escaped for a normal Rust string literal: `\` and `"` get a
/// backslash; newlines stay as written.
fn escape_in_normal_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out
}

/// What applying the pending fixes changed, and the failures that kept a
/// file from being fixed.
struct FixOutcome {
    /// How many findings' edits a written file received.
    fixed: usize,
    /// How many files were written.
    files: usize,
    /// Files that could not be fixed: changed while linting, or unreadable.
    failures: Vec<Failure>,
}

/// Apply the pending fixes file by file.
///
/// The same fix found twice — a file two crates of a workspace both scan —
/// is applied once. A finding's edits are all applied or none: one
/// overlapping an edit accepted before it is skipped. The edits are applied
/// to the text that was scanned — never to a text read again — and a file
/// that changed in between is left untouched rather than risk corrupting
/// it.
fn apply_fixes(pending: &[PendingFix]) -> FixOutcome {
    let mut outcome = FixOutcome {
        fixed: 0,
        files: 0,
        failures: Vec::new(),
    };
    let mut groups: Vec<(&Path, Vec<&PendingFix>)> = Vec::new();
    for fix in pending {
        match groups
            .iter_mut()
            .find(|(path, _)| *path == fix.path.as_path())
        {
            Some((_, fixes)) => {
                if !fixes.iter().any(|seen| seen.edits == fix.edits) {
                    fixes.push(fix);
                }
            }
            None => groups.push((fix.path.as_path(), vec![fix])),
        }
    }
    for (path, mut fixes) in groups {
        let scanned = fixes[0].scanned.clone();
        let shown = fixes[0].shown.clone();
        let origin = fixes[0].origin.clone().map(|mut origin| {
            origin.fail_on = None;
            origin
        });
        fixes.sort_by_key(|fix| fix.edits.iter().map(|(range, _)| range.start).min());
        let mut accepted: Vec<&PendingFix> = Vec::new();
        let mut accepted_ranges: Vec<Range<usize>> = Vec::new();
        for fix in fixes {
            let overlaps = fix.edits.iter().any(|(edit, _)| {
                accepted_ranges
                    .iter()
                    .any(|range| edit.start < range.end && range.start < edit.end)
            });
            if !overlaps {
                accepted_ranges.extend(fix.edits.iter().map(|(range, _)| range.clone()));
                accepted.push(fix);
            }
        }
        let current = match std::fs::read_to_string(path) {
            Ok(current) => current,
            Err(error) => {
                outcome.failures.push(Failure {
                    path: shown,
                    start: None,
                    message: error.to_string(),
                    origin,
                });
                continue;
            }
        };
        if current != scanned {
            outcome.failures.push(Failure {
                path: shown,
                start: None,
                message: "changed while linting; not fixed".to_owned(),
                origin,
            });
            continue;
        }
        let mut edits: Vec<&(Range<usize>, String)> =
            accepted.iter().flat_map(|fix| &fix.edits).collect();
        edits.sort_by_key(|(range, _)| range.start);
        let mut fixed = scanned.clone();
        for (range, replacement) in edits.into_iter().rev() {
            fixed.replace_range(range.clone(), replacement);
        }
        if fixed != scanned {
            if let Err(error) = std::fs::write(path, &fixed) {
                outcome.failures.push(Failure {
                    path: shown,
                    start: None,
                    message: error.to_string(),
                    origin,
                });
                continue;
            }
            outcome.fixed += accepted.len();
            outcome.files += 1;
        }
    }
    outcome
}

fn finish(report: &Report, options: &LintOptions, format: Format) -> bool {
    let rendered = report.render_with(format, options, stdout_colors());
    if !rendered.is_empty() {
        println!("{rendered}");
    }
    eprintln!("{}", report.summary_with(options, stderr_colors()));
    !report.fails(options)
}

/// `path` relative to `root` (both absolute), with forward slashes and
/// `..` for what is outside it: a workspace run shows every path so.
fn relative_to(path: &Path, root: &Path) -> String {
    let path = normalize(&absolute(path));
    let root = normalize(&absolute(root));
    let path: Vec<Component<'_>> = path.components().collect();
    let root: Vec<Component<'_>> = root.components().collect();
    let common = path.iter().zip(&root).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> =
        std::iter::repeat_n("..".to_owned(), root.len() - common).collect();
    parts.extend(
        path[common..]
            .iter()
            .map(|component| component.as_os_str().to_string_lossy().into_owned()),
    );
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

/// `path` made absolute against the current directory.
fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `path` with its `.` and `..` components resolved lexically.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// The directory the manifest's paths resolve against, and the one output
/// paths are shown relative to.
fn manifest_dir(manifest: &Path) -> PathBuf {
    match manifest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// `path` relative to `base`, with forward slashes.
fn relative(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// The call-site rule's view of a scanned method: every method the `sql!`
/// query has (`typedpg_macros`' codegen) is a call; anything else acts like
/// a query with no call site. `fetch_value()` / `fetch_value_optional()`
/// call `fetch_one()` / `fetch_optional()` and fail the same way on a second
/// row.
fn call_method(name: &str) -> Option<CallMethod> {
    match name {
        "fetch_one" | "fetch_one_as" | "fetch_value" => Some(CallMethod::FetchOne),
        "fetch_optional" | "fetch_optional_as" | "fetch_value_optional" => {
            Some(CallMethod::FetchOptional)
        }
        "fetch_all" | "fetch_all_as" => Some(CallMethod::FetchAll),
        "fetch_stream" | "fetch_stream_as" => Some(CallMethod::FetchStream),
        "execute" => Some(CallMethod::Execute),
        _ => None,
    }
}

/// Scan the Rust sources of each crate of `dirs` (its index and its
/// directory) for `sql!` and `copy_in!` sites, the paths shown as `show`
/// shows a file of a crate in a directory; one [`Sources`] per crate, in
/// `dirs`' order.
///
/// Every file is read and scanned on its own, across the machine's cores: a
/// scan reads nothing another writes. Each crate's sites are assembled in
/// path order, as a serial scan would find them.
fn scan_sources(dirs: &[(usize, PathBuf)], show: &dyn Fn(&Path, &Path) -> String) -> Vec<Sources> {
    let mut paths: Vec<(usize, PathBuf)> = Vec::new();
    for (position, (_, base)) in dirs.iter().enumerate() {
        let mut files = Vec::new();
        for dir in SOURCE_DIRS {
            collect_rust_files(&base.join(dir), &mut files);
        }
        files.sort();
        paths.extend(files.into_iter().map(|file| (position, file)));
    }

    let scanned = parallel::map(&paths, |(position, path)| {
        let file = match std::fs::read_to_string(path) {
            Ok(file) => file,
            Err(error) => {
                return (
                    *position,
                    ScannedFile {
                        path: path.clone(),
                        file: String::new(),
                        scan: Err((None, error.to_string())),
                    },
                );
            }
        };
        let scan = scan::scan(&file).map_err(|error| {
            let start = error.span().start();
            (
                Some(Position {
                    line: start.line as u32,
                    column: start.column as u32 + 1,
                }),
                error.to_string(),
            )
        });
        (
            *position,
            ScannedFile {
                path: path.clone(),
                file,
                scan,
            },
        )
    });
    let mut all: Vec<Sources> = dirs.iter().map(|_| Sources::default()).collect();
    for (position, ScannedFile { path, file, scan }) in scanned {
        let sources = &mut all[position];
        let shown = show(&path, &dirs[position].1);
        let scanned = match scan {
            Ok(scanned) => scanned,
            Err((start, message)) => {
                sources.failures.push(Failure {
                    path: shown,
                    start,
                    message,
                    origin: None,
                });
                continue;
            }
        };
        for error in scanned.errors {
            sources.failures.push(Failure {
                path: shown.clone(),
                start: Some(position_in(&file, error.offset)),
                message: error.message,
                origin: None,
            });
        }
        for query in scanned.queries {
            sources.sites.push(Site {
                path: path.clone(),
                file: file.clone(),
                db: query.db,
                role: query.role,
                sql: query.text,
                literal: query.literal,
                bindings: query.bindings,
                calls: query.calls,
                escapes: query.escapes,
            });
        }
        for copy in scanned.copies {
            sources.copies.push(CopySite {
                path: path.clone(),
                file: file.clone(),
                db: copy.db,
                role: copy.role,
                target: copy.target,
                literal: copy.literal,
            });
        }
    }
    all
}

/// [`position`], under a name a local `position` doesn't shadow.
fn position_in(text: &str, offset: usize) -> Position {
    position(text, offset)
}

fn collect_rust_files(dir: &Path, paths: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if entry.file_name() != "target" {
                collect_rust_files(&path, paths);
            }
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            paths.push(path);
        }
    }
}

/// A crate as `--previous-deployment` has it: its index in the run, its
/// manifest and directory in the snapshot, and its configuration there.
struct OldCrate {
    index: usize,
    manifest: PathBuf,
    base: PathBuf,
    config: Config,
}

/// A crate's database: the crate's index in the run, the database's name.
type CrateDb = (usize, Option<String>);

/// What builds a deployed database's catalog: its migrations directories,
/// whether they run in transactions, and the parameter types assumed
/// finite.
type OldKey = (Vec<PathBuf>, bool, Vec<QualifiedName>);

/// The deployed queries one `deployed_query_breakage` call checks: those of
/// the crates analyzing against the same new catalog, from the same deployed
/// catalog, decoding through the same `[types]` and labels.
struct DeployedGroup<'a> {
    variant: usize,
    old: usize,
    types: HashMap<QualifiedName, String>,
    labels: &'a HashMap<String, RustLabels>,
    queries: Vec<DeployedQuery>,
    /// Each location of the queries, with its crate's name.
    locations: Vec<(String, String)>,
}

/// Add the `deployed_query_breakage` findings of the code at `reference`:
/// read once for the whole run, each deployed database built once, and the
/// deployed queries of every crate checked against its database's new
/// schema.
///
/// A crate the ref doesn't have (or has without typedpg configuration), or a
/// database whose migrations don't build there, has nothing deployed to
/// check. A crate's databases are matched by name, from its configuration
/// as the ref has it.
fn deployed_findings(
    reference: &str,
    plan: &Plan,
    crates: &[CrateRun],
    units: &[DbUnit],
    variants: &[Variant],
    report: &mut Report,
) {
    let Some(first) = crates.first() else {
        return;
    };
    let (inside, failure_path) = match &plan.root {
        Some(root) => (root.clone(), "Cargo.toml".to_owned()),
        None => (
            first.manifest.clone(),
            relative(&first.manifest, &first.base),
        ),
    };
    let fail = |report: &mut Report, message: String| {
        report.failures.push(Failure {
            path: failure_path.clone(),
            start: None,
            message,
            origin: None,
        });
    };
    let snapshot = match crate::Snapshot::new(reference, &inside) {
        Ok(snapshot) => snapshot,
        Err(message) => return fail(report, message),
    };
    let old_root = match &plan.root {
        Some(root) => match snapshot.path(root) {
            Ok(old_root) => Some(old_root),
            Err(message) => return fail(report, message),
        },
        None => None,
    };
    let show = |path: &Path, base: &Path| match &old_root {
        Some(root) => relative_to(path, root),
        None => relative(path, base),
    };

    let mut olds: Vec<OldCrate> = Vec::new();
    for (index, krate) in crates.iter().enumerate() {
        let manifest = match snapshot.path(&krate.manifest) {
            Ok(manifest) => manifest,
            Err(message) => {
                fail(report, message);
                continue;
            }
        };
        if !manifest.is_file() {
            continue;
        }
        let Ok(config) = Config::from_cargo_toml(&manifest) else {
            continue;
        };
        olds.push(OldCrate {
            index,
            base: manifest_dir(&manifest),
            manifest,
            config,
        });
    }

    // The deployed databases, each built once.
    let mut keys: Vec<(OldKey, usize)> = Vec::new();
    let mut old_dbs: HashMap<CrateDb, (usize, HashMap<QualifiedName, String>)> = HashMap::new();
    for old in &olds {
        let mut databases: Vec<Option<String>> = vec![None];
        databases.extend(old.config.database_names().into_iter().map(Some));
        for db in databases {
            let Ok(resolved) = old.config.resolve(db.as_deref()) else {
                continue;
            };
            let mut dirs = vec![resolved.migrations_dir(&old.base)];
            dirs.extend(resolved.extra_migrations_dirs(&old.base));
            let dirs: Vec<PathBuf> = dirs
                .into_iter()
                .map(|dir| normalize(&absolute(&dir)))
                .collect();
            let finite: Vec<QualifiedName> = FINITE_PARAMETER_TYPES
                .iter()
                .map(|name| QualifiedName::new("pg_catalog", *name))
                .filter(|name| !resolved.types.contains_key(name))
                .collect();
            let key = (dirs, resolved.migrations_use_transaction(), finite);
            let id = match keys.iter().position(|(seen, _)| *seen == key) {
                Some(id) => id,
                None => {
                    keys.push((key, old.index));
                    keys.len() - 1
                }
            };
            old_dbs.insert((old.index, db), (id, resolved.types));
        }
    }
    let old_catalogs: Vec<Option<PgCatalog>> =
        parallel::map(&keys, |((dirs, use_transaction, finite), index)| {
            let listed: Vec<(PathBuf, bool)> = dirs
                .iter()
                .enumerate()
                .map(|(i, dir)| (dir.clone(), i == 0))
                .collect();
            let files =
                collect_migration_files(&listed, &|path| path.display().to_string()).ok()?;
            let files: Vec<MigrationFile> = files.into_iter().map(|(_, file)| file).collect();
            // Its findings are not this run's: only the catalog is kept.
            let mut catalog = lint_migrations(&files, *use_transaction, &crates[*index].options)
                .ok()?
                .catalog;
            catalog.assume_finite_parameters(finite).ok()?;
            Some(catalog)
        });

    // The deployed code's queries, read once.
    let dirs: Vec<(usize, PathBuf)> = olds
        .iter()
        .map(|old| (old.index, old.base.clone()))
        .collect();
    let sources = scan_sources(&dirs, &show);
    let mut labels: Vec<HashMap<String, RustLabels>> = Vec::new();
    let mut queries: HashMap<CrateDb, Vec<(DeployedQuery, String)>> = HashMap::new();
    for (old, sources) in olds.iter().zip(sources) {
        // What the mapped types' `FromStr` decodes, read from the same
        // checkout.
        let mapped: BTreeSet<String> = old_dbs
            .iter()
            .filter(|((index, _), _)| *index == old.index)
            .flat_map(|(_, (_, types))| types.values().cloned())
            .collect();
        let site_files: HashSet<PathBuf> = sources
            .sites
            .iter()
            .map(|site| site.path.clone())
            .chain(sources.copies.iter().map(|copy| copy.path.clone()))
            .collect();
        labels.push(labels::read_labels(&old.manifest, &mapped, &site_files));
        let statements = sources
            .sites
            .into_iter()
            .map(|site| {
                (
                    site.path,
                    site.file,
                    site.db,
                    site.role,
                    site.sql,
                    site.literal,
                    DeployedKind::Query,
                )
            })
            .chain(sources.copies.into_iter().map(|copy| {
                (
                    copy.path,
                    copy.file,
                    copy.db,
                    copy.role,
                    copy.target,
                    copy.literal,
                    DeployedKind::CopyIn,
                )
            }));
        for (path, file, db, role, sql, literal, kind) in statements {
            let location = format!(
                "{}:{}",
                show(&path, &old.base),
                position(&file, literal.source_offset(0)).line
            );
            // The roles it runs as, as the macro checks it.
            let roles = roles_of(&old.config, db.as_deref(), role.as_deref());
            queries.entry((old.index, db)).or_default().push((
                DeployedQuery {
                    sql,
                    locations: vec![location],
                    roles,
                    kind,
                },
                crates[old.index].name.clone(),
            ));
        }
    }

    // The calls: one per new catalog, deployed catalog, `[types]` and
    // labels, with the queries of every crate that shares them.
    let mut groups: Vec<DeployedGroup<'_>> = Vec::new();
    for (position, old) in olds.iter().enumerate() {
        for (db, variant) in &crates[old.index].dbs {
            let Some(variant) = *variant else {
                continue;
            };
            let Some((old_id, types)) = old_dbs.get(&(old.index, db.clone())) else {
                continue;
            };
            if old_catalogs[*old_id].is_none() {
                continue;
            }
            let crate_labels = &labels[position];
            let group = match groups.iter().position(|group| {
                group.variant == variant
                    && group.old == *old_id
                    && group.types == *types
                    && group.labels == crate_labels
            }) {
                Some(group) => group,
                None => {
                    groups.push(DeployedGroup {
                        variant,
                        old: *old_id,
                        types: types.clone(),
                        labels: crate_labels,
                        queries: Vec::new(),
                        locations: Vec::new(),
                    });
                    groups.len() - 1
                }
            };
            let group = &mut groups[group];
            for (query, name) in queries.remove(&(old.index, db.clone())).unwrap_or_default() {
                group.locations.extend(
                    query
                        .locations
                        .iter()
                        .map(|location| (location.clone(), name.clone())),
                );
                match group.queries.iter_mut().find(|seen| {
                    seen.sql == query.sql && seen.roles == query.roles && seen.kind == query.kind
                }) {
                    Some(seen) => seen.locations.extend(query.locations),
                    None => group.queries.push(query),
                }
            }
        }
    }

    for group in &groups {
        let variant = &variants[group.variant];
        let unit = &units[variant.unit];
        let (Some(Ok((_, new))), Ok(catalog), Some(old_catalog)) =
            (&unit.built, &variant.catalog, &old_catalogs[group.old])
        else {
            continue;
        };
        let Some(first_new) = new.first_new else {
            continue;
        };
        let finite = &variant.finite;
        let findings = deployed_query_breakage(
            &Deployment {
                reference,
                catalog: old_catalog,
                queries: &group.queries,
                decoding: Decoding::Rust {
                    types: &group.types,
                    labels: group.labels,
                },
            },
            &NewSchema {
                files: &new.files,
                first_new,
                use_transaction: new.use_transaction,
                catalog,
                prepare: &|catalog| catalog.assume_finite_parameters(finite),
            },
            &unit.options,
        );
        for migration in findings {
            let file = &new.files[migration.file];
            let entry = Entry {
                path: file.path.clone(),
                start: position(&file.sql, migration.finding.span.start),
                end: position(&file.sql, migration.finding.span.end),
                finding: migration.finding,
                origin: None,
            };
            if plan.root.is_none() {
                report.entries.push(entry);
                continue;
            }
            // Once per crate whose deployed query breaks, each naming only
            // where its own crate has the query.
            let mut names: Vec<&str> = group
                .locations
                .iter()
                .filter(|(location, _)| mentions(&entry.finding.message, location))
                .map(|(_, name)| name.as_str())
                .collect();
            names.sort();
            names.dedup();
            let fail_on = unit.options.fail_on();
            if names.is_empty() {
                report.entries.push(Entry {
                    origin: Some(Origin::of_database(&unit.name).failing_on(fail_on)),
                    ..entry
                });
                continue;
            }
            for name in names {
                let locations: Vec<&str> = group
                    .locations
                    .iter()
                    .filter(|(location, owner)| {
                        owner == name && mentions(&entry.finding.message, location)
                    })
                    .map(|(location, _)| location.as_str())
                    .collect();
                let mut finding = entry.finding.clone();
                finding.message = with_locations(&finding.message, reference, &locations);
                report.entries.push(Entry {
                    finding,
                    origin: Some(
                        Origin::of_crate(name, Some(unit.name.clone())).failing_on(fail_on),
                    ),
                    ..entry.clone()
                });
            }
        }
    }
}

/// A `deployed_query_breakage` message (`this migration breaks the deployed
/// query at A (also at B, C) (ref): …`) naming only `locations`, in their
/// order; as it is when it is not of that shape.
fn with_locations(message: &str, reference: &str, locations: &[&str]) -> String {
    let Some(rest) = message.strip_prefix("this migration breaks ") else {
        return message.to_owned();
    };
    let Some(end) = rest.find(&format!(" ({reference}): ")) else {
        return message.to_owned();
    };
    let location = match locations {
        [] => return message.to_owned(),
        [one] => format!("the deployed query at {one}"),
        [first, rest @ ..] => format!(
            "the deployed query at {first} (also at {})",
            rest.join(", ")
        ),
    };
    format!("this migration breaks {location}{}", &rest[end..])
}

/// Whether a `deployed_query_breakage` message names `location`
/// (`path:line`) as one of its query's: after a space, and not followed by
/// another digit of a longer line number.
fn mentions(message: &str, location: &str) -> bool {
    message.match_indices(location).any(|(at, _)| {
        message[..at].ends_with(' ')
            && !message[at + location.len()..].starts_with(|c: char| c.is_ascii_digit())
    })
}

/// A database's migration files with their paths on disk, or why they could
/// not be read.
type MigrationFiles = Result<Vec<(PathBuf, MigrationFile)>, String>;

/// A database's migrations as `deployed_query_breakage` replays them.
struct NewMigrations {
    /// Every file, as linted.
    files: Vec<MigrationFile>,
    /// The first reported file `--previous-deployment` doesn't have as is.
    first_new: Option<usize>,
    use_transaction: bool,
}

/// A database's migration files, collected and prepared for linting.
struct PreparedMigrations {
    /// Every file, with its path on disk: the findings are placed in them.
    files: Vec<(PathBuf, MigrationFile)>,
    /// The files as linted: statement rules skipped where configured.
    lint_files: Vec<MigrationFile>,
    /// The first reported file `--previous-deployment` doesn't have as is.
    first_new: Option<usize>,
    use_transaction: bool,
    /// The directory holding the reported files, as shown: a failure shows
    /// it.
    shown_dir: String,
}

/// A database's migrations after linting.
struct LintedDatabase {
    /// The entries of its migration findings.
    entries: Vec<Entry>,
    /// The failures that kept its catalog from being built.
    failures: Vec<Failure>,
    /// Its catalog, with the migrations as linted; or why it could not be
    /// built.
    catalog: Result<(PgCatalog, NewMigrations), String>,
}

/// Prepare database `unit`'s migration `files` for linting, counting them
/// in `report` and reporting the failures that keep them from being linted.
fn prepare_migrations(
    unit: &DbUnit,
    files: Vec<(PathBuf, MigrationFile)>,
    previous_deployment: Option<&str>,
    migration_paths: &mut HashSet<String>,
    report: &mut Report,
    origin: Option<Origin>,
) -> Result<PreparedMigrations, String> {
    report.migrations += files.len();
    for (_, file) in &files {
        report.sources.insert(file.path.clone(), file.sql.clone());
        migration_paths.insert(file.path.clone());
    }
    let mut lint_files: Vec<MigrationFile> = files.iter().map(|(_, file)| file.clone()).collect();
    let mut first_new = None;
    if let Some(reference) = previous_deployment {
        let candidates: Vec<PathBuf> = files
            .iter()
            .filter(|(_, file)| file.lint == MigrationLint::All)
            .map(|(path, _)| path.clone())
            .collect();
        if !candidates.is_empty() {
            let unchanged = match crate::unchanged_from_ref(reference, &candidates) {
                Ok(unchanged) => unchanged,
                Err(error) => {
                    report.failures.push(Failure {
                        path: unit.shown_dir.clone(),
                        start: None,
                        message: error.clone(),
                        origin,
                    });
                    return Err(error);
                }
            };
            for (index, (path, file)) in files.iter().zip(&mut lint_files).enumerate() {
                if file.lint != MigrationLint::All {
                    continue;
                }
                if unchanged.contains(&path.0) {
                    file.lint = MigrationLint::SchemaOnly;
                    report.migrations_unchanged += 1;
                } else if first_new.is_none() {
                    first_new = Some(index);
                }
            }
        }
    }
    // An ignored migration file still builds the schema, and its schema
    // findings stay placed in it: only its statement rules are skipped.
    for file in &mut lint_files {
        if file.lint != MigrationLint::None && unit.key.ignored.contains(&file.path) {
            file.lint = MigrationLint::SchemaOnly;
        }
    }
    Ok(PreparedMigrations {
        files,
        lint_files,
        first_new,
        use_transaction: unit.key.use_transaction,
        shown_dir: unit.shown_dir.clone(),
    })
}

/// Lint the migrations of `prepared` and build its catalog: the part of a
/// database's lint that reports nothing (it can run on a thread of its own).
fn lint_database(prepared: PreparedMigrations, options: &LintOptions) -> LintedDatabase {
    let PreparedMigrations {
        files,
        lint_files,
        first_new,
        use_transaction,
        shown_dir,
    } = prepared;
    let linted = match lint_migrations(&lint_files, use_transaction, options) {
        Ok(linted) => linted,
        Err(error) => {
            let message = error.to_string();
            return LintedDatabase {
                entries: Vec::new(),
                failures: vec![Failure {
                    path: shown_dir,
                    start: None,
                    message: message.clone(),
                    origin: None,
                }],
                catalog: Err(message),
            };
        }
    };
    let entries = linted
        .findings
        .iter()
        .map(|migration| {
            let file = &files[migration.file].1;
            Entry {
                path: file.path.clone(),
                start: position(&file.sql, migration.finding.span.start),
                end: position(&file.sql, migration.finding.span.end),
                finding: migration.finding.clone(),
                origin: None,
            }
        })
        .collect();
    LintedDatabase {
        entries,
        failures: Vec::new(),
        catalog: Ok((
            linted.catalog,
            NewMigrations {
                files: lint_files,
                first_new,
                use_transaction,
            },
        )),
    }
}

/// The database's migration files, with their paths on disk, in the order the
/// macro applies them: the runner's directory's files are reported, the extra
/// directories' are applied but never reported. Each file's path is shown as
/// `show` shows it.
fn collect_migration_files(
    dirs: &[(PathBuf, bool)],
    show: &dyn Fn(&Path) -> String,
) -> MigrationFiles {
    let mut files: Vec<(OsString, PathBuf, String, String, bool)> = Vec::new();
    for (dir, lint) in dirs {
        if !dir.is_dir() {
            continue;
        }
        let entries = std::fs::read_dir(dir)
            .map_err(|error| format!("failed to read {}: {error}", dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.to_string_lossy();
            if !name.ends_with(".sql") || name.ends_with(".down.sql") {
                continue;
            }
            let sql = std::fs::read_to_string(&path)
                .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
            let sql = typedpg_core::migration_marker::strip_bom(&sql).to_owned();
            files.push((entry.file_name(), path.clone(), show(&path), sql, *lint));
        }
    }
    files.sort_by(|a, b| compare_migration_names(&a.0.to_string_lossy(), &b.0.to_string_lossy()));
    Ok(files
        .into_iter()
        .map(|(_, source, path, sql, lint)| {
            (
                source,
                MigrationFile {
                    path,
                    sql,
                    lint: if lint {
                        MigrationLint::All
                    } else {
                        MigrationLint::None
                    },
                },
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use typedpg_lint::{Rule, Severity, SqlEdit};

    fn finding(fix: Vec<SqlEdit>) -> Finding {
        Finding {
            rule: Rule::RedundantLimit,
            severity: Severity::Info,
            span: 0..0,
            message: "redundant LIMIT".to_owned(),
            help: None,
            fix,
        }
    }

    /// Apply `edits` to `source`.
    fn apply(source: &str, edits: &[(Range<usize>, String)]) -> String {
        let mut edits = edits.to_vec();
        edits.sort_by_key(|(range, _)| range.start);
        let mut text = source.to_owned();
        for (range, replacement) in edits.into_iter().rev() {
            text.replace_range(range, &replacement);
        }
        text
    }

    #[test]
    fn a_sql_fix_maps_through_an_escape_before_the_range() {
        let source = r#"fn main() { sql!(pool, "SELECT 'a\tb', 1 FROM t"); }"#;
        let scanned = scan::scan(source).unwrap();
        let query = &scanned.queries[0];
        let start = query.text.find(", 1").unwrap();
        let finding = finding(vec![SqlEdit {
            range: start..start + 3,
            text: String::new(),
        }]);
        let edits = sql_fix_edits(&finding, &query.literal).unwrap();
        assert_eq!(
            apply(source, &edits),
            r#"fn main() { sql!(pool, "SELECT 'a\tb' FROM t"); }"#
        );
    }

    #[test]
    fn a_sql_fix_escapes_a_quote_inserted_into_a_normal_literal() {
        let source = r#"fn main() { sql!(pool, "SELECT 2"); }"#;
        let scanned = scan::scan(source).unwrap();
        let query = &scanned.queries[0];
        let at = query.text.find('2').unwrap();
        let finding = finding(vec![SqlEdit {
            range: at..at,
            text: "\"x\"".to_owned(),
        }]);
        let edits = sql_fix_edits(&finding, &query.literal).unwrap();
        assert_eq!(
            apply(source, &edits),
            r#"fn main() { sql!(pool, "SELECT \"x\"2"); }"#
        );
    }

    #[test]
    fn a_sql_fix_with_a_quote_is_skipped_in_a_raw_literal() {
        let source = r####"fn main() { sql!(pool, r#"SELECT 2"#); }"####;
        let scanned = scan::scan(source).unwrap();
        let query = &scanned.queries[0];
        let at = query.text.find('2').unwrap();
        let finding = finding(vec![SqlEdit {
            range: at..at,
            text: "\"x\"".to_owned(),
        }]);
        assert!(sql_fix_edits(&finding, &query.literal).is_none());
    }
}
