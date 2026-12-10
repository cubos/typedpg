//! The migration commands behind `cargo typedpg migrate`, shared with the
//! TypeScript CLI (`typedpg migrate`, in `typedpg_ts`), which configures
//! them from `typedpg.config.json` instead of `Cargo.toml`, and
//! `cargo typedpg lint` ([`lint`]).

pub mod lint;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use chrono::Utc;
use typedpg::migrate::{self, MigrationSource, MigrationsConfig};
use typedpg_core::migrations::normalize;

#[derive(clap::Subcommand)]
pub enum MigrateAction {
    /// Apply all pending migrations
    Up,
    /// Show migration status
    Status,
    /// Revert a migration (defaults to the last applied)
    Down {
        /// Name of migration to revert (defaults to last applied)
        name: Option<String>,
        /// Force revert even without a .down.sql file
        #[arg(long)]
        force: bool,
    },
    /// Record an applied migration's edited file as applied, without running it
    Accept {
        /// Name of the applied migration to accept
        name: String,
    },
    /// Create a new empty migration file
    Create {
        /// Migration name (e.g., "add_users_table")
        name: String,
    },
}

/// Read `.env` (found from the working directory up) into the environment.
///
/// A variable already set wins over the file: `DATABASE_URL=… typedpg
/// migrate up` runs against that URL whatever `.env` says. Within the file,
/// the last line setting a variable wins, as when a shell sources it.
pub fn load_dotenv() {
    let Ok(entries) = dotenvy::dotenv_iter() else {
        return;
    };
    let entries: Vec<(String, String)> = entries.map_while(Result::ok).collect();
    let is_set = |key: &str| std::env::var_os(key).is_some();
    for (key, value) in dotenv_vars(entries, is_set) {
        // SAFETY: both CLIs call this before spawning any thread (the tokio
        // runtime included), so nothing reads the environment meanwhile.
        unsafe { std::env::set_var(key, value) };
    }
}

/// The variables `.env`'s `entries` set: the last value of each, leaving out
/// those `is_set` says the environment already has.
fn dotenv_vars(
    entries: impl IntoIterator<Item = (String, String)>,
    is_set: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = Vec::new();
    for (key, value) in entries {
        if is_set(&key) {
            continue;
        }
        match vars.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = value,
            None => vars.push((key, value)),
        }
    }
    vars
}

/// Write an empty `<timestamp>_<name>.sql` and its `.down.sql` in `dir`;
/// returns the two paths.
///
/// Neither file is overwritten: a migration written by hand, or one created
/// a moment ago, is never silently emptied. A name the runner would not
/// read back as this migration is refused before anything is written.
pub fn create_migration(dir: &Path, name: &str) -> std::io::Result<(PathBuf, PathBuf)> {
    let invalid = |reason: &str| {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid migration name {name:?}: {reason}"),
        ))
    };
    if name.is_empty() {
        // `<timestamp>_.sql`, which the runner rejects for its missing
        // description.
        return invalid("it is empty");
    }
    if name.contains(['/', '\\']) {
        return invalid("it is a file name, not a path");
    }
    if name.ends_with(".down") {
        // `<timestamp>_x.down.sql` would read as the down file of
        // `<timestamp>_x`, and the migration itself would not exist.
        return invalid("a name ending in `.down` makes its file read as a down file");
    }
    let timestamp = Utc::now().format("%Y%m%d%H%M%S");
    fs::create_dir_all(dir)?;
    let up_file = dir.join(format!("{timestamp}_{name}.sql"));
    let down_file = dir.join(format!("{timestamp}_{name}.down.sql"));
    write_new(&up_file)?;
    if let Err(e) = write_new(&down_file) {
        // Nothing is left behind: a migration whose down file could not be
        // written is a half-created one, and the runner would apply it.
        let _ = fs::remove_file(&up_file);
        return Err(e);
    }
    Ok((up_file, down_file))
}

/// Write an empty file, failing when it already exists.
fn write_new(path: &Path) -> std::io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map(|_| ())
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                std::io::Error::new(
                    e.kind(),
                    format!(
                        "refusing to overwrite {}: a file with that name already exists (the \
                         migration's name carries a second-resolution timestamp — retry in a \
                         moment, or use a different name)",
                        path.display()
                    ),
                )
            } else {
                e
            }
        })
}

/// The files among `files` whose content is identical to their version at
/// git ref `reference` (`--previous-deployment`).
///
/// `reference` is resolved to a commit; a file absent from it, or different
/// from it, is not returned. Files are compared by blob id, so the same
/// filters a commit applies are applied to the working copies too; a
/// different blob whose text normalizes the same as the ref's — comments and
/// whitespace only — is unchanged, as the migration runner's drift check
/// sees it, and text that is not valid UTF-8 on either side is changed. Not
/// being in a git repository, or an unknown ref, is an error.
pub fn unchanged_from_ref(reference: &str, files: &[PathBuf]) -> Result<HashSet<PathBuf>, String> {
    let base = files
        .first()
        .and_then(|file| file.parent())
        .unwrap_or(Path::new("."));
    let top = work_tree(base)?;
    let commit = resolve_commit(&top, reference)?;

    // Each file's path relative to the work tree root, as git writes it (with
    // forward slashes), mapped back to the path the caller passed.
    let mut relative: HashMap<String, PathBuf> = HashMap::new();
    for file in files {
        let absolute = fs::canonicalize(file)
            .map_err(|error| format!("failed to read {}: {error}", file.display()))?;
        let path = absolute.strip_prefix(&top).map_err(|_| {
            format!(
                "{} is outside the git work tree {}",
                file.display(),
                top.display()
            )
        })?;
        relative.insert(
            path.components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/"),
            file.clone(),
        );
    }
    if relative.is_empty() {
        return Ok(HashSet::new());
    }

    // REF's blob for each path, from `ls-tree -z`; a path missing from REF
    // simply has none.
    let mut args: Vec<OsString> = vec![
        "ls-tree".into(),
        "-r".into(),
        "-z".into(),
        "--full-tree".into(),
        commit.trim().into(),
        "--".into(),
    ];
    args.extend(relative.keys().map(OsString::from));
    let tree = git_output(&top, &args)?;
    let mut reference_blobs: HashMap<&str, &str> = HashMap::new();
    for entry in tree.split(|byte| *byte == 0) {
        // `<[u8]>::split_once` is unstable: split at the tab by hand.
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let (meta, path) = (&entry[..tab], &entry[tab + 1..]);
        let mut fields = meta.split(|byte| *byte == b' ');
        let (Some(_mode), Some(_kind), Some(oid)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Ok(path) = std::str::from_utf8(path) else {
            continue;
        };
        if relative.contains_key(path) {
            reference_blobs.insert(path, std::str::from_utf8(oid).unwrap_or(""));
        }
    }
    if reference_blobs.is_empty() {
        return Ok(HashSet::new());
    }

    // Hash the working files with the same filters a commit would apply.
    let mut input = String::new();
    for path in reference_blobs.keys() {
        input.push_str(path);
        input.push('\n');
    }
    let working = git_with_input(&top, &["hash-object", "--stdin-paths"], input.as_bytes())?;
    let working = String::from_utf8_lossy(&working);
    let mut unchanged = HashSet::new();
    // Paths whose blob differs from the ref's, with the ref's blob id.
    let mut differing: Vec<(&str, &str)> = Vec::new();
    for ((path, reference_blob), working_blob) in reference_blobs.iter().zip(working.lines()) {
        if *reference_blob == working_blob {
            unchanged.insert(relative[*path].clone());
        } else {
            differing.push((*path, *reference_blob));
        }
    }
    if differing.is_empty() {
        return Ok(unchanged);
    }

    // A different blob is not necessarily an edit: comments and whitespace
    // are no drift for the migration runner, so a file edited that way is
    // still unchanged here. Both sides must be text to normalize; anything
    // else counts as changed.
    let reference_oids: Vec<&str> = differing.iter().map(|(_, blob)| *blob).collect();
    let reference_texts = blob_texts(&top, &reference_oids)?;
    for ((path, _), reference_text) in differing.iter().zip(reference_texts) {
        let (Some(reference_text), Ok(working_text)) = (reference_text, fs::read(&relative[*path]))
        else {
            continue;
        };
        let Ok(working_text) = String::from_utf8(working_text) else {
            continue;
        };
        if normalize(&reference_text) == normalize(&working_text) {
            unchanged.insert(relative[*path].clone());
        }
    }
    Ok(unchanged)
}

/// The contents of the blobs `oids` name, read with one
/// `git cat-file --batch` process: `None` for one that is missing, is not a
/// blob, or is not valid UTF-8.
fn blob_texts(top: &Path, oids: &[&str]) -> Result<Vec<Option<String>>, String> {
    let mut input = String::new();
    for oid in oids {
        input.push_str(oid);
        input.push('\n');
    }
    let stdout = git_with_input(top, &["cat-file", "--batch"], input.as_bytes())?;

    // Each answer is `<oid> <type> <size>` on a line, the content, then a
    // line break; an object it could not read is `<name> missing`. Blob
    // content is not necessarily UTF-8, so the answers are split by size.
    let mut texts = Vec::with_capacity(oids.len());
    let mut rest = &stdout[..];
    for _ in oids {
        let Some(newline) = rest.iter().position(|byte| *byte == b'\n') else {
            return Err("git cat-file printed a truncated answer".to_owned());
        };
        let mut fields = rest[..newline].split(|byte| *byte == b' ');
        let (_oid, kind, size) = (fields.next(), fields.next(), fields.next());
        rest = &rest[newline + 1..];
        let is_blob = kind == Some(&b"blob"[..]);
        let size = size
            .and_then(|size| std::str::from_utf8(size).ok())
            .and_then(|size| size.parse::<usize>().ok());
        let (true, Some(size)) = (is_blob, size) else {
            texts.push(None);
            continue;
        };
        if rest.len() < size {
            return Err("git cat-file printed a truncated blob".to_owned());
        }
        let (content, tail) = rest.split_at(size);
        rest = tail.strip_prefix(b"\n").unwrap_or(tail);
        texts.push(String::from_utf8(content.to_vec()).ok());
    }
    Ok(texts)
}

/// The root of the git work tree `dir` is in, canonical.
fn work_tree(dir: &Path) -> Result<PathBuf, String> {
    let top = git_text(dir, &["rev-parse", "--show-toplevel"]).map_err(|error| {
        format!(
            "{} is not in a git repository (needed by --previous-deployment): {error}",
            dir.display()
        )
    })?;
    let top = PathBuf::from(top.trim_end());
    fs::canonicalize(&top).map_err(|error| {
        format!(
            "failed to resolve the git work tree {}: {error}",
            top.display()
        )
    })
}

/// The commit `reference` names, in the repository of work tree `top`.
fn resolve_commit(top: &Path, reference: &str) -> Result<String, String> {
    git_text(
        top,
        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
    )
    .map(|commit| commit.trim().to_owned())
    .map_err(|_| format!("unknown git ref `{reference}`"))
}

/// The tree of a git ref, checked out in a temporary directory that is
/// removed when the snapshot is dropped: the code `--previous-deployment`
/// names, whose queries `deployed_query_breakage` checks.
pub struct Snapshot {
    dir: tempfile::TempDir,
    /// The root of the work tree the snapshot's paths map from.
    top: PathBuf,
}

impl Snapshot {
    /// Check out `reference`'s whole tree, from the repository whose work
    /// tree holds `inside`.
    ///
    /// The files are written by `git checkout-index` from a temporary index,
    /// so the work tree, its index and its HEAD are left alone, and the same
    /// filters a checkout applies are applied.
    pub fn new(reference: &str, inside: &Path) -> Result<Snapshot, String> {
        let dir = if inside.is_dir() {
            inside
        } else {
            match inside.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            }
        };
        let top = work_tree(dir)?;
        let commit = resolve_commit(&top, reference)?;
        let temp = tempfile::Builder::new()
            .prefix("typedpg-deployed-")
            .tempdir()
            .map_err(|error| format!("failed to create a temporary directory: {error}"))?;
        let index = temp.path().join("index");
        let tree = temp.path().join("tree");
        let run = |args: &[OsString]| -> Result<(), String> {
            let output = Command::new("git")
                .args(args)
                .current_dir(&top)
                .env("GIT_INDEX_FILE", &index)
                .output()
                .map_err(|error| format!("failed to run git: {error}"))?;
            if !output.status.success() {
                let command = args
                    .iter()
                    .map(|arg| arg.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ");
                return Err(git_error(&command, &output.stderr));
            }
            Ok(())
        };
        run(&["read-tree".into(), commit.into()])?;
        // `--prefix` is a string prefix: the separator makes it a directory.
        let mut prefix = tree.into_os_string();
        prefix.push(std::path::MAIN_SEPARATOR_STR);
        let mut argument = OsString::from("--prefix=");
        argument.push(prefix);
        run(&["checkout-index".into(), "-a".into(), "-f".into(), argument])?;
        Ok(Snapshot { dir: temp, top })
    }

    /// Where `path`, a path in the work tree, is in the snapshot (whether
    /// or not the ref has it).
    pub fn path(&self, path: &Path) -> Result<PathBuf, String> {
        let absolute = std::path::absolute(path)
            .map_err(|error| format!("failed to resolve {}: {error}", path.display()))?;
        // Canonical as far as the path exists: the work tree root does.
        let mut existing = absolute.as_path();
        let mut rest = Vec::new();
        let mut canonical = loop {
            if let Ok(canonical) = fs::canonicalize(existing) {
                break canonical;
            }
            match (existing.parent(), existing.file_name()) {
                (Some(parent), Some(name)) => {
                    rest.push(name.to_owned());
                    existing = parent;
                }
                _ => break absolute.clone(),
            }
        };
        canonical.extend(rest.iter().rev());
        let relative = canonical.strip_prefix(&self.top).map_err(|_| {
            format!(
                "{} is outside the git work tree {}",
                path.display(),
                self.top.display()
            )
        })?;
        Ok(self.dir.path().join("tree").join(relative))
    }
}

/// Run git in `dir` and return its stdout, or its stderr as the error.
fn git_output(dir: &Path, args: &[OsString]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|error| format!("failed to run git: {error}"))?;
    if !output.status.success() {
        let command = args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        return Err(git_error(&command, &output.stderr));
    }
    Ok(output.stdout)
}

/// Run git in `dir` with `input` on its stdin and return its stdout.
///
/// git answers as it reads (a hash per path, an object per id), so the input
/// is written from another thread while this one collects the output:
/// writing all of it first deadlocks once git's answers fill the stdout pipe
/// and git stops reading stdin.
fn git_with_input(dir: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("failed to run git: {error}"))?;
    let mut stdin = child.stdin.take().expect("git's stdin is piped");
    let (output, written) = std::thread::scope(|scope| {
        // The closure owns `stdin` and drops it once written, so git sees
        // the end of its input.
        let writer = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output();
        let written = writer.join().expect("writing git's stdin does not panic");
        (output, written)
    });
    let output = output.map_err(|error| format!("failed to run git: {error}"))?;
    // A git that failed explains itself; a write error (a broken pipe, as it
    // exited before reading everything) only matters when it did not.
    if !output.status.success() {
        return Err(git_error(&args.join(" "), &output.stderr));
    }
    written.map_err(|error| format!("failed to run git: {error}"))?;
    Ok(output.stdout)
}

/// Run git in `dir` and return its stdout as text.
fn git_text(dir: &Path, args: &[&str]) -> Result<String, String> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    String::from_utf8(git_output(dir, &args)?)
        .map_err(|error| format!("git printed non-UTF-8 output: {error}"))
}

fn git_error(command: &str, stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        format!("git {command} failed")
    } else {
        format!("git {command}: {stderr}")
    }
}

/// Connect honoring the URL's `sslmode` as libpq does: `disable` is plain,
/// `require` is TLS or nothing, `prefer` (the default) tries TLS and falls
/// back to a plain connection when that attempt fails — for instance on a
/// server that does not offer TLS, or when the TLS handshake itself fails —
/// and `allow` tries a plain connection first, then TLS.
///
/// libpq does not verify the certificate for `require` and `prefer`: it only
/// checks that the server presents one. Verifying would make a server with
/// a self-signed certificate unreachable — and `prefer` would then fall
/// back to a plain connection, sending the password and the migration SQL
/// in the clear where libpq keeps the connection encrypted.
///
/// The modes that do verify (`verify-ca`, `verify-full`) are not supported:
/// the connection library behind this CLI has no way to ask for them.
pub async fn connect(
    database_url: &str,
) -> Result<tokio_postgres::Client, Box<dyn std::error::Error>> {
    use tokio_postgres::config::SslMode;

    check_sslmode(database_url)?;
    // The connection library has no `allow`: parse the URL as `disable`, and
    // try TLS only when the plain connection fails, as libpq does.
    let allow = parameter(database_url, "sslmode").as_deref() == Some("allow");
    let parsed = if allow {
        database_url
            .replacen("sslmode='allow'", "sslmode=disable", 1)
            .replacen("sslmode=allow", "sslmode=disable", 1)
    } else {
        database_url.to_owned()
    };
    let config: tokio_postgres::Config = parsed
        .parse()
        .map_err(|e| format!("invalid DATABASE_URL: {e}"))?;
    if allow {
        return match connect_plain(&config).await {
            Ok(client) => Ok(client),
            Err(plain_err) => {
                let mut tls = config.clone();
                tls.ssl_mode(SslMode::Require);
                connect_tls(&tls).await.map_err(|e| {
                    format!("{e} (after a plain connection attempt failed: {plain_err})").into()
                })
            }
        };
    }
    match config.get_ssl_mode() {
        SslMode::Disable => connect_plain(&config).await,
        SslMode::Require => connect_tls(&config).await,
        _ => match connect_tls(&config).await {
            Ok(client) => Ok(client),
            Err(tls_err) => {
                eprintln!(
                    "typedpg: the TLS handshake failed ({}); falling back to an unencrypted \
                     connection — the password and the migration SQL will travel in clear",
                    tls_err
                );
                let mut plain = config.clone();
                plain.ssl_mode(SslMode::Disable);
                connect_plain(&plain)
                    .await
                    .map_err(|e| format!("{e} (after a TLS attempt failed: {tls_err})").into())
            }
        },
    }
}

/// The `sslmode` the URL asks for, when it is one this CLI cannot honor.
///
/// The connection library takes `disable`, `prefer` and `require`; the modes
/// that verify the server's certificate (`verify-ca`, `verify-full`) are
/// rejected by it with a message that says nothing about which parameter was
/// wrong. The CLI says it instead — and says what it can do.
fn check_sslmode(database_url: &str) -> Result<(), Box<dyn std::error::Error>> {
    let Some(value) = parameter(database_url, "sslmode") else {
        return Ok(());
    };
    match value.as_str() {
        "disable" | "prefer" | "require" | "allow" => Ok(()),
        other => Err(format!(
            "unsupported sslmode `{other}`: this CLI connects with `disable`, `allow`, `prefer` or \
             `require`, and never verifies the server's certificate"
        )
        .into()),
    }
}

/// The value of the `name` parameter in a libpq connection string or URL.
fn parameter(url: &str, name: &str) -> Option<String> {
    let value = if let Some(query) = url.split_once('?').map(|(_, q)| q) {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
    } else {
        url.split_whitespace()
            .find_map(|word| word.strip_prefix(&format!("{name}=")))
    }?;
    Some(value.trim_matches('\'').to_owned())
}

async fn connect_tls(
    config: &tokio_postgres::Config,
) -> Result<tokio_postgres::Client, Box<dyn std::error::Error>> {
    // libpq's `require` and `prefer`: the connection is encrypted, but the
    // certificate is not verified.
    let mut builder = native_tls::TlsConnector::builder();
    builder.danger_accept_invalid_certs(true);
    builder.danger_accept_invalid_hostnames(true);
    let tls_connector = builder.build()?;
    let tls = postgres_native_tls::MakeTlsConnector::new(tls_connector);
    let (client, connection) = config.connect(tls).await?;
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            eprintln!("Database connection error: {e}");
        }
    });
    Ok(client)
}

async fn connect_plain(
    config: &tokio_postgres::Config,
) -> Result<tokio_postgres::Client, Box<dyn std::error::Error>> {
    let (client, connection) = config.connect(tokio_postgres::NoTls).await?;
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            eprintln!("Database connection error: {e}");
        }
    });
    Ok(client)
}

/// Run `action` (any but `Create`, which needs no connection) with the
/// runner settings `config`.
pub async fn run_migrate_action(
    action: MigrateAction,
    client: &mut tokio_postgres::Client,
    source: &MigrationSource,
    config: &MigrationsConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        MigrateAction::Up => {
            let applied = migrate::run(client, source, config).await?;
            if applied.is_empty() {
                println!("No pending migrations");
            } else {
                for name in &applied {
                    println!("Applying {name}... done");
                }
                println!("Applied {} migration(s)", applied.len());
            }
        }
        MigrateAction::Status => {
            let statuses = migrate::status(client, source, config).await?;
            if statuses.is_empty() {
                println!("No migrations found");
            } else {
                for s in &statuses {
                    if s.applied {
                        let ts = s
                            .applied_at
                            .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
                            .unwrap_or_default();
                        let drift = if s.drifted { " [MODIFIED]" } else { "" };
                        println!("  \u{2713} {:<30} (applied {ts}){drift}", s.name);
                    } else {
                        println!("  \u{00b7} {:<30} (pending)", s.name);
                    }
                }
            }
        }
        MigrateAction::Down { name, force } => {
            let revert_name = match name {
                Some(name) => {
                    migrate::revert(client, source, &name, force, config).await?;
                    name
                }
                // The last applied one, chosen under the runner's lock.
                None => migrate::revert_last(client, source, force, config).await?,
            };
            println!("Reverting {revert_name}... done");
        }
        MigrateAction::Accept { name } => {
            migrate::accept(client, source, config, &name).await?;
            println!("Accepted {name}: its current file is recorded as applied (nothing ran)");
        }
        MigrateAction::Create { .. } => unreachable!(),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn dotenv_last_line_wins_and_the_environment_wins_over_it() {
        let entries = pairs(&[
            ("DATABASE_URL", "postgres://dev"),
            ("OTHER", "1"),
            ("DATABASE_URL", "postgres://prd"),
        ]);
        assert_eq!(
            dotenv_vars(entries.clone(), |_| false),
            pairs(&[("DATABASE_URL", "postgres://prd"), ("OTHER", "1")])
        );
        assert_eq!(
            dotenv_vars(entries, |key| key == "DATABASE_URL"),
            pairs(&[("OTHER", "1")])
        );
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap_or_else(|error| panic!("git {}: {error}", args.join(" ")));
        assert!(status.success(), "git {} failed", args.join(" "));
    }

    #[test]
    fn unchanged_from_ref_compares_the_working_files_with_the_ref() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        let first = root.join("0001_first.sql");
        let second = root.join("0002_second.sql");
        fs::write(&first, "CREATE TABLE a (id integer);\n").unwrap();
        fs::write(&second, "CREATE TABLE b (id integer);\n").unwrap();
        git(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "add",
                ".",
            ],
        );
        git(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-q",
                "-m",
                "two migrations",
            ],
        );

        // One identical, one modified, one added.
        fs::write(&second, "CREATE TABLE b (id bigint);\n").unwrap();
        let third = root.join("0003_third.sql");
        fs::write(&third, "CREATE TABLE c (id integer);\n").unwrap();
        let unchanged =
            unchanged_from_ref("HEAD", &[first.clone(), second.clone(), third.clone()]).unwrap();
        assert_eq!(unchanged, HashSet::from([first]));
    }

    #[test]
    fn unchanged_from_ref_ignores_comments_and_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        let commented = root.join("0001_commented.sql");
        let statement = root.join("0002_statement.sql");
        let marker = root.join("0003_marker.sql");
        fs::write(
            &commented,
            "CREATE TABLE a (\n    id integer,\n    at timestamptz\n);\n",
        )
        .unwrap();
        fs::write(&statement, "CREATE TABLE b (id integer);\n").unwrap();
        fs::write(&marker, "CREATE TABLE c (id integer);\n").unwrap();
        let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
        git(root, &[&identity[..], &["add", "."]].concat());
        git(
            root,
            &[&identity[..], &["commit", "-q", "-m", "three migrations"]].concat(),
        );

        // Comments and indentation are no drift, as the migration runner
        // sees it...
        fs::write(
            &commented,
            "-- No primary key: dimensions are nullable.\n\
             -- typedpg-lint: allow(table_without_primary_key)\n\
             CREATE TABLE a (id integer, at timestamptz); -- one line\n",
        )
        .unwrap();
        // ...a statement change is one...
        fs::write(&statement, "CREATE TABLE b (id bigint);\n").unwrap();
        // ...and the `-- no-transaction` marker decides how the file runs, so
        // adding it is one too.
        fs::write(&marker, "-- no-transaction\nCREATE TABLE c (id integer);\n").unwrap();

        let unchanged = unchanged_from_ref(
            "HEAD",
            &[commented.clone(), statement.clone(), marker.clone()],
        )
        .unwrap();
        assert_eq!(unchanged, HashSet::from([commented]));
    }

    #[test]
    fn unchanged_from_ref_counts_a_file_with_invalid_utf8_as_changed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        let file = root.join("0001_binary.sql");
        fs::write(&file, b"CREATE TABLE a (id integer);\n").unwrap();
        let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
        git(root, &[&identity[..], &["add", "."]].concat());
        git(
            root,
            &[&identity[..], &["commit", "-q", "-m", "one migration"]].concat(),
        );

        // A comment-only edit whose text is no UTF-8 normalizes to nothing.
        fs::write(&file, b"-- \xff\nCREATE TABLE a (id integer);\n").unwrap();
        let unchanged = unchanged_from_ref("HEAD", &[file]).unwrap();
        assert!(unchanged.is_empty(), "{unchanged:?}");
    }

    #[test]
    fn unchanged_from_ref_rejects_an_unknown_ref() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        let file = root.join("0001_first.sql");
        fs::write(&file, "CREATE TABLE a (id integer);\n").unwrap();
        git(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "add",
                ".",
            ],
        );
        git(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-q",
                "-m",
                "one migration",
            ],
        );
        let error = unchanged_from_ref("origin/nope", &[file]).unwrap_err();
        assert!(error.contains("origin/nope"), "{error}");
    }

    #[test]
    fn unchanged_from_ref_needs_a_git_repository() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("0001_first.sql");
        fs::write(&file, "CREATE TABLE a (id integer);\n").unwrap();
        let error = unchanged_from_ref("HEAD", &[file]).unwrap_err();
        assert!(error.contains("not in a git repository"), "{error}");
    }

    /// Regression for #332: git's answers to thousands of paths and blob ids
    /// overflow a pipe, which deadlocked a CLI writing all of git's input
    /// before reading any of its output.
    #[test]
    fn unchanged_from_ref_handles_more_answers_than_a_pipe_holds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        git(&root, &["init", "-q"]);
        // 3,000 paths of ~60 bytes feed `hash-object` ~180 KB and it answers
        // ~120 KB; `cat-file` answers ~330 KB. A Linux pipe holds 64 KiB.
        let files: Vec<PathBuf> = (1..=3000)
            .map(|i| {
                root.join(format!(
                    "{i:04}_a_migration_with_a_reasonably_descriptive_name.sql"
                ))
            })
            .collect();
        for (i, file) in files.iter().enumerate() {
            fs::write(
                file,
                format!("CREATE TABLE t{i} (id integer PRIMARY KEY);\n"),
            )
            .unwrap();
        }
        let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
        git(&root, &[&identity[..], &["add", "."]].concat());
        git(
            &root,
            &[&identity[..], &["commit", "-q", "-m", "migrations"]].concat(),
        );
        // A comment makes every blob differ, so `cat-file` reads them all,
        // and keeps every file unchanged for the migration runner.
        for (i, file) in files.iter().enumerate() {
            fs::write(
                file,
                format!("-- A comment is no drift.\nCREATE TABLE t{i} (id integer PRIMARY KEY);\n"),
            )
            .unwrap();
        }

        // A deadlock fails the test instead of hanging it.
        let (sender, receiver) = std::sync::mpsc::channel();
        let paths = files.clone();
        std::thread::spawn(move || {
            let _ = sender.send(unchanged_from_ref("HEAD", &paths));
        });
        let unchanged = receiver
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("unchanged_from_ref deadlocked")
            .unwrap();
        assert_eq!(unchanged, files.into_iter().collect::<HashSet<_>>());
    }
}
