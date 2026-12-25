//! A workspace built with [Forge](https://github.com/0xtlt/forge) through a
//! series of changes, as `cache.rs` does with sccache: Forge takes the
//! directories a build script watches for inputs of the crate, and finds a
//! crate in its store without expanding the macros again.
//!
//! Needs `forge` in the `PATH`. Without it the test says so and passes,
//! unless `TYPEDPG_REQUIRE_FORGE` is set.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// `base` ← `users`; `made`, whose query a macro of `base` makes; `embed`,
/// which embeds the migrations; `app`, which uses them all. `base` has a
/// query in a test.
const FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nresolver = \"3\"\nmembers = [\"base\", \"users\", \"made\", \"embed\", \"app\"]\n\
         [profile.dev]\ndebug = false\n",
    ),
    (
        "migrations/0002_schema.sql",
        "CREATE TABLE items (id int NOT NULL, note text NOT NULL);
         CREATE TABLE users (id int NOT NULL, name text NOT NULL);",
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

#[macro_export]
macro_rules! note {
    ($pool:expr) => { typedpg::sql!($pool, "SELECT note FROM items WHERE id = 1") };
}

pub fn note() -> &'static str {
    type_of(async { typedpg::sql!(pool(), "SELECT note FROM items").fetch_one().await }, |r| &r.note)
}
"#,
    ),
    (
        "base/tests/it.rs",
        r#"use base::{pool, type_of};

#[test]
fn it() {
    let note = type_of(
        async { typedpg::sql!(pool(), "SELECT note FROM items WHERE id = 2").fetch_one().await },
        |r| &r.note,
    );
    println!("test={note}");
}
"#,
    ),
    (
        "users/src/lib.rs",
        r#"pub fn types() -> Vec<&'static str> {
    let name = base::type_of(
        async { typedpg::sql!(base::pool(), "SELECT name FROM users").fetch_one().await },
        |r| &r.name,
    );
    vec![base::note(), name]
}
"#,
    ),
    (
        "made/src/lib.rs",
        r#"pub fn note() -> &'static str {
    base::type_of(async { base::note!(base::pool()).fetch_one().await }, |r| &r.note)
}
"#,
    ),
    (
        "embed/src/lib.rs",
        r#"pub fn migrations() -> String {
    typedpg::embed_migrations!("../migrations").migrations().len().to_string()
}
"#,
    ),
    (
        "app/src/main.rs",
        r#"fn main() {
    let types = users::types();
    println!("{}|{}|{}|{}", types[0], types[1], made::note(), embed::migrations());
}
"#,
    ),
];

const TEXT: &str = "alloc::string::String";
const NULLABLE_TEXT: &str = "core::option::Option<alloc::string::String>";

struct Workspace {
    dir: PathBuf,
}

struct Build {
    /// The type of the item's note, of the user's name, of the note from the
    /// macro, and how many migrations are embedded.
    says: Vec<String>,
    stderr: String,
}

impl Build {
    fn said(&self) -> [&str; 4] {
        [&self.says[0], &self.says[1], &self.says[2], &self.says[3]]
    }

    /// The workspace's libraries Forge compiled.
    fn compiled(&self) -> Vec<&'static str> {
        self.libraries("miss")
    }

    /// Those it took from its store.
    fn reused(&self) -> Vec<&'static str> {
        self.libraries("hit")
    }

    fn libraries(&self, outcome: &str) -> Vec<&'static str> {
        ["base", "embed", "made", "users"]
            .into_iter()
            .filter(|name| {
                self.stderr
                    .lines()
                    .any(|l| l.starts_with("forge:") && l.contains(&format!(" {outcome} {name} ")))
            })
            .collect()
    }
}

impl Workspace {
    fn new() -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("forge-workspace");
        // Only `target` and Forge's directory are worth keeping.
        let _ = std::fs::remove_dir_all(dir.join("migrations"));
        let workspace = Workspace { dir };
        for (path, text) in FILES {
            workspace.write(path, text);
        }
        for (name, depends) in [
            ("base", ""),
            ("users", "base"),
            ("made", "base"),
            ("embed", ""),
        ] {
            workspace.write(&format!("{name}/Cargo.toml"), &manifest(depends));
            workspace.write(
                &format!("{name}/build.rs"),
                "fn main() {\n    typedpg_build::record_queries();\n}\n",
            );
        }
        let depends: String = ["users", "made", "embed"]
            .map(|n| format!("{n} = {{ path = \"../{n}\" }}\n"))
            .concat();
        workspace.write(
            "app/Cargo.toml",
            &format!("[package]\nname = \"app\"\nedition = \"2024\"\n[dependencies]\n{depends}"),
        );
        for name in ["base", "users", "made", "embed"] {
            let path = format!("{name}/Cargo.toml");
            let text = std::fs::read_to_string(workspace.dir.join(&path)).unwrap();
            workspace.write(&path, &text.replace("NAME", name));
        }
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

    fn output(&self, program: &str, arguments: &[&str]) -> Output {
        let mut command = Command::new(program);
        // A cache configured outside is neither used nor written to.
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if text.starts_with("SCCACHE_") || text.starts_with("FORGE_") {
                command.env_remove(&name);
            }
        }
        for name in [
            "RUSTC_WRAPPER",
            "CC",
            "CXX",
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
        ] {
            command.env_remove(name);
        }
        if let Some(home) = std::env::var_os("FORGE_HOME") {
            // Its backend and toolchain.
            command.env("FORGE_HOME", home);
        }
        command
            .args(arguments)
            .current_dir(&self.dir)
            .env("CARGO_TARGET_DIR", self.dir.join("target"))
            .env("CARGO_INCREMENTAL", "0")
            .env("FORGE_VERBOSE", "1")
            .output()
            .unwrap_or_else(|e| panic!("run {program}: {e}"))
    }

    fn run(&self, program: &str) -> Build {
        let output = self.output(program, &["run"]);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stderr}");
        let says = String::from_utf8_lossy(&output.stdout);
        Build {
            says: says.trim().split('|').map(str::to_owned).collect(),
            stderr,
        }
    }

    /// What the query in `base`'s test was compiled to.
    fn test(&self) -> String {
        let output = self.output(
            "forge",
            &["test", "-p", "base", "--test", "it", "--", "--nocapture"],
        );
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let said = text
            .lines()
            .find_map(|l| Some(l.split_once("test=")?.1.trim().to_owned()));
        said.unwrap_or_else(|| panic!("{text}"))
    }
}

fn manifest(depends: &str) -> String {
    let typedpg = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the repository")
        .display();
    let depends = match depends {
        "" => String::new(),
        name => format!("{name} = {{ path = \"../{name}\" }}\n"),
    };
    format!(
        "[package]\nname = \"NAME\"\nedition = \"2024\"\n\
         [dependencies]\ntypedpg = {{ path = '{typedpg}/typedpg' }}\n{depends}\
         [build-dependencies]\ntypedpg_build = {{ path = '{typedpg}/typedpg_build' }}\n\
         [package.metadata.typedpg.database]\nmigrations = \"../migrations\"\n"
    )
}

#[test]
fn forge_reuses_what_a_migration_does_not_affect_and_nothing_else() {
    if Command::new("forge")
        .arg("--forge-version")
        .output()
        .is_err()
    {
        assert!(
            std::env::var_os("TYPEDPG_REQUIRE_FORGE").is_none(),
            "forge is not in the PATH"
        );
        eprintln!("skipped: forge is not in the PATH");
        return;
    }
    let w = Workspace::new();
    w.run("forge");
    // The store may have had the first ones from a run before.
    let first = w.run("forge");
    assert_eq!(first.said(), [TEXT, TEXT, TEXT, "1"]);
    assert_eq!(w.test(), TEXT);

    // Nothing changed: Cargo asks for the crates, Forge has them.
    let same = w.run("forge");
    assert_eq!(same.compiled(), [""; 0], "{}", same.stderr);
    assert!(same.reused().contains(&"base"), "{}", same.stderr);

    // An added migration no query reads: only what reads the migrations
    // itself is compiled.
    w.write(
        "migrations/0003_coupons.sql",
        "CREATE TABLE coupons (code text);",
    );
    let unrelated = w.run("forge");
    assert_eq!(unrelated.said(), [TEXT, TEXT, TEXT, "2"]);
    assert_eq!(
        unrelated.reused(),
        ["base", "users"],
        "{}",
        unrelated.stderr
    );
    assert_eq!(unrelated.compiled(), ["embed", "made"]);

    // Added, and it changes a recorded query, the macro's and the test's.
    let nullable = "ALTER TABLE items ALTER note DROP NOT NULL;";
    w.write("migrations/0004_note.sql", nullable);
    let built = w.run("forge");
    assert_eq!(built.said(), [NULLABLE_TEXT, TEXT, NULLABLE_TEXT, "3"]);
    assert_eq!(w.test(), NULLABLE_TEXT);

    // Changed: only `users`' query is affected.
    let name = "ALTER TABLE users ALTER name TYPE bigint USING 1;";
    w.write("migrations/0004_note.sql", &format!("{nullable}\n{name}"));
    let built = w.run("forge");
    assert_eq!(built.said(), [NULLABLE_TEXT, "i64", NULLABLE_TEXT, "3"]);
    assert!(built.reused().contains(&"base"), "{}", built.stderr);

    // Removed.
    w.remove("migrations/0004_note.sql");
    assert_eq!(w.run("forge").said(), [TEXT, TEXT, TEXT, "2"]);
    assert_eq!(w.test(), TEXT);

    // Only the configuration, of the crate whose query a macro makes.
    let configured = std::fs::read_to_string(w.dir.join("made/Cargo.toml")).unwrap();
    let mapped = "[package.metadata.typedpg.types]\n\"pg_catalog.text\" = \"Box<str>\"\n";
    w.write("made/Cargo.toml", &format!("{configured}{mapped}"));
    assert_eq!(
        w.run("forge").said(),
        [TEXT, TEXT, "alloc::boxed::Box<str>", "2"]
    );
    w.write("made/Cargo.toml", &configured);
    assert_eq!(w.run("forge").said(), [TEXT, TEXT, TEXT, "2"]);

    // Plain Cargo in the same `target`, and back, a migration each time.
    w.write("migrations/0004_note.sql", nullable);
    assert_eq!(
        w.run("cargo").said(),
        [NULLABLE_TEXT, TEXT, NULLABLE_TEXT, "3"]
    );
    let idle = w.run("cargo");
    assert!(!idle.stderr.contains("Compiling"), "{}", idle.stderr);
    w.remove("migrations/0004_note.sql");
    assert_eq!(w.run("forge").said(), [TEXT, TEXT, TEXT, "2"]);
    w.write("migrations/0005_note.sql", nullable);
    assert_eq!(
        w.run("forge").said(),
        [NULLABLE_TEXT, TEXT, NULLABLE_TEXT, "3"]
    );
    w.remove("migrations/0005_note.sql");
    assert_eq!(w.run("cargo").said(), [TEXT, TEXT, TEXT, "2"]);

    // Without a store there is nothing to reuse: nothing runs in vain.
    let without = ["build", "--no-store"];
    assert!(w.output("forge", &without).status.success());
    assert!(w.output("forge", &without).status.success());
    let idle = w.output("forge", &without);
    let idle = String::from_utf8_lossy(&idle.stderr);
    assert!(!idle.contains("Compiling"), "{idle}");

    // A clean `target`, with the store kept, and a migration added since.
    w.write("migrations/0006_note.sql", nullable);
    for name in ["base", "users", "made", "embed"] {
        assert!(w.output("cargo", &["clean", "-p", name]).status.success());
    }
    assert_eq!(
        w.run("forge").said(),
        [NULLABLE_TEXT, TEXT, NULLABLE_TEXT, "3"]
    );
}
