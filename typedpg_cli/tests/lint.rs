//! `cargo typedpg lint` over `tests/lint_fixture`, in every format. The
//! expected documents are checked in; run with `BLESS=1` to rewrite them.
//!
//! The fixture is never built: the test only runs the CLI over its sources
//! and migrations.

use std::path::Path;
use std::process::Command;

fn bless() -> bool {
    ["BLESS", "TYPEDPG_BLESS"]
        .iter()
        .any(|v| std::env::var_os(v).is_some_and(|s| !s.is_empty() && s != "0"))
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap_or_else(|error| panic!("git {}: {error}", args.join(" ")));
    assert!(status.success(), "git {} failed", args.join(" "));
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

#[test]
fn lint_ignores_migrations_unchanged_from_a_ref() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixture = crate_dir.join("tests/lint_fixture");
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixture, dir.path());
    git(dir.path(), &["init", "-q"]);
    git(
        dir.path(),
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
        dir.path(),
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "fixture",
        ],
    );

    let output = Command::new(env!("CARGO_BIN_EXE_cargo-typedpg"))
        .args(["typedpg", "lint", "--manifest-path"])
        .arg(dir.path().join("Cargo.toml"))
        .args(["--previous-deployment", "HEAD"])
        .output()
        .expect("run `cargo-typedpg`");
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    // Every migration is unchanged from HEAD, so none of their statement
    // findings is reported...
    assert!(!stdout.contains("create_index_blocking"), "{stdout}");
    assert!(!stdout.contains("add_constraint_scan"), "{stdout}");
    // ...but the schema rules still report the current schema's problems,
    // with the fix in a new migration.
    assert!(stdout.contains("fk_without_index"), "{stdout}");
    assert!(
        stdout.contains(
            "CREATE INDEX CONCURRENTLY ON public.posts (author_id), in a new migration whose \
             first line is -- no-transaction"
        ),
        "{stdout}"
    );
    // ...while the queries are still linted, and failures are never dropped.
    assert!(stdout.contains("unbounded_write"), "{stdout}");
    assert!(stdout.contains("tests/ignored.rs:9:24"), "{stdout}");
    assert!(
        stderr.contains(
            "checked 11 queries and 4 migrations (4 unchanged from HEAD: statement rules skipped)"
        ),
        "{stderr}"
    );
}

#[test]
fn lint_ignores_a_migration_edited_only_by_comments() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("migrations")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "comment_edit_fixture"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[package.metadata.typedpg.database]
migrations = "./migrations"
"#,
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "").unwrap();
    let init = root.join("migrations/0001_init.sql");
    std::fs::write(
        &init,
        "CREATE TABLE cost_rollup (day date, total numeric);\n",
    )
    .unwrap();
    std::fs::write(
        root.join("migrations/0002_more.sql"),
        "ALTER TABLE cost_rollup ADD COLUMN note text;\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    commit_all(root, "deployed");

    // Both are findings of their files as last deployed.
    let (_, stdout, stderr) = lint_crate(root, &[]);
    assert!(
        stdout.contains("table_without_primary_key"),
        "{stderr}\n{stdout}"
    );
    assert!(
        stdout.contains("lock_without_timeout"),
        "{stderr}\n{stdout}"
    );

    // A comment-only edit is no drift: the file is still the deployed one,
    // and its allow comment is honored.
    std::fs::write(
        &init,
        "-- No primary key: dimensions are nullable, the key is UNIQUE NULLS NOT DISTINCT.\n\
         -- typedpg-lint: allow(table_without_primary_key)\n\
         CREATE TABLE cost_rollup (day date, total numeric);\n",
    )
    .unwrap();
    let (code, stdout, stderr) = lint_crate(root, &["--previous-deployment", "HEAD"]);
    assert_eq!(code, Some(0), "{stderr}\n{stdout}");
    assert!(!stdout.contains("table_without_primary_key"), "{stdout}");
    assert!(!stdout.contains("lock_without_timeout"), "{stdout}");
    assert!(
        stderr.contains("(2 unchanged from HEAD: statement rules skipped)"),
        "{stderr}"
    );
}

#[test]
fn lint_ignore_keeps_a_migrations_schema_findings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("migrations")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "lint_ignore_fixture"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[package.metadata.typedpg.database]
migrations = "./migrations"

[package.metadata.typedpg.lint]
ignore = ["migrations/0002_hazards.sql"]
"#,
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "").unwrap();
    std::fs::write(
        root.join("migrations/0001_init.sql"),
        "CREATE TABLE users (id integer PRIMARY KEY);\n\
         CREATE TABLE posts (id integer PRIMARY KEY, author_id integer);\n",
    )
    .unwrap();
    std::fs::write(
        root.join("migrations/0002_hazards.sql"),
        "CREATE INDEX users_id_idx ON users (id);\n\
         ALTER TABLE posts ADD CONSTRAINT posts_author_fk\n\
             FOREIGN KEY (author_id) REFERENCES users (id);\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_cargo-typedpg"))
        .args(["typedpg", "lint", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .output()
        .expect("run `cargo-typedpg`");
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}\n{stdout}");
    // The statement rules of the ignored migration are skipped...
    assert!(!stdout.contains("create_index_blocking"), "{stdout}");
    // ...but the schema rules still report, with the fix in a new migration.
    assert!(
        stdout.contains("warning[performance/fk_without_index]"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "CREATE INDEX CONCURRENTLY ON public.posts (author_id), in a new migration whose \
             first line is -- no-transaction"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("warning[performance/redundant_index]"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "DROP INDEX CONCURRENTLY users_id_idx, in a new migration whose first line is \
             -- no-transaction"
        ),
        "{stdout}"
    );
}

#[test]
fn lint_reports_a_migration_that_does_not_build_and_skips_its_queries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("migrations")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "broken_migration_fixture"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[package.metadata.typedpg.database]
migrations = "./migrations"
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("migrations/0001_init.sql"),
        "CREATE TABLE users (id integer PRIMARY KEY;\n",
    )
    .unwrap();
    // A query that does not analyze against any schema: it must not be
    // analyzed against a catalog that could not be built.
    std::fs::write(
        root.join("src/lib.rs"),
        r#"use typedpg::sql;

pub async fn run(pool: &typedpg::Pool) -> Result<(), typedpg::Error> {
    sql!(pool, "SELECT * FROM missing").execute().await?;
    Ok(())
}
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = lint_crate(root, &[]);
    assert_eq!(code, Some(1), "{stderr}\n{stdout}");
    // The migration that does not build is the one failure reported.
    assert!(
        stdout.contains("error: syntax error at or near \";\"\n  --> migrations"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("relation \"missing\" does not exist"),
        "{stdout}"
    );
    assert!(stderr.contains("✖ failed: 1 analysis error"), "{stderr}");
}

#[test]
fn lint_fix_rewrites_the_binding_rules() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixture = crate_dir.join("tests/lint_fixture");
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixture, dir.path());
    // The fixture's own source also has a binding the fix would rewrite;
    // this test isolates the two in the file it writes.
    std::fs::remove_file(dir.path().join("src/main.rs")).unwrap();
    let source = r#"//! The binding rules' fix, end to end.

use typedpg::sql;

pub async fn insert(tx: &typedpg::Transaction<'_>) -> Result<(), Box<dyn std::error::Error>> {
    sql!(
        tx,
        "INSERT INTO users (id, name) \
         VALUES ($id, $name) \
         ON CONFLICT (id) DO UPDATE \
            SET name = EXCLUDED.name",
        id = id,
        name = next,
    )
    .execute()
    .await?;
    Ok(())
}
"#;
    let path = dir.path().join("src/bindings.rs");
    std::fs::write(&path, source).unwrap();
    let manifest = dir.path().join("Cargo.toml");
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-typedpg"))
        .args(["typedpg", "lint", "--fix", "--manifest-path"])
        .arg(&manifest)
        .output()
        .expect("run `cargo-typedpg`");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("fixed 2 findings in 1 file"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        r#"//! The binding rules' fix, end to end.

use typedpg::sql;

pub async fn insert(tx: &typedpg::Transaction<'_>) -> Result<(), Box<dyn std::error::Error>> {
    sql!(
        tx,
        "INSERT INTO users (id, name) \
         VALUES ($id, $next) \
         ON CONFLICT (id) DO UPDATE \
            SET name = EXCLUDED.name",
    )
    .execute()
    .await?;
    Ok(())
}
"#
    );

    let output = Command::new(env!("CARGO_BIN_EXE_cargo-typedpg"))
        .args(["typedpg", "lint", "--manifest-path"])
        .arg(&manifest)
        .output()
        .expect("run `cargo-typedpg`");
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    assert!(!stdout.contains("redundant_binding"), "{stdout}");
    assert!(!stdout.contains("renaming_binding"), "{stdout}");
}

#[test]
fn lint_fix_removes_an_unused_returning_and_reports_the_call_sites() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("migrations")).unwrap();
    // No `lint` section: these rules keep their default levels (the shared
    // fixture turns them off).
    std::fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "call_site_fixture"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[package.metadata.typedpg.database]
migrations = "./migrations"
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("migrations/0001_init.sql"),
        "CREATE TABLE users (id integer PRIMARY KEY, org_id integer, name text);\n",
    )
    .unwrap();
    let source = r#"//! The call-site rules, end to end.

use typedpg::sql;

pub async fn run(pool: &typedpg::Pool) -> Result<(), Box<dyn std::error::Error>> {
    sql!(
        pool,
        "SELECT id FROM users WHERE org_id = $org",
        org = &org,
    )
    .fetch_one()
    .await?;
    sql!(
        pool,
        "INSERT INTO users (id, name) VALUES ($id, $name) RETURNING id",
        id = &id,
        name = &name,
    )
    .execute()
    .await?;
    Ok(())
}
"#;
    let path = root.join("src/main.rs");
    std::fs::write(&path, source).unwrap();
    let manifest = root.join("Cargo.toml");
    let run = |fix: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-typedpg"));
        command.args(["typedpg", "lint"]);
        if fix {
            command.arg("--fix");
        }
        command
            .arg("--manifest-path")
            .arg(&manifest)
            .output()
            .expect("run `cargo-typedpg`")
    };

    let output = run(false);
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}\n{stdout}");
    assert!(
        stdout.contains("error[correctness/fetch_one_multiple_rows]"),
        "{stdout}"
    );
    assert!(
        stdout.contains("info[redundant/unused_returning]"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "`.fetch_one()` fails with TooManyRows if this query returns a second row, and \
             nothing in the schema limits it to one"
        ),
        "{stdout}"
    );
    // The findings sit at the methods in the calling file, not in the SQL.
    assert!(stdout.contains("src/main.rs:11:6]"), "{stdout}");
    assert!(stdout.contains("src/main.rs:19:6]"), "{stdout}");

    let output = run(true);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("fixed 1 finding in 1 file"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        r#"//! The call-site rules, end to end.

use typedpg::sql;

pub async fn run(pool: &typedpg::Pool) -> Result<(), Box<dyn std::error::Error>> {
    sql!(
        pool,
        "SELECT id FROM users WHERE org_id = $org",
        org = &org,
    )
    .fetch_one()
    .await?;
    sql!(
        pool,
        "INSERT INTO users (id, name) VALUES ($id, $name)",
        id = &id,
        name = &name,
    )
    .execute()
    .await?;
    Ok(())
}
"#
    );

    let output = run(false);
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    assert!(!stdout.contains("unused_returning"), "{stdout}");
    assert!(stdout.contains("fetch_one_multiple_rows"), "{stdout}");
}

#[test]
fn lint_reports_the_call_of_a_bound_query() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("migrations")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "bound_call_fixture"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[package.metadata.typedpg.database]
migrations = "./migrations"
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("migrations/0001_init.sql"),
        "CREATE TABLE users (id integer PRIMARY KEY, org_id integer, name text);\n",
    )
    .unwrap();
    let path = root.join("src/main.rs");
    std::fs::write(
        &path,
        r#"//! A query bound to a local, called through the binding.
use typedpg::sql;

pub async fn run(pool: &typedpg::Pool) -> Result<(), Box<dyn std::error::Error>> {
    let query = sql!(pool, "SELECT id FROM users WHERE org_id = $org", org = &org);
    let _ = query.fetch_one().await?;
    Ok(())
}
"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-typedpg"))
        .args(["typedpg", "lint", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .output()
        .expect("run `cargo-typedpg`");
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}\n{stdout}");
    assert!(stdout.contains("src/main.rs:6:19]"), "{stdout}");
    assert!(
        stdout.contains("error[correctness/fetch_one_multiple_rows]"),
        "{stdout}"
    );
}

#[test]
fn an_escaping_bound_query_does_not_report_its_returning() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("migrations")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "escaping_call_fixture"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[package.metadata.typedpg.database]
migrations = "./migrations"
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("migrations/0001_init.sql"),
        "CREATE TABLE users (id integer PRIMARY KEY, name text);\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/main.rs"),
        r#"//! The query may be used in a way the calls do not show.
use typedpg::sql;

pub async fn run(pool: &typedpg::Pool, cond: bool) -> Result<(), Box<dyn std::error::Error>> {
    let query = sql!(
        pool,
        "INSERT INTO users (id, name) VALUES ($id, $name) RETURNING id",
        id = &id,
        name = &name,
    );
    if cond {
        query.execute().await?;
    } else {
        drop(query);
    }
    Ok(())
}
"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-typedpg"))
        .args(["typedpg", "lint", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .output()
        .expect("run `cargo-typedpg`");
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}\n{stdout}");
    assert!(!stdout.contains("unused_returning"), "{stdout}");
}

#[test]
fn a_macro_that_mentions_a_bound_query_does_not_report_its_returning() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("migrations")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "macro_call_fixture"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[package.metadata.typedpg.database]
migrations = "./migrations"
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("migrations/0001_init.sql"),
        "CREATE TABLE users (id integer PRIMARY KEY, name text);\n",
    )
    .unwrap();
    // The other branch hands the query to a macro, whose tokens the scan
    // cannot see into: the RETURNING may be needed there.
    std::fs::write(
        root.join("src/main.rs"),
        r#"//! A macro hides a use of the bound query.
use typedpg::sql;

pub async fn run(pool: &typedpg::Pool, cond: bool) -> Result<(), Box<dyn std::error::Error>> {
    let query = sql!(
        pool,
        "INSERT INTO users (id, name) VALUES ($id, $name) RETURNING id",
        id = &id,
        name = &name,
    );
    if cond {
        query.execute().await?;
    } else {
        println!("{}", fetch_id!(query));
    }
    Ok(())
}
"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-typedpg"))
        .args(["typedpg", "lint", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .output()
        .expect("run `cargo-typedpg`");
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}\n{stdout}");
    assert!(!stdout.contains("unused_returning"), "{stdout}");
}

#[test]
fn lint_fixture_reports_the_expected_documents() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let fixture = crate_dir.join("tests/lint_fixture");
    for (format, expected) in [
        ("human", "expected.txt"),
        ("json", "expected.json"),
        ("sarif", "expected.sarif"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-typedpg"))
            .args(["typedpg", "lint", "--manifest-path"])
            .arg(fixture.join("Cargo.toml"))
            .args(["--format", format])
            .output()
            .unwrap_or_else(|error| panic!("run `cargo-typedpg` for {format}: {error}"));
        let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{format}: expected exit status 1, got {:?}\nstderr:\n{stderr}",
            output.status
        );
        assert!(
            !stderr.contains(": error:"),
            "{format}: unexpected failure on stderr:\n{stderr}"
        );
        // The summary block: its timing is the only non-deterministic part,
        // so check the shape without pinning it.
        let lines: Vec<&str> = stderr.lines().collect();
        assert!(lines[0].starts_with("typedpg lint: "), "{format}: {stderr}");
        let checked = lines
            .iter()
            .find(|line| line.starts_with("  checked "))
            .unwrap_or_else(|| panic!("{format}: no checked line in:\n{stderr}"));
        assert!(checked.ends_with('s'), "{format}: {checked}");
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("  schema (default): ")),
            "{format}: {stderr}"
        );
        assert!(
            lines
                .last()
                .is_some_and(|line| line.starts_with("  ✖ failed: ")),
            "{format}: {stderr}"
        );
        let path = fixture.join(expected);
        if bless() {
            std::fs::write(&path, &stdout).expect("write the expected document");
        } else {
            let expected = std::fs::read_to_string(&path).unwrap_or_else(|error| {
                panic!(
                    "read {}: {error} — run with BLESS=1 to create it",
                    path.display()
                )
            });
            assert_eq!(
                stdout,
                expected,
                "{format}: stdout differs from {} — run with BLESS=1 to accept it",
                path.display()
            );
        }
    }
}

/// Commit everything in `dir`.
fn commit_all(dir: &Path, message: &str) {
    let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
    git(dir, &[&identity[..], &["add", "-A", "."]].concat());
    git(
        dir,
        &[&identity[..], &["commit", "-q", "-m", message]].concat(),
    );
}

/// A crate whose deployed code (the first commit) has `queries` in
/// `src/lib.rs` and `0001_init.sql`, and whose branch adds `migration` as
/// `0002_change.sql` and replaces the queries with `new_queries`.
fn deployed_crate(queries: &[&str], migration: &str, new_queries: &[&str]) -> tempfile::TempDir {
    let call = |query: &&str| format!("sql!(pool, {query:?})");
    deployed_crate_with(
        "",
        "",
        &queries.iter().map(call).collect::<Vec<_>>(),
        migration,
        &new_queries.iter().map(call).collect::<Vec<_>>(),
    )
}

/// [`deployed_crate`], with `config` appended to the database's
/// configuration, `init` to `0001_init.sql`, and the `sql!` invocations
/// written out.
fn deployed_crate_with(
    config: &str,
    init: &str,
    calls: &[String],
    migration: &str,
    new_calls: &[String],
) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("migrations")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "deployed_fixture"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[package.metadata.typedpg.database]
migrations = "./migrations"
"#
        .to_owned()
            + config,
    )
    .unwrap();
    let source = |calls: &[String]| {
        let mut source = String::from(
            "use typedpg::sql;\n\npub async fn run(pool: &typedpg::Pool) -> \
             Result<(), typedpg::Error> {\n",
        );
        for call in calls {
            source.push_str(&format!("    {call}.execute().await?;\n"));
        }
        source.push_str("    Ok(())\n}\n");
        source
    };
    std::fs::write(root.join("src/lib.rs"), source(calls)).unwrap();
    std::fs::write(
        root.join("migrations/0001_init.sql"),
        "CREATE TYPE status AS ENUM ('active', 'blocked');\n\
         CREATE TABLE users (\n\
             id integer PRIMARY KEY,\n\
             email text NOT NULL,\n\
             name text NOT NULL,\n\
             status status NOT NULL,\n\
             age integer\n\
         );\n"
            .to_owned()
            + init,
    )
    .unwrap();
    git(root, &["init", "-q"]);
    commit_all(root, "deployed");
    std::fs::write(root.join("migrations/0002_change.sql"), migration).unwrap();
    std::fs::write(root.join("src/lib.rs"), source(new_calls)).unwrap();
    dir
}

/// `cargo typedpg lint` over `dir` with `args`: its exit code, stdout and
/// stderr.
fn lint_crate(dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-typedpg"))
        .args(["typedpg", "lint", "--manifest-path"])
        .arg(dir.join("Cargo.toml"))
        .args(args)
        .output()
        .expect("run `cargo-typedpg`");
    (
        output.status.code(),
        String::from_utf8(output.stdout).expect("stdout is UTF-8"),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn deployed_query_breakage_reports_what_the_deployed_code_trips_on() {
    let queries = [
        "SELECT email FROM users WHERE id = $id",
        "SELECT name, status FROM users",
        "SELECT * FROM users",
        "UPDATE users SET age = $age WHERE id = 1",
    ];
    let migration = "ALTER TABLE users DROP COLUMN email;\n\
         ALTER TABLE users ALTER COLUMN name DROP NOT NULL;\n\
         ALTER TYPE status ADD VALUE 'deleted';\n\
         ALTER TABLE users ALTER COLUMN age TYPE bigint;\n";
    let calls: Vec<String> = queries
        .iter()
        .map(|query| format!("sql!(pool, {query:?})"))
        .collect();
    // The deployed code decodes `status` into a Rust enum of its labels.
    let dir = deployed_crate_with(
        "\n[package.metadata.typedpg.types]\nstatus = \"crate::Status\"\n",
        "",
        &calls,
        migration,
        // The branch removed every query: the deployed code still runs them.
        &[],
    );
    let (code, stdout, stderr) = lint_crate(dir.path(), &["--previous-deployment", "HEAD"]);
    assert_eq!(code, Some(1), "{stderr}\n{stdout}");
    let findings = stdout
        .matches("error[correctness/deployed_query_breakage]")
        .count();
    // One per query and statement that breaks it.
    assert_eq!(findings, 8, "{stdout}");
    for expected in [
        // No longer analyzes, with PostgreSQL's message; on the statement.
        "migrations/0002_change.sql:1:1",
        "this migration breaks the deployed query at src/lib.rs:4 (HEAD): it no longer runs: \
         column \"email\" does not exist",
        "result column \"name\" may now be NULL",
        // The deployed sources don't define `crate::Status`: what its
        // `FromStr` decodes can't be read.
        "result column \"status\" may now be 'deleted', a label typedpg could not tell the \
         deployed code's crate::Status has (it is not defined in the deployed sources typedpg \
         reads): decoding it may fail",
        "this migration breaks the deployed query at src/lib.rs:6 (HEAD): result column \"email\" \
         is gone",
        "migrations/0002_change.sql:4:1",
        "parameter $age changes from integer to bigint",
        "first deploy code that works with both schemas, then the migration (expand/contract)",
    ] {
        assert!(stdout.contains(expected), "{expected}\n{stdout}");
    }

    // Without the flag, the rule has nothing to compare with.
    let (_, stdout, _) = lint_crate(dir.path(), &[]);
    assert!(!stdout.contains("deployed_query_breakage"), "{stdout}");

    // Unmapped, `status` decodes into a `String`, which takes the new label:
    // the two queries reading it are not broken by the ALTER TYPE.
    let unmapped = deployed_crate(&queries, migration, &[]);
    let (_, stdout, _) = lint_crate(unmapped.path(), &["--previous-deployment", "HEAD"]);
    assert_eq!(
        stdout
            .matches("error[correctness/deployed_query_breakage]")
            .count(),
        6,
        "{stdout}"
    );
    assert!(!stdout.contains("'deleted'"), "{stdout}");

    // The flag's old name still works, and reports the same.
    let (code, alias_stdout, stderr) =
        lint_crate(dir.path(), &["--ignore-migrations-from", "HEAD"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        alias_stdout
            .matches("error[correctness/deployed_query_breakage]")
            .count(),
        8,
        "{alias_stdout}"
    );
    assert!(
        stderr.contains("(1 unchanged from HEAD: statement rules skipped)"),
        "{stderr}"
    );
}

/// The `deployed_query_breakage` findings of a crate whose deployed code
/// maps `status` to `path`, with `files` (path, text) next to a
/// `src/lib.rs` that reads `status` (`files` may add to it), and whose
/// branch adds the label 'deleted'.
fn new_label_findings(path: &str, files: &[(&str, &str)]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("migrations")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\nname = \"labels_fixture\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
             publish = false\n\n[workspace]\n\n[package.metadata.typedpg.database]\n\
             migrations = \"./migrations\"\n\n[package.metadata.typedpg.types]\n\
             status = \"{path}\"\n"
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("migrations/0001_init.sql"),
        "CREATE TYPE status AS ENUM ('active', 'blocked');\n\
         CREATE TABLE users (id integer PRIMARY KEY, status status NOT NULL);\n",
    )
    .unwrap();
    let query = "\npub async fn statuses(pool: &typedpg::Pool) -> Result<(), typedpg::Error> {\n    \
                 typedpg::sql!(pool, \"SELECT status FROM users WHERE id = 1\").fetch_all().await?;\n    \
                 Ok(())\n}\n";
    let mut lib = String::new();
    for (file, text) in files {
        if *file == "src/lib.rs" {
            lib.push_str(text);
            continue;
        }
        let file = root.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    lib.push_str(query);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), lib).unwrap();
    git(root, &["init", "-q"]);
    commit_all(root, "deployed");
    std::fs::write(
        root.join("migrations/0002_change.sql"),
        "ALTER TYPE status ADD VALUE 'deleted';\n",
    )
    .unwrap();
    // The branch's own code no longer has the type at all: only the
    // deployed sources count.
    std::fs::write(root.join("src/lib.rs"), "").unwrap();
    let (_, stdout, stderr) = lint_crate(root, &["--previous-deployment", "HEAD"]);
    assert!(!stdout.contains("failed"), "{stdout}\n{stderr}");
    stdout
        .lines()
        .filter(|line| line.contains("[correctness/deployed_query_breakage]"))
        .map(|line| {
            line.split_once("(HEAD): ")
                .map_or(line, |(_, message)| message)
                .to_owned()
        })
        .collect()
}

/// A `FromStr` for `Status` matching `arms` (the deployed code's `crate::Status`).
fn status_from_str(variants: &str, arms: &str) -> String {
    format!(
        "use std::str::FromStr;\n\n\
         #[derive(Debug, Clone, Copy)]\npub enum Status {{\n{variants}\n}}\n\n\
         impl FromStr for Status {{\n    type Err = String;\n\n    \
         fn from_str(s: &str) -> Result<Self, Self::Err> {{\n        match s {{\n{arms}\n        \
         }}\n    }}\n}}\n"
    )
}

const MISSING: &str = "result column \"status\" may now be 'deleted', a label the deployed code's \
                       crate::Status does not have: decoding it fails";

fn unknown(why: &str) -> String {
    format!(
        "result column \"status\" may now be 'deleted', a label typedpg could not tell the \
         deployed code's crate::Status has ({why}): decoding it may fail"
    )
}

#[test]
fn deployed_query_breakage_reads_the_labels_the_deployed_enum_parses() {
    // The deployed `FromStr` already parses the new label: the expand step
    // was deployed, the migration breaks nothing (#343).
    let with = status_from_str(
        "    Active,\n    Blocked,\n    Deleted,",
        "            \"active\" => Ok(Status::Active),\n            \
         \"blocked\" => Ok(Self::Blocked),\n            \
         \"deleted\" => Ok(Status::Deleted),\n            \
         other => Err(format!(\"unknown status: {other}\")),",
    );
    assert_eq!(
        new_label_findings("crate::Status", &[("src/lib.rs", &with)]),
        Vec::<String>::new()
    );
    // A `cfg_attr` that applies no `cfg` leaves nothing out.
    let attributed = "#![cfg_attr(docsrs, feature(doc_cfg))]\n".to_owned()
        + &with.replace(
            "    Deleted,",
            "    #[cfg_attr(feature = \"serde\", serde(rename = \"deleted\"))]\n    Deleted,",
        );
    assert_eq!(
        new_label_findings("crate::Status", &[("src/lib.rs", &attributed)]),
        Vec::<String>::new()
    );
    // It doesn't: decoding the label fails.
    let without = status_from_str(
        "    Active,\n    Blocked,",
        "            \"active\" => Ok(Status::Active),\n            \
         \"blocked\" => Ok(Status::Blocked),\n            \
         other => Err(format!(\"unknown status: {other}\")),",
    );
    assert_eq!(
        new_label_findings("crate::Status", &[("src/lib.rs", &without)]),
        [MISSING]
    );
    // An `|` pattern, and a `_` arm returning the error, block bodies.
    let or = status_from_str(
        "    Active,\n    Gone,",
        "            \"active\" => { Ok(Status::Active) }\n            \
         \"blocked\" | \"deleted\" => Ok(Status::Gone),\n            \
         _ => Err(String::from(\"unknown\")),",
    );
    assert_eq!(
        new_label_findings("crate::Status", &[("src/lib.rs", &or)]),
        Vec::<String>::new()
    );
    // A `_` arm that decodes takes every label.
    let fallback = status_from_str(
        "    Active,\n    Other,",
        "            \"active\" => Ok(Status::Active),\n            _ => Ok(Status::Other),",
    );
    assert_eq!(
        new_label_findings("crate::Status", &[("src/lib.rs", &fallback)]),
        Vec::<String>::new()
    );
}

#[test]
fn deployed_query_breakage_finds_the_deployed_enum_through_modules() {
    // `crate::models::status::Status`, in `models/mod.rs` and
    // `models/status.rs`; its `FromStr` in another module, naming it by an
    // import and the trait by its full path.
    let enumeration = "#[derive(Debug, Clone, Copy)]\npub enum Status {\n    Active,\n    \
                       Blocked,\n    Deleted,\n}\n";
    let parse = |extra: &str| {
        format!(
            "use crate::models::status::Status;\n\n\
             impl std::str::FromStr for Status {{\n    type Err = ();\n\n    \
             fn from_str(text: &str) -> Result<Status, ()> {{\n        match text {{\n            \
             \"active\" => Ok(Status::Active),\n            \"blocked\" => Ok(Status::Blocked),\n{extra}\
             \n            _ => Err(()),\n        }}\n    }}\n}}\n"
        )
    };
    let run = |path: &str, parse: &str| {
        new_label_findings(
            path,
            &[
                (
                    "src/lib.rs",
                    "pub mod models;\nmod parse;\npub use models::status::Status as Mapped;\n",
                ),
                ("src/models/mod.rs", "pub mod status;\n"),
                ("src/models/status.rs", enumeration),
                ("src/parse.rs", parse),
            ],
        )
    };
    let with = parse("            \"deleted\" => Ok(Status::Deleted),");
    assert_eq!(
        run("crate::models::status::Status", &with),
        Vec::<String>::new()
    );
    // Through the `pub use … as` re-export.
    assert_eq!(run("crate::Mapped", &with), Vec::<String>::new());
    // Without the label, through the module path: reported.
    assert_eq!(
        run("crate::models::status::Status", &parse("")),
        [MISSING.replace("crate::Status", "crate::models::status::Status")]
    );
}

#[test]
fn deployed_query_breakage_reads_the_enum_of_each_crate_with_a_query() {
    let with = status_from_str(
        "    Active,\n    Deleted,",
        "            \"active\" => Ok(Status::Active),\n            \
         \"deleted\" => Ok(Status::Deleted),\n            _ => Err(String::new()),",
    );
    let without = status_from_str(
        "    Active,",
        "            \"active\" => Ok(Status::Active),\n            _ => Err(String::new()),",
    );
    // A binary running the same query decodes into its own `crate::Status`,
    // which lacks the label: a label must parse in every crate with a
    // query (the type is read per crate, not per query).
    let binary = without.clone()
        + "\npub async fn binary(pool: &typedpg::Pool) -> Result<(), typedpg::Error> {\n    \
           typedpg::sql!(pool, \"SELECT status FROM users WHERE id = 1\").fetch_all().await?;\n    \
           Ok(())\n}\n\n\
           fn main() {}\n";
    assert_eq!(
        new_label_findings(
            "crate::Status",
            &[("src/lib.rs", &with), ("src/main.rs", &binary)]
        ),
        [MISSING]
    );
    // A binary without one doesn't count, whatever it imports.
    assert_eq!(
        new_label_findings(
            "crate::Status",
            &[
                ("src/lib.rs", &with),
                ("src/main.rs", "use labels_fixture::*;\n\nfn main() {}\n")
            ]
        ),
        Vec::<String>::new()
    );
}

/// A `FromStr` for an enum `name` (variants Red/Green/Blue) whose match
/// arms are `arms`, with `{T}` standing for `name`.
fn rust_enum_from_str(name: &str, arms: &str) -> String {
    format!(
        "use std::str::FromStr;\n\n\
         #[derive(Debug, Clone, Copy)]\npub enum {name} {{\n    Red,\n    Green,\n    Blue,\n}}\n\n\
         impl FromStr for {name} {{\n    type Err = String;\n\n    \
         fn from_str(s: &str) -> Result<Self, Self::Err> {{\n        match s {{\n{}\n        \
         }}\n    }}\n}}\n",
        arms.replace("{T}", name)
    )
}

/// The `deployed_query_breakage` findings of a workspace whose deployed
/// commit has package `paints/` (manifest `paints`, library source
/// `paints_prefix` plus a query reading `color`) and, when `colors` is
/// given, crate `colors/` with that library source; whose branch adds
/// the label 'blue' without committing it.
fn workspace_label_findings(
    workspace: &str,
    paints: &str,
    paints_prefix: &str,
    colors: Option<&str>,
) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("paints/src")).unwrap();
    std::fs::create_dir_all(root.join("paints/migrations")).unwrap();
    std::fs::write(root.join("Cargo.toml"), workspace).unwrap();
    std::fs::write(root.join("paints/Cargo.toml"), paints).unwrap();
    std::fs::write(
        root.join("paints/migrations/0001_init.sql"),
        "CREATE TYPE color AS ENUM ('red', 'green');\n\
         CREATE TABLE paints (id integer PRIMARY KEY, color color NOT NULL);\n",
    )
    .unwrap();
    let query = "\npub async fn color_of(pool: &typedpg::Pool) -> Result<(), typedpg::Error> {\n    \
                 typedpg::sql!(pool, \"SELECT color FROM paints WHERE id = 1\").fetch_all().await?;\n    \
                 Ok(())\n}\n";
    std::fs::write(
        root.join("paints/src/lib.rs"),
        format!("{paints_prefix}{query}"),
    )
    .unwrap();
    if let Some(colors) = colors {
        std::fs::create_dir_all(root.join("colors/src")).unwrap();
        std::fs::write(
            root.join("colors/Cargo.toml"),
            "[package]\nname = \"colors\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
             publish = false\n",
        )
        .unwrap();
        std::fs::write(root.join("colors/src/lib.rs"), colors).unwrap();
    }
    git(root, &["init", "-q"]);
    commit_all(root, "deployed");
    std::fs::write(
        root.join("paints/migrations/0002_blue.sql"),
        "ALTER TYPE color ADD VALUE 'blue';\n",
    )
    .unwrap();
    // The branch's own code no longer has the query: only the deployed
    // sources count.
    std::fs::write(root.join("paints/src/lib.rs"), "").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-typedpg"))
        .args(["typedpg", "lint", "--manifest-path"])
        .arg(root.join("paints/Cargo.toml"))
        .args(["--previous-deployment", "HEAD"])
        .output()
        .expect("run `cargo-typedpg`");
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains("failed"), "{stdout}\n{stderr}");
    stdout
        .lines()
        .filter(|line| line.contains("[correctness/deployed_query_breakage]"))
        .map(|line| {
            line.split_once("(HEAD): ")
                .map_or(line, |(_, message)| message)
                .to_owned()
        })
        .collect()
}

#[test]
fn deployed_query_breakage_reads_a_type_mapped_by_another_crate() {
    let arms_with_blue = "\"red\" => Ok({T}::Red),\n            \
                          \"green\" => Ok({T}::Green),\n            \
                          \"blue\" => Ok({T}::Blue),\n            \
                          other => Err(format!(\"unknown color: {other}\")),";
    let arms_without_blue = "\"red\" => Ok({T}::Red),\n            \
                             \"green\" => Ok({T}::Green),\n            \
                             other => Err(format!(\"unknown color: {other}\")),";
    let paints = |name: &str, dependencies: &str, path: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
             publish = false\n{dependencies}\n[package.metadata.typedpg.database]\n\
             migrations = \"./migrations\"\n\n[package.metadata.typedpg.types]\n\
             color = \"{path}\"\n"
        )
    };
    let workspace = "[workspace]\nmembers = [\"colors\", \"paints\"]\n";
    let path_dep = "[dependencies]\ncolors = { path = \"../colors\" }\n";
    let with_blue = rust_enum_from_str("Color", arms_with_blue);
    let without_blue = rust_enum_from_str("Color", arms_without_blue);

    // The mapped type lives in the `colors` crate, a path dependency: its
    // deployed `FromStr` already parses 'blue', so nothing is broken.
    assert_eq!(
        workspace_label_findings(
            workspace,
            &paints("paints", path_dep, "colors::Color"),
            "",
            Some(&with_blue),
        ),
        Vec::<String>::new()
    );
    // It doesn't: decoding 'blue' fails, naming the mapped path.
    assert_eq!(
        workspace_label_findings(
            workspace,
            &paints("paints", path_dep, "colors::Color"),
            "",
            Some(&without_blue),
        ),
        [
            "result column \"color\" may now be 'blue', a label the deployed code's \
          colors::Color does not have: decoding it fails"
        ]
    );
    // Renamed, the dependency is still named by its Rust name.
    assert_eq!(
        workspace_label_findings(
            workspace,
            &paints(
                "paints",
                "[dependencies]\ncolour = { package = \"colors\", path = \"../colors\" }\n",
                "colour::Color",
            ),
            "",
            Some(&with_blue),
        ),
        Vec::<String>::new()
    );
    // Inherited from `[workspace.dependencies]`, whose path is relative
    // to the workspace root.
    let inherited_workspace = "[workspace]\nmembers = [\"colors\", \"paints\"]\n\n\
                              [workspace.dependencies]\ncolors = { path = \"colors\" }\n";
    assert_eq!(
        workspace_label_findings(
            inherited_workspace,
            &paints(
                "paints",
                "[dependencies]\ncolors = { workspace = true }\n",
                "colors::Color",
            ),
            "",
            Some(&with_blue),
        ),
        Vec::<String>::new()
    );
    // The package's own name names its library crate (`db::Kind`).
    let kind = rust_enum_from_str("Kind", arms_with_blue);
    assert_eq!(
        workspace_label_findings(
            "[workspace]\nmembers = [\"paints\"]\n",
            &paints("db", "", "db::Kind"),
            &kind,
            None,
        ),
        Vec::<String>::new()
    );
    // A registry dependency's sources are not in the checkout: unreadable,
    // saying so, never that the type lacks the label.
    assert_eq!(
        workspace_label_findings(
            "[workspace]\nmembers = [\"paints\"]\n",
            &paints(
                "paints",
                "[dependencies]\ncolors = { version = \"1.0\" }\n",
                "colors::Color",
            ),
            "",
            None,
        ),
        [
            "result column \"color\" may now be 'blue', a label typedpg could not tell the \
          deployed code's colors::Color has (`colors` is not a path dependency of the \
          package): decoding it may fail"
        ]
    );
}

#[test]
fn deployed_query_breakage_says_when_it_cannot_read_the_deployed_enum() {
    // Derived (or macro-generated): its `FromStr` isn't written out.
    let derived = "#[derive(Debug, Clone, Copy, strum::EnumString)]\npub enum Status {\n    \
                   Active,\n    Blocked,\n    Deleted,\n}\n";
    assert_eq!(
        new_label_findings("crate::Status", &[("src/lib.rs", derived)]),
        [unknown(
            "no `impl FromStr` for it is written in the deployed sources: a derive or a macro \
             may generate it"
        )]
    );
    // Not the package's own crate, nor a path dependency of it.
    assert_eq!(
        new_label_findings("other_crate::Status", &[]),
        [
            unknown("`other_crate` is not a path dependency of the package")
                .replace("crate::Status has", "other_crate::Status has")
        ]
    );
    // From a glob import.
    assert_eq!(
        new_label_findings(
            "crate::Status",
            &[("src/lib.rs", "pub use other_crate::*;\n")]
        ),
        [unknown("a glob import or a macro may define it")]
    );
    // Not a `match` on the text.
    let lookup = "use std::str::FromStr;\n\n#[derive(Debug, Clone, Copy)]\npub enum Status { \
                  Active, Blocked, Deleted }\n\nimpl FromStr for Status {\n    type Err = ();\n    \
                  fn from_str(s: &str) -> Result<Self, ()> {\n        \
                  TABLE.iter().find(|(l, _)| *l == s).map(|(_, v)| *v).ok_or(())\n    }\n}\n\n\
                  static TABLE: [(&str, Status); 1] = [(\"active\", Status::Active)];\n";
    assert_eq!(
        new_label_findings("crate::Status", &[("src/lib.rs", lookup)]),
        [unknown("its `FromStr` is not a `match` on the text")]
    );
    // An arm with a guard.
    let guarded = status_from_str(
        "    Active,\n    Deleted,",
        "            \"active\" => Ok(Status::Active),\n            \
         \"deleted\" if allowed() => Ok(Status::Deleted),\n            \
         _ => Err(String::new()),",
    ) + "\nfn allowed() -> bool { true }\n";
    assert_eq!(
        new_label_findings("crate::Status", &[("src/lib.rs", &guarded)]),
        [unknown(
            "a guard, a `#[cfg]` or an expression typedpg does not read decides whether its `FromStr` parses it"
        )]
    );
}

#[test]
fn deployed_query_breakage_treats_a_cfg_gated_label_as_possibly_absent() {
    // An arm behind `#[cfg]`: the build may not have it.
    let arm = status_from_str(
        "    Active,\n    Deleted,",
        "            \"active\" => Ok(Status::Active),\n            \
         #[cfg(feature = \"deleted\")]\n            \"deleted\" => Ok(Status::Deleted),\n            \
         _ => Err(String::new()),",
    );
    assert_eq!(
        new_label_findings("crate::Status", &[("src/lib.rs", &arm)]),
        [unknown(
            "a guard, a `#[cfg]` or an expression typedpg does not read decides whether its `FromStr` parses it"
        )]
    );
    // A variant behind `#[cfg]`.
    let variant = status_from_str(
        "    Active,\n    #[cfg(feature = \"deleted\")]\n    Deleted,",
        "            \"active\" => Ok(Status::Active),\n            \
         \"deleted\" => Ok(Status::Deleted),\n            _ => Err(String::new()),",
    );
    assert_eq!(
        new_label_findings("crate::Status", &[("src/lib.rs", &variant)]),
        [unknown(
            "a guard, a `#[cfg]` or an expression typedpg does not read decides whether its `FromStr` parses it"
        )]
    );
    // The impl, or the type, behind `#[cfg]`.
    let gated_impl = status_from_str(
        "    Active,\n    Deleted,",
        "            \"deleted\" => Ok(Status::Deleted),\n            _ => Err(String::new()),",
    )
    .replace("impl FromStr", "#[cfg(feature = \"parse\")]\nimpl FromStr");
    assert_eq!(
        new_label_findings("crate::Status", &[("src/lib.rs", &gated_impl)]),
        [unknown("its `FromStr` depends on `#[cfg]`")]
    );
    let gated_type = status_from_str(
        "    Active,\n    Deleted,",
        "            \"deleted\" => Ok(Status::Deleted),\n            _ => Err(String::new()),",
    )
    .replace("pub enum", "#[cfg(feature = \"status\")]\npub enum");
    assert_eq!(
        new_label_findings("crate::Status", &[("src/lib.rs", &gated_type)]),
        [unknown("it depends on `#[cfg]`")]
    );
}

#[test]
fn deployed_query_breakage_reports_an_insert_and_honors_its_level() {
    let dir = deployed_crate(
        &["INSERT INTO users (id, email, name, status) VALUES ($id, $email, $name, 'active')"],
        "ALTER TABLE users ADD COLUMN tenant integer NOT NULL;\n",
        &[],
    );
    let (_, stdout, stderr) = lint_crate(dir.path(), &["--previous-deployment", "HEAD"]);
    assert!(
        stdout.contains(
            "null value in column \"tenant\" of relation \"users\" violates not-null constraint"
        ),
        "{stdout}\n{stderr}"
    );

    // `fail_on` and the level apply as to any rule.
    let manifest = dir.path().join("Cargo.toml");
    let mut config = std::fs::read_to_string(&manifest).unwrap();
    config.push_str("\n[package.metadata.typedpg.lint]\ndeployed_query_breakage = \"error\"\n");
    std::fs::write(&manifest, config).unwrap();
    let (code, stdout, _) = lint_crate(dir.path(), &["--previous-deployment", "HEAD"]);
    assert_eq!(code, Some(1), "{stdout}");
    assert!(
        stdout.contains("error[correctness/deployed_query_breakage]"),
        "{stdout}"
    );
}

#[test]
fn deployed_query_breakage_accepts_a_compatible_migration() {
    let dir = deployed_crate(
        &[
            "SELECT id, email, name, status, age FROM users WHERE id = $id",
            "INSERT INTO users (id, email, name, status) VALUES ($id, $email, $name, 'active')",
            "UPDATE users SET age = $age WHERE id = $id",
        ],
        // Expand: a nullable column, a defaulted NOT NULL one, a new table
        // and an index change nothing for the deployed code.
        "ALTER TABLE users ADD COLUMN bio text;\n\
         ALTER TABLE users ADD COLUMN score integer NOT NULL DEFAULT 0;\n\
         CREATE TABLE posts (id integer PRIMARY KEY);\n\
         CREATE INDEX users_name_idx ON users (name);\n",
        &["SELECT id, bio, score FROM users"],
    );
    let (code, stdout, stderr) = lint_crate(dir.path(), &["--previous-deployment", "HEAD"]);
    assert_eq!(code, Some(0), "{stderr}\n{stdout}");
    assert!(!stdout.contains("deployed_query_breakage"), "{stdout}");
}

#[test]
fn deployed_query_breakage_analyzes_a_query_as_its_roles() {
    let dir = deployed_crate_with(
        "roles = [\"app\"]\n",
        "CREATE ROLE app;\n\
         CREATE ROLE reporting;\n\
         GRANT SELECT ON users TO app, reporting;\n",
        &[
            // As the database's configured role.
            r#"sql!(pool, "SELECT id FROM users")"#.to_owned(),
            // As the call site's.
            r#"sql!(role = "reporting", pool, "SELECT name FROM users")"#.to_owned(),
        ],
        "REVOKE SELECT ON users FROM reporting;\n\
         ALTER TABLE users ENABLE ROW LEVEL SECURITY;\n",
        &[],
    );
    let (code, stdout, stderr) = lint_crate(dir.path(), &["--previous-deployment", "HEAD"]);
    assert_eq!(code, Some(1), "{stderr}\n{stdout}");
    assert_eq!(
        stdout
            .matches("error[correctness/deployed_query_breakage]")
            .count(),
        2,
        "{stdout}"
    );
    for expected in [
        "migrations/0002_change.sql:1:1",
        "this migration breaks the deployed query at src/lib.rs:5 (HEAD): it no longer runs as \
         role \"reporting\": permission denied for table users",
        "migrations/0002_change.sql:2:1",
        "this migration breaks the deployed query at src/lib.rs:4 (HEAD): it sees no row of users \
         as role \"app\": row-level security applies to the role and no policy lets it SELECT",
    ] {
        assert!(stdout.contains(expected), "{expected}\n{stdout}");
    }
}

/// A crate in a temporary directory: `Cargo.toml` with `metadata` appended,
/// one migration and `src/main.rs`.
fn small_crate(metadata: &str, migration: &str, main: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("migrations")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        format!(
            r#"[package]
name = "small_fixture"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[package.metadata.typedpg.database]
migrations = "./migrations"
{metadata}"#
        ),
    )
    .unwrap();
    std::fs::write(root.join("migrations/0001_init.sql"), migration).unwrap();
    std::fs::write(root.join("src/main.rs"), main).unwrap();
    dir
}

#[test]
fn fetch_value_calls_are_checked_like_fetch_one() {
    let dir = small_crate(
        "",
        "CREATE TABLE users (id integer PRIMARY KEY, org_id integer, name text);\n",
        r#"use typedpg::sql;

pub async fn run(pool: &typedpg::Pool, org: i32) -> Result<(), Box<dyn std::error::Error>> {
    let _ = sql!(pool, "SELECT id FROM users WHERE org_id = $org", org = &org).fetch_value().await?;
    let _ = sql!(pool, "SELECT name FROM users WHERE org_id = $org", org = &org)
        .fetch_value_optional()
        .await?;
    let _ = sql!(pool, "SELECT name FROM users WHERE id = $org", org = &org).fetch_value().await?;
    Ok(())
}
"#,
    );
    let (code, stdout, stderr) = lint_crate(dir.path(), &[]);
    assert_eq!(code, Some(1), "{stderr}\n{stdout}");
    assert_eq!(
        stdout
            .matches("error[correctness/fetch_one_multiple_rows]")
            .count(),
        2,
        "{stdout}"
    );
    for expected in [
        "`.fetch_value()` fails with TooManyRows",
        "`.fetch_value_optional()` fails with TooManyRows",
    ] {
        assert!(stdout.contains(expected), "{expected}\n{stdout}");
    }
}

#[test]
fn a_fetch_value_or_stream_call_is_a_known_use_of_a_bound_query() {
    // Every use is a method the rules know: the query does not escape, so
    // `unused_returning` judges it — and stays quiet, because the rows are
    // read.
    let dir = small_crate(
        "",
        "CREATE TABLE users (id integer PRIMARY KEY, name text);\n",
        r#"use typedpg::sql;

pub async fn run(pool: &typedpg::Pool, cond: bool) -> Result<(), Box<dyn std::error::Error>> {
    let insert = sql!(pool, "INSERT INTO users (id, name) VALUES (1, 'a') RETURNING id");
    if cond {
        insert.execute().await?;
    } else {
        let _ = insert.fetch_value().await?;
    }
    let only_execute = sql!(pool, "INSERT INTO users (id, name) VALUES (2, 'b') RETURNING id");
    only_execute.execute().await?;
    let streamed = sql!(pool, "SELECT id FROM users WHERE id = 1");
    let _ = streamed.fetch_stream().await?;
    Ok(())
}
"#,
    );
    let (code, stdout, stderr) = lint_crate(dir.path(), &[]);
    assert_eq!(code, Some(0), "{stderr}\n{stdout}");
    // Only the query whose every call is `execute()` reports its RETURNING.
    assert_eq!(
        stdout.matches("info[redundant/unused_returning]").count(),
        1,
        "{stdout}"
    );
    assert!(stdout.contains("src/main.rs:11:18]"), "{stdout}");
    // Streaming a single-row query is not `fetch_all_single_row`'s concern.
    assert!(!stdout.contains("fetch_all_single_row"), "{stdout}");
}

#[test]
fn an_invalid_lint_key_fails_the_run() {
    let dir = small_crate(
        "\n[package.metadata.typedpg.lint]\nbogus_rule = \"error\"\n",
        "CREATE TABLE users (id integer PRIMARY KEY);\n",
        "fn main() {}\n",
    );
    for format in ["human", "json", "sarif"] {
        let (code, stdout, stderr) = lint_crate(dir.path(), &["--format", format]);
        assert_eq!(code, Some(1), "{format}: {stderr}\n{stdout}");
        assert!(
            format!("{stdout}{stderr}")
                .contains("unknown key `bogus_rule` in [package.metadata.typedpg.lint]"),
            "{format}: {stderr}\n{stdout}"
        );
        assert!(!stderr.contains("no findings"), "{format}: {stderr}");
        assert!(!stderr.contains("doesn't compile"), "{format}: {stderr}");
        assert!(
            stderr.contains("typedpg lint: invalid configuration, nothing was checked"),
            "{format}: {stderr}"
        );
        assert!(
            stderr.contains("✖ failed: the configuration is invalid"),
            "{format}: {stderr}"
        );
    }
}

#[test]
fn deployed_query_breakage_checks_a_deployed_copy_in() {
    let dir = deployed_crate_with(
        "",
        "",
        &[
            r#"copy_in!(pool, "users (id, email, name, status, age)", rows { id, email, name, status, age })"#
                .to_owned(),
        ],
        "ALTER TABLE users ADD CONSTRAINT users_age_positive CHECK (age > 0);\n",
        &[],
    );
    let (code, stdout, stderr) = lint_crate(dir.path(), &["--previous-deployment", "HEAD"]);
    assert_eq!(code, Some(1), "{stderr}\n{stdout}");
    assert_eq!(
        stdout
            .matches("error[correctness/deployed_query_breakage]")
            .count(),
        1,
        "{stdout}"
    );
    let expected = "this migration breaks the deployed query at src/lib.rs:4 (HEAD): its COPY into \
                    users writes column age, which CHECK constraint \"users_age_positive\" now \
                    limits it to at least 1: writing another value fails";
    assert!(stdout.contains(expected), "{expected}\n{stdout}");
}

#[test]
fn lint_analyzes_each_query_as_its_roles() {
    let dir = deployed_crate_with(
        "roles = [\"app\"]\n",
        "CREATE ROLE app;\n\
         CREATE ROLE reporting;\n\
         GRANT SELECT ON users TO reporting;\n",
        &[],
        "",
        &[
            // As the database's configured role, which may not read it.
            r#"sql!(pool, "SELECT id FROM users")"#.to_owned(),
            // As the call site's, which may.
            r#"sql!(role = "reporting", pool, "SELECT name FROM users")"#.to_owned(),
            r#"copy_in!(pool, "users (id, email, name, status)", rows { id, email, name, status })"#
                .to_owned(),
            r#"copy_in!(role = "nobody", pool, "users (id)", rows { id })"#.to_owned(),
        ],
    );
    let (code, stdout, stderr) = lint_crate(dir.path(), &[]);
    assert_eq!(code, Some(1), "{stderr}\n{stdout}");
    let all = format!("{stdout}{stderr}");
    for expected in [
        "error: permission denied for table users\n   ╭─[src/lib.rs:4:17]",
        "help: grant it in a migration: GRANT SELECT (id) ON public.users TO app;",
        "error: permission denied for table users\n   ╭─[src/lib.rs:6:21]",
        "help: grant it in a migration: GRANT INSERT (id, email, name, status) ON public.users \
         TO app;",
        "error: role \"nobody\" does not exist (typedpg knows only a fresh PostgreSQL's objects \
         and what the migrations create; declare an object created outside them in the \
         database's `extra_migrations`)\n   ╭─[src/lib.rs:7:38]",
        "failed: 3 analysis errors",
    ] {
        assert!(all.contains(expected), "{expected}\n{all}");
    }
    // The call site's role may read it.
    assert!(!all.contains("src/lib.rs:5:"), "{all}");
}
