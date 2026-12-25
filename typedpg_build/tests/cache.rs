//! A workspace built with sccache through a series of changes: what each one
//! compiles again, and that what the program was compiled to is what the
//! schema says after it.
//!
//! Needs `sccache` in the `PATH`. Without it the test says so and passes,
//! unless `TYPEDPG_REQUIRE_SCCACHE` is set.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The workspace: `base` ← `users` ← `app`, and `made`, whose query a
/// `macro_rules!` makes, ← `after`, which uses it. `base` also queries a
/// second database, checked as a role.
const FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        r#"[workspace]
resolver = "3"
members = ["base", "users", "made", "after", "app"]
[profile.dev]
debug = false
"#,
    ),
    (
        "migrations/0002_schema.sql",
        "CREATE TABLE items (id int NOT NULL, note text NOT NULL);
         CREATE TYPE mood AS ENUM ('ok', 'sad');
         CREATE TABLE users (id int NOT NULL, name text NOT NULL, mood mood NOT NULL);
         CREATE FUNCTION label(v bigint) RETURNS bigint LANGUAGE sql AS 'SELECT 1::bigint';",
    ),
    (
        "other/0001_schema.sql",
        "CREATE ROLE app_role;
         CREATE TABLE logs (id int NOT NULL, line text);
         GRANT SELECT ON logs TO app_role;",
    ),
    (
        "base/src/lib.rs",
        r#"/// The type of a row's field, without running the query.
pub fn type_of<R, T>(
    _: impl Future<Output = Result<R, typedpg::Error>>,
    _: fn(&R) -> &T,
) -> &'static str {
    std::any::type_name::<T>()
}

pub fn pool() -> typedpg::__private::tokio_postgres::Client {
    unreachable!("never polled")
}

pub fn types() -> Vec<&'static str> {
    vec![
        type_of(async { typedpg::sql!(pool(), "SELECT note FROM items").fetch_one().await }, |r| &r.note),
        type_of(
            async { typedpg::sql!(db = other, pool(), "SELECT line FROM logs").fetch_one().await },
            |r| &r.line,
        ),
    ]
}

#[cfg(test)]
mod tests;
"#,
    ),
    ("base/src/tests.rs", "#[test]\nfn unit() {}\n"),
    ("base/tests/it.rs", "#[test]\nfn it() {}\n"),
    (
        "users/src/lib.rs",
        r#"use base::{pool, type_of};
use typedpg::sql;

pub fn types() -> Vec<&'static str> {
    let mut types = base::types();
    types.push(type_of(async { sql!(pool(), "SELECT name FROM users").fetch_one().await }, |r| &r.name));
    types.push(type_of(async { sql!(pool(), "SELECT label(1) AS v").fetch_one().await }, |r| &r.v));
    types
}

pub async fn moods(mood: Mood) -> Result<u64, typedpg::Error> {
    sql!(pool(), "DELETE FROM users WHERE mood = $mood").execute().await
}

pub struct Mood;
impl std::fmt::Display for Mood {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ok")
    }
}
"#,
    ),
    (
        "made/src/lib.rs",
        r#"macro_rules! note {
    ($pool:expr) => { typedpg::sql!($pool, "SELECT note FROM items WHERE id = 1") };
}

pub fn types() -> Vec<&'static str> {
    vec![base::type_of(async { note!(base::pool()).fetch_one().await }, |r| &r.note)]
}
"#,
    ),
    (
        "after/src/lib.rs",
        "pub fn types() -> Vec<&'static str> {\n    made::types()\n}\n",
    ),
    (
        "app/src/main.rs",
        "fn main() {\n    let types = [users::types(), after::types()].concat();\n    println!(\"{}\", types.join(\"|\"));\n}\n",
    ),
];

const RECORD: &str = "fn main() {\n    typedpg_build::record_queries();\n}\n";
const TRACK: &str = "fn main() {\n    typedpg::build::track_migrations();\n}\n";

const TEXT: &str = "alloc::string::String";
const NULLABLE_TEXT: &str = "core::option::Option<alloc::string::String>";

struct Workspace {
    dir: PathBuf,
    port: u16,
    /// How much of sccache's log was read.
    log_read: usize,
}

/// What a build did.
struct Build {
    /// The workspace's libraries compiled, and those the cache returned.
    compiled: BTreeSet<String>,
    reused: BTreeSet<String>,
    /// The types the program was compiled to, in [`FILES`]' order: the
    /// item's note, the log's line, the user's name, `label`'s result and
    /// the note again, from the macro.
    types: Vec<String>,
    stderr: String,
}

impl Workspace {
    fn new() -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cache-workspace");
        // The builds of the last run: only `target` and the lockfile are
        // worth keeping, the cache must start empty.
        for made in ["migrations", "other", "cache", "sccache.log"] {
            let path = dir.join(made);
            let _ = std::fs::remove_dir_all(&path).or_else(|_| std::fs::remove_file(&path));
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("a free port")
            .port();
        let workspace = Workspace {
            dir,
            port,
            log_read: 0,
        };
        for (path, text) in FILES {
            workspace.write(path, text);
        }
        for name in ["base", "users", "made", "after"] {
            workspace.write(&format!("{name}/Cargo.toml"), &manifest(name, ""));
            workspace.write(&format!("{name}/build.rs"), RECORD);
        }
        workspace.write(
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
             [dependencies]\nusers = { path = \"../users\" }\nafter = { path = \"../after\" }\n",
        );
        let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.lock");
        std::fs::copy(lock, workspace.dir.join("Cargo.lock")).expect("copy Cargo.lock");
        workspace
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.dir.join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create directory");
        std::fs::write(path, text).expect("write file");
    }

    fn remove(&self, path: &str) {
        std::fs::remove_file(self.dir.join(path)).expect("remove file");
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        // A cache configured outside (a shared one) is neither used nor
        // written to.
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("SCCACHE_") {
                command.env_remove(name);
            }
        }
        command
            .current_dir(&self.dir)
            .env("RUSTC_WRAPPER", "sccache")
            .env("CARGO_INCREMENTAL", "0")
            .env("CARGO_TARGET_DIR", self.dir.join("target"))
            .env("SCCACHE_DIR", self.dir.join("cache"))
            .env("SCCACHE_SERVER_PORT", self.port.to_string())
            .env("SCCACHE_LOG", "debug")
            .env("SCCACHE_ERROR_LOG", self.dir.join("sccache.log"))
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS");
        command
    }

    fn cargo(&mut self, arguments: &[&str]) -> (Output, BTreeSet<String>, BTreeSet<String>) {
        let output = self
            .command("cargo")
            .args(arguments)
            .output()
            .expect("run cargo");
        let log = std::fs::read(self.dir.join("sccache.log")).unwrap_or_default();
        let new = String::from_utf8_lossy(&log[self.log_read..]).into_owned();
        self.log_read = log.len();
        let named = |what: &str| {
            (new.lines())
                .filter(|line| line.contains(what))
                .filter_map(|line| Some(line.split_once('[')?.1))
                .flat_map(|line| line.split('['))
                .filter_map(|part| Some(part.split_once("]: ")?.0.to_owned()))
                .filter(|name| ["base", "users", "made", "after"].contains(&name.as_str()))
                .collect()
        };
        (output, named("Cache miss"), named("Cache hit"))
    }

    /// Builds and runs the program.
    fn build(&mut self) -> Build {
        let (output, compiled, reused) = self.cargo(&["run"]);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stderr}");
        let types = String::from_utf8_lossy(&output.stdout);
        Build {
            compiled,
            reused,
            types: types.trim().split('|').map(str::to_owned).collect(),
            stderr,
        }
    }

    /// Builds what must not compile, and gives the errors.
    fn fail(&mut self) -> String {
        let (output, ..) = self.cargo(&["build"]);
        assert!(!output.status.success(), "it compiled");
        String::from_utf8_lossy(&output.stderr).into_owned()
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = self.command("sccache").arg("--stop-server").output();
    }
}

fn manifest(name: &str, configuration: &str) -> String {
    let typedpg = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the repository");
    let depends = match name {
        "users" | "made" => "base = { path = \"../base\" }\n",
        "after" => "made = { path = \"../made\" }\n",
        _ => "",
    };
    // Both build scripts' crates, so that changing scripts changes only them.
    format!(
        r#"[package]
name = "{name}"
version = "0.0.0"
edition = "2024"

[dependencies]
typedpg = {{ path = '{0}/typedpg' }}
{depends}
[build-dependencies]
typedpg = {{ path = '{0}/typedpg' }}
typedpg_build = {{ path = '{0}/typedpg_build' }}

[package.metadata.typedpg.database]
migrations = "../migrations"

[package.metadata.typedpg.types]
mood = "crate::Mood"

[package.metadata.typedpg.databases.other.database]
migrations = "../other"
roles = ["app_role"]
{configuration}"#,
        typedpg.display()
    )
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

#[test]
fn a_migration_compiles_again_only_what_it_affects() {
    if Command::new("sccache").arg("--version").output().is_err() {
        assert!(
            std::env::var_os("TYPEDPG_REQUIRE_SCCACHE").is_none(),
            "sccache is not in the PATH"
        );
        eprintln!("skipped: sccache is not in the PATH");
        return;
    }
    let mut w = Workspace::new();
    let original = [TEXT, NULLABLE_TEXT, TEXT, "i64", TEXT];

    let first = w.build();
    assert_eq!(first.types, original);
    // The build says which crate doesn't gain, and why.
    assert!(
        first
            .stderr
            .contains("src/lib.rs: the queries `macro_rules! note` makes"),
        "{}",
        first.stderr
    );

    // Nothing the queries read: everything comes from the cache but the
    // crate whose query a macro makes, and the one after it.
    w.write(
        "migrations/0003_coupons.sql",
        "CREATE TABLE coupons (code text);",
    );
    let unrelated = w.build();
    assert_eq!(unrelated.types, original);
    assert_eq!(unrelated.reused, set(&["base", "users"]));
    assert!(
        unrelated.compiled.contains("made"),
        "{:?}",
        unrelated.compiled
    );

    // Nullability, by an added migration: also through the macro.
    w.write(
        "migrations/0004_note.sql",
        "ALTER TABLE items ALTER note DROP NOT NULL;",
    );
    let nullable = [NULLABLE_TEXT, NULLABLE_TEXT, TEXT, "i64", NULLABLE_TEXT];
    let built = w.build();
    assert_eq!(built.types, nullable);
    assert!(built.compiled.contains("base"));

    // Only `users`' query: `base`, before it, is reused. The type, by a
    // changed migration.
    w.write(
        "migrations/0004_note.sql",
        "ALTER TABLE items ALTER note DROP NOT NULL;
         ALTER TABLE users ALTER name TYPE bigint USING 1;",
    );
    let built = w.build();
    assert_eq!(built.types[2], "i64");
    assert!(built.reused.contains("base"));
    assert!(built.compiled.contains("users"));

    // A migration removed: back to the first compilations.
    w.remove("migrations/0004_note.sql");
    let built = w.build();
    assert_eq!(built.types, original);
    assert_eq!(built.compiled, set(&[]));

    // One inserted before the others: the table was created by it, with
    // another type, and `IF NOT EXISTS` keeps it.
    let schema = FILES[1]
        .1
        .replace("CREATE TABLE items", "CREATE TABLE IF NOT EXISTS items");
    w.write("migrations/0002_schema.sql", &schema);
    assert_eq!(w.build().types, original);
    w.write(
        "migrations/0001_items.sql",
        "CREATE TABLE items (id int NOT NULL, note bigint);",
    );
    let built = w.build();
    let bigint = "core::option::Option<i64>";
    assert_eq!([&built.types[0], &built.types[4]], [bigint, bigint]);
    // Renamed to run last, where it does not apply: the files' contents are
    // the same, only their order changes.
    w.remove("migrations/0001_items.sql");
    w.write(
        "migrations/0010_items.sql",
        "CREATE TABLE IF NOT EXISTS items (id int NOT NULL, note bigint);",
    );
    let built = w.build();
    assert_eq!([&built.types[0], &built.types[4]], [TEXT, TEXT]);
    w.remove("migrations/0010_items.sql");

    // A function whose argument matches better is the one called.
    w.write(
        "migrations/0005_label.sql",
        "CREATE FUNCTION label(v int) RETURNS text LANGUAGE sql AS 'SELECT ''x''';",
    );
    let built = w.build();
    assert_eq!(built.types[3], TEXT);
    assert!(built.reused.contains("base"));

    // An enum's labels are in the generated code.
    w.write(
        "migrations/0006_mood.sql",
        "ALTER TYPE mood ADD VALUE 'new';",
    );
    let built = w.build();
    assert!(built.compiled.contains("users"));
    assert!(built.reused.contains("base"));

    // The second database's schema.
    w.write(
        "other/0002_line.sql",
        "ALTER TABLE logs ALTER line SET NOT NULL;",
    );
    assert_eq!(w.build().types[1], TEXT);

    // What the role may read.
    w.write(
        "other/0003_revoke.sql",
        "REVOKE SELECT ON logs FROM app_role;",
    );
    let errors = w.fail();
    assert!(
        errors.contains("permission denied for table logs"),
        "{errors}"
    );
    w.remove("other/0003_revoke.sql");

    // A table dropped.
    w.write("migrations/0007_drop.sql", "DROP TABLE users;");
    let errors = w.fail();
    assert!(
        errors.contains("relation \"users\" does not exist"),
        "{errors}"
    );
    w.remove("migrations/0007_drop.sql");
    let built = w.build();
    assert_eq!(built.types[1..3], [TEXT, TEXT]);

    // Only the configuration: of a recorded query, and of the macro's.
    w.write(
        "base/Cargo.toml",
        &manifest("base", "\n[package.metadata.typedpg.databases.other.types]\n\"pg_catalog.text\" = \"Box<str>\"\n"),
    );
    assert_eq!(w.build().types[1], "alloc::boxed::Box<str>");
    w.write("base/Cargo.toml", &manifest("base", ""));
    let mapped = manifest("made", "").replace(
        "mood = \"crate::Mood\"",
        "\"pg_catalog.text\" = \"Box<str>\"",
    );
    w.write("made/Cargo.toml", &mapped);
    let built = w.build();
    assert_eq!(
        [&built.types[1], &built.types[4]],
        [TEXT, "alloc::boxed::Box<str>"]
    );
    w.write("made/Cargo.toml", &manifest("made", ""));
    let before = w.build();

    // Editing a test compiles neither the library nor what depends on it.
    for test in ["base/src/tests.rs", "base/tests/it.rs"] {
        w.write(test, "#[test]\nfn edited() {}\n");
        let built = w.build();
        assert_eq!(built.compiled, set(&[]), "{test}");
        assert_eq!(built.reused, set(&[]), "{test}");
        assert!(
            !built.stderr.contains("Compiling"),
            "{test}: {}",
            built.stderr
        );
    }

    // Back to `track_migrations`, in the same `target`: the record left
    // there is not read, and a migration is still seen.
    for name in ["base", "users", "made", "after"] {
        w.write(&format!("{name}/build.rs"), TRACK);
    }
    let built = w.build();
    assert_eq!(built.types, before.types);
    // It still works, and says what replaces it.
    assert!(
        built
            .stderr
            .contains("use of deprecated function `typedpg::build::track_migrations`")
            && built.stderr.contains("typedpg_build::record_queries()"),
        "{}",
        built.stderr
    );
    // Where warnings are errors, in the build script too, that is one.
    let strict = manifest("base", "\n[lints.rust]\nwarnings = \"deny\"\n");
    w.write("base/Cargo.toml", &strict);
    let errors = w.fail();
    assert!(
        errors.contains("error: use of deprecated function `typedpg::build::track_migrations`"),
        "{errors}"
    );
    w.write("base/Cargo.toml", &manifest("base", ""));
    w.write(
        "migrations/0008_note.sql",
        "ALTER TABLE items ALTER note DROP NOT NULL;",
    );
    let built = w.build();
    assert_eq!(
        [&built.types[0], &built.types[4]],
        [NULLABLE_TEXT, NULLABLE_TEXT]
    );
    assert!(built.compiled.contains("base"));
}
