//! The statements a crate's library and binaries check: the `sql!` and
//! `copy_in!` calls of its sources, without what only tests compile.
//!
//! What is missed here is analyzed by the macro itself, at the price of the
//! crate being compiled again at every migration: a miss is never wrong,
//! only slow. So the files are read as plain syntax, without expanding
//! macros nor evaluating `cfg`s.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};
use syn::visit::Visit;
use syn::{Attribute, Expr, ImplItem, Item, Lit, Macro, Meta, TraitItem};

use crate::arguments::{parse_copy_in_arguments, parse_sql_arguments};

/// A statement of the sources.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Statement {
    /// The database it names (`db = name`).
    pub db: Option<String>,
    /// The role it names (`role = "name"`).
    pub role: Option<String>,
    pub kind: Kind,
    /// The literal's value.
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Sql,
    CopyIn,
}

/// A macro whose expansion has statements that can't be read from the
/// source.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Unread {
    pub file: PathBuf,
    /// How the macro is written: `macro_rules! find`, `select!`.
    pub within: String,
}

/// What a crate's sources hold.
#[derive(Debug, Default)]
pub struct Sources {
    /// The files read, sorted: a change to one may change the statements.
    pub files: Vec<PathBuf>,
    pub statements: BTreeSet<Statement>,
    pub unread: BTreeSet<Unread>,
}

/// What one file holds.
#[derive(Default)]
struct SourceFile {
    statements: BTreeSet<Statement>,
    unread: BTreeSet<Unread>,
    /// The files of its `mod name;` declarations, and whether each is
    /// declared for tests only.
    modules: Vec<(PathBuf, bool)>,
}

/// Reads the sources of the crate at `crate_dir`: the files under `src/`,
/// those the manifest's targets name elsewhere, and the modules they
/// declare — but not a module only tests compile, whose edits must not
/// recompile the library.
pub fn read(crate_dir: &Path) -> Sources {
    let mut pending: Vec<PathBuf> = target_files(crate_dir);
    rust_files(&crate_dir.join("src"), &mut pending);
    let mut files: BTreeMap<PathBuf, SourceFile> = BTreeMap::new();
    while let Some(path) = pending.pop() {
        let path = clean(&path);
        if files.contains_key(&path) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let file = read_file(&path, &text);
        pending.extend(file.modules.iter().map(|(module, _)| module.clone()));
        files.insert(path, file);
    }

    // A file no module declares is a crate's root, or is declared in a way
    // that isn't seen (inside a macro, by `include!`): it is read. A
    // declared one is read when a file that is read declares it, not for
    // tests only.
    let declared: BTreeSet<&PathBuf> = files
        .values()
        .flat_map(|f| f.modules.iter().map(|(module, _)| module))
        .collect();
    let mut kept: BTreeSet<&PathBuf> = BTreeSet::new();
    let mut pending: Vec<&PathBuf> = files.keys().filter(|f| !declared.contains(f)).collect();
    while let Some(path) = pending.pop() {
        let Some((path, file)) = files.get_key_value(path) else {
            continue;
        };
        if kept.insert(path) {
            let modules = file.modules.iter().filter(|(_, test)| !test);
            pending.extend(modules.map(|(module, _)| module));
        }
    }

    let mut sources = Sources {
        files: kept.into_iter().cloned().collect(),
        ..Sources::default()
    };
    for path in &sources.files {
        let file = files.remove(path).expect("a kept file was read");
        sources.statements.extend(file.statements);
        sources.unread.extend(file.unread);
    }
    sources
}

/// The files the manifest names for the library and the binaries. Cargo
/// reports a manifest that can't be read.
fn target_files(crate_dir: &Path) -> Vec<PathBuf> {
    let manifest = std::fs::read_to_string(crate_dir.join("Cargo.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .unwrap_or_default();
    let bins = manifest.get("bin").and_then(toml::Value::as_array);
    manifest
        .get("lib")
        .into_iter()
        .chain(bins.into_iter().flatten())
        .filter_map(|target| target.get("path")?.as_str())
        .map(|path| crate_dir.join(path))
        .collect()
}

/// Every `.rs` file under `dir`.
fn rust_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.filter_map(|e| Some(e.ok()?.path())) {
        if path.is_dir() {
            rust_files(&path, files);
        } else if path.extension().is_some_and(|e| e == "rs") {
            files.push(path);
        }
    }
}

/// `path` without `.` and `..`, so that a file has one spelling.
fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(out.components().next_back(), Some(Component::Normal(_))) =>
            {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn read_file(path: &Path, text: &str) -> SourceFile {
    let mut out = SourceFile::default();
    // rustc reports a file that doesn't parse.
    let Ok(mut file) = syn::parse_file(text) else {
        return out;
    };
    if is_test_only(&file.attrs) {
        return out;
    }
    collect_modules(path, &mut Vec::new(), &file.items, false, &mut out.modules);
    remove_tests(&mut file.items);
    let mut finder = Finder {
        path,
        file: &mut out,
    };
    finder.visit_file(&file);
    out
}

/// Whether `attributes` keep an item to test builds: `#[cfg(test)]`,
/// `#[cfg(all(test, …))]`, `#[test]`, `#[tokio::test]`.
fn is_test_only(attributes: &[Attribute]) -> bool {
    fn requires_test(meta: &Meta) -> bool {
        match meta {
            Meta::Path(path) => path.is_ident("test"),
            Meta::List(list) if list.path.is_ident("all") => list
                .parse_args_with(
                    syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
                )
                .is_ok_and(|all| all.iter().any(requires_test)),
            _ => false,
        }
    }
    attributes.iter().any(|attribute| {
        let path = attribute.path();
        if path.is_ident("cfg") {
            return attribute
                .parse_args::<Meta>()
                .is_ok_and(|meta| requires_test(&meta));
        }
        path.segments.last().is_some_and(|s| s.ident == "test")
    })
}

fn item_attributes(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        // The others hold no statement.
        _ => &[],
    }
}

/// Removes the items only tests compile.
fn remove_tests(items: &mut Vec<Item>) {
    items.retain(|item| !is_test_only(item_attributes(item)));
    for item in items {
        match item {
            Item::Mod(module) => {
                if let Some((_, items)) = &mut module.content {
                    remove_tests(items);
                }
            }
            Item::Impl(block) => block.items.retain(|item| match item {
                ImplItem::Fn(f) => !is_test_only(&f.attrs),
                _ => true,
            }),
            Item::Trait(block) => block.items.retain(|item| match item {
                TraitItem::Fn(f) => !is_test_only(&f.attrs),
                _ => true,
            }),
            _ => {}
        }
    }
}

/// The files the `mod name;` of `items` name, found in `file` inside the
/// inline modules `within`.
fn collect_modules(
    file: &Path,
    within: &mut Vec<String>,
    items: &[Item],
    test: bool,
    out: &mut Vec<(PathBuf, bool)>,
) {
    for item in items {
        let Item::Mod(module) = item else { continue };
        let test = test || is_test_only(&module.attrs);
        let name = module.ident.to_string();
        let name = name.strip_prefix("r#").unwrap_or(&name).to_owned();
        if let Some((_, items)) = &module.content {
            within.push(name);
            collect_modules(file, within, items, test, out);
            within.pop();
        } else if let Some(path) = module_file(file, within, &name, path_attribute(&module.attrs)) {
            out.push((clean(&path), test));
        }
    }
}

/// The `path` of a `#[path = "…"]`.
fn path_attribute(attributes: &[Attribute]) -> Option<String> {
    attributes.iter().find_map(|attribute| {
        let Meta::NameValue(meta) = &attribute.meta else {
            return None;
        };
        match &meta.value {
            Expr::Lit(value) if meta.path.is_ident("path") => match &value.lit {
                Lit::Str(path) => Some(path.value()),
                _ => None,
            },
            _ => None,
        }
    })
}

/// The file of the module `name` declared in `file`, inside the inline
/// modules `within`.
///
/// Whether a file's modules are beside it or in the directory of its name
/// depends on how the file itself is reached (`src/bin/tool.rs` is a root,
/// `src/tool.rs` a module), so both are looked at.
fn module_file(
    file: &Path,
    within: &[String],
    name: &str,
    path: Option<String>,
) -> Option<PathBuf> {
    let beside = file.parent()?.to_path_buf();
    let below = beside.join(file.file_stem()?);
    let is_root = file
        .file_name()
        .is_some_and(|f| f == "lib.rs" || f == "main.rs" || f == "mod.rs");
    let bases = if is_root || (path.is_some() && within.is_empty()) {
        [beside, below]
    } else {
        [below, beside]
    };
    bases
        .iter()
        .flat_map(|base| {
            let dir = within.iter().fold(base.clone(), |dir, m| dir.join(m));
            match &path {
                Some(path) => vec![dir.join(path)],
                None => vec![
                    dir.join(format!("{name}.rs")),
                    dir.join(name).join("mod.rs"),
                ],
            }
        })
        .find(|candidate| candidate.is_file())
}

struct Finder<'a> {
    path: &'a Path,
    file: &'a mut SourceFile,
}

impl Finder<'_> {
    /// Records the call of `kind` with the arguments `tokens`; whether they
    /// could be read. One whose SQL isn't a literal is the macro's to
    /// reject.
    fn record(&mut self, kind: Kind, tokens: TokenStream) -> bool {
        let statement = match kind {
            Kind::Sql => match parse_sql_arguments(tokens) {
                Some((prefixes, Ok(sql), _)) => (prefixes, sql),
                Some((_, Err(_), _)) => return true,
                None => return false,
            },
            Kind::CopyIn => match parse_copy_in_arguments(tokens) {
                Some(found) => found,
                None => return false,
            },
        };
        let ((db, role), literal) = statement;
        self.file.statements.insert(Statement {
            db,
            role,
            kind,
            text: literal.value(),
        });
        true
    }

    /// Records the calls in `tokens`, another macro's arguments, at any
    /// depth. `within` is that macro.
    fn walk(&mut self, tokens: TokenStream, within: &str) {
        for (call, group) in calls(tokens) {
            if let Some(kind) = call
                && !self.record(kind, group.clone())
            {
                self.unread(within);
            }
            self.walk(group, within);
        }
    }

    fn unread(&mut self, within: &str) {
        self.file.unread.insert(Unread {
            file: self.path.to_path_buf(),
            within: within.to_owned(),
        });
    }
}

/// The groups of `tokens`, each with the statement it is the arguments of,
/// if it is (`sql!(…)`).
fn calls(tokens: TokenStream) -> Vec<(Option<Kind>, TokenStream)> {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    let mut found = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        let TokenTree::Group(group) = token else {
            continue;
        };
        let call = match i.checked_sub(2).map(|start| &tokens[start..i]) {
            Some([TokenTree::Ident(name), TokenTree::Punct(bang)]) if bang.as_char() == '!' => {
                kind_of(&name.to_string())
            }
            _ => None,
        };
        found.push((call, group.stream()));
    }
    found
}

fn kind_of(name: &str) -> Option<Kind> {
    match name {
        "sql" => Some(Kind::Sql),
        "copy_in" => Some(Kind::CopyIn),
        _ => None,
    }
}

/// Whether `tokens` have a statement anywhere.
fn has_statement(tokens: TokenStream) -> bool {
    calls(tokens)
        .into_iter()
        .any(|(call, group)| call.is_some() || has_statement(group))
}

impl<'ast> Visit<'ast> for Finder<'_> {
    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        // What a `macro_rules!` expands to depends on its calls, which may
        // be in other crates.
        if item.mac.path.is_ident("macro_rules") {
            if has_statement(item.mac.tokens.clone()) {
                let name = item.ident.as_ref().map(|i| i.to_string());
                self.unread(&format!("macro_rules! {}", name.unwrap_or_default()));
            }
            return;
        }
        syn::visit::visit_item_macro(self, item);
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        let name = mac
            .path
            .segments
            .last()
            .map(|s| s.ident.to_string())
            .unwrap_or_default();
        if let Some(kind) = kind_of(&name) {
            // Arguments that can't be read are another crate's macro of the
            // same name, or an error the macro reports.
            self.record(kind, mac.tokens.clone());
        }
        self.walk(mac.tokens.clone(), &format!("{name}!"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A crate with `files`, read; its files relative to it.
    fn read_crate(files: &[(&str, &str)]) -> (Vec<String>, Vec<String>, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let sources = read(dir.path());
        let relative = |path: &Path| {
            let path = path.strip_prefix(dir.path()).unwrap();
            path.to_string_lossy().replace('\\', "/")
        };
        (
            sources.files.iter().map(|f| relative(f)).collect(),
            sources.statements.into_iter().map(|s| s.text).collect(),
            (sources.unread.iter())
                .map(|u| format!("{}: {}", relative(&u.file), u.within))
                .collect(),
        )
    }

    fn query(sql: &str) -> String {
        format!("fn f() {{ sql!(pool, \"{sql}\"); }}\n")
    }

    #[test]
    fn statements_are_read_with_their_database_and_role() {
        let mut file = SourceFile::default();
        let source = r##"
            fn f() {
                typedpg::sql!(db = other, role = "app", pool, "SELECT $a", a = 1);
                copy_in!(pool, r#"t (a)"#, rows { a });
                sql!(pool, "SELECT \
                            1");
                sql!(pool, query);
            }
        "##;
        Finder {
            path: Path::new("lib.rs"),
            file: &mut file,
        }
        .visit_file(&syn::parse_file(source).unwrap());
        let statement = |db: Option<&str>, role: Option<&str>, kind, text: &str| Statement {
            db: db.map(str::to_owned),
            role: role.map(str::to_owned),
            kind,
            text: text.to_owned(),
        };
        assert_eq!(
            file.statements.into_iter().collect::<Vec<_>>(),
            [
                statement(None, None, Kind::Sql, "SELECT 1"),
                statement(None, None, Kind::CopyIn, "t (a)"),
                statement(Some("other"), Some("app"), Kind::Sql, "SELECT $a"),
            ]
        );
        assert!(file.unread.is_empty());
    }

    #[test]
    fn statements_inside_other_macros_are_read() {
        let (_, statements, unread) = read_crate(&[(
            "src/lib.rs",
            r#"fn f() {
                tokio::select! {
                    a = sql!(pool, "SELECT 1").fetch_one() => vec![sql!(pool, "SELECT 2")],
                    _ = other => sql!(pool, "SELECT $x", x = sql!(pool, "SELECT 3")),
                }
            }"#,
        )]);
        assert_eq!(
            statements,
            ["SELECT $x", "SELECT 1", "SELECT 2", "SELECT 3"]
        );
        assert!(unread.is_empty());
    }

    #[test]
    fn a_statement_a_macro_makes_is_reported() {
        let (_, statements, unread) = read_crate(&[(
            "src/lib.rs",
            r#"macro_rules! find { ($pool:expr) => { sql!($pool, "SELECT 1") }; }
               macro_rules! none { () => { 1 }; }
               fn f() { quote! { sql!(#pool, "SELECT 2") }; }"#,
        )]);
        assert!(statements.is_empty());
        assert_eq!(
            unread,
            ["src/lib.rs: macro_rules! find", "src/lib.rs: quote!"]
        );
    }

    /// Neither the statements nor the files of tests: a change to them must
    /// not recompile the library.
    #[test]
    fn what_only_tests_compile_is_left_out() {
        let (files, statements, unread) = read_crate(&[
            (
                "src/lib.rs",
                r#"mod users;
                   #[cfg(test)] mod tests;
                   #[cfg(all(test, unix))] mod more { mod nested; }
                   #[cfg(test)] fn helper() { sql!(pool, "SELECT 'helper'"); }
                   #[tokio::test] async fn t() { sql!(pool, "SELECT 'test'"); }
                   #[cfg(test)] macro_rules! m { ($p:expr) => { sql!($p, "SELECT 1") }; }
                   #[cfg(not(test))] fn real() { sql!(pool, "SELECT 'real'"); }"#,
            ),
            (
                "src/users.rs",
                "#[cfg(test)] mod tests; mod queries; impl U { #[cfg(test)] fn t() { sql!(p, \"SELECT 0\"); } }",
            ),
            ("src/users/queries.rs", &query("SELECT 'users'")),
            ("src/users/tests.rs", &query("SELECT 'users tests'")),
            (
                "src/tests.rs",
                &format!("mod common; {}", query("SELECT 't'")),
            ),
            ("src/tests/common.rs", &query("SELECT 'common'")),
            ("src/more/nested.rs", &query("SELECT 'nested'")),
            ("tests/it.rs", &query("SELECT 'it'")),
            ("examples/ex.rs", &query("SELECT 'ex'")),
        ]);
        assert_eq!(
            files,
            ["src/lib.rs", "src/users/queries.rs", "src/users.rs"]
        );
        assert_eq!(statements, ["SELECT 'real'", "SELECT 'users'"]);
        assert!(unread.is_empty());
    }

    #[test]
    fn every_target_and_module_is_read() {
        let (files, statements, _) = read_crate(&[
            (
                "Cargo.toml",
                "[package]\nname = \"x\"\n[lib]\npath = \"code/root.rs\"\n",
            ),
            ("code/root.rs", "#[path = \"../shared/a.rs\"] mod a; mod b;"),
            ("code/b/mod.rs", &query("SELECT 'b'")),
            ("shared/a.rs", &query("SELECT 'a'")),
            ("src/main.rs", "cfg_if! { if #[cfg(unix)] { mod hidden; } }"),
            ("src/hidden.rs", &query("SELECT 'hidden'")),
            ("src/bin/tool.rs", "mod r#type;"),
            ("src/bin/type.rs", &query("SELECT 'type'")),
            ("src/broken.rs", "fn {"),
        ]);
        assert_eq!(
            files,
            [
                "code/b/mod.rs",
                "code/root.rs",
                "shared/a.rs",
                "src/bin/tool.rs",
                "src/bin/type.rs",
                "src/broken.rs",
                "src/hidden.rs",
                "src/main.rs"
            ]
        );
        assert_eq!(
            statements,
            [
                "SELECT 'a'",
                "SELECT 'b'",
                "SELECT 'hidden'",
                "SELECT 'type'"
            ]
        );
    }
}
