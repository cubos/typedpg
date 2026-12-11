//! Which enum labels the deployed code's mapped Rust types decode.
//!
//! `sql!` reads a value of an enum `[types]` maps as its text, then parses
//! it with the type's `FromStr` (README, "Enum types"): the labels the
//! deployed code knows are the texts that `FromStr` accepts. They are read
//! from the deployed sources, syntax only, where the impl is a `match` on
//! the text:
//!
//! ```ignore
//! impl FromStr for Kind {
//!     type Err = String;
//!     fn from_str(s: &str) -> Result<Self, Self::Err> {
//!         match s {
//!             "a" => Ok(Kind::A),
//!             "b" | "bee" => Ok(Kind::B),
//!             other => Err(format!("unknown kind: {other}")),
//!         }
//!     }
//! }
//! ```
//!
//! The path `[types]` gives (`crate::models::Kind`) is resolved in each
//! crate of the package (the library, the binaries) that compiles a
//! deployed query, through `mod` declarations (`foo.rs`, `foo/mod.rs`,
//! inline modules) and `use` imports, to the type; the `impl FromStr` for
//! it is looked for in every module of that crate. Whatever the sources
//! don't settle — a derived or macro-generated impl, a glob import or a
//! macro where the type may come from, a `#[cfg]` on the type, the impl,
//! an arm or the variant an arm returns — leaves the labels unknown, and
//! the rule reports them saying so.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use proc_macro2::TokenTree;
use syn::{Arm, Attribute, Expr, ImplItem, Item, ItemEnum, ItemImpl, Lit, Pat, Stmt, UseTree};
use typedpg_lint::{LabelArm, RustLabels};

/// What the deployed code's `FromStr` does with each label, for each of
/// `paths` (the Rust types `[types]` maps), read in the crates of the
/// package at `manifest` that compile one of `site_files` (the files with
/// a deployed query).
pub(crate) fn read_labels(
    manifest: &Path,
    paths: &BTreeSet<String>,
    site_files: &HashSet<PathBuf>,
) -> HashMap<String, RustLabels> {
    if paths.is_empty() {
        return HashMap::new();
    }
    let sites: HashSet<PathBuf> = site_files.iter().map(|path| canonical(path)).collect();
    let crates: Vec<Crate> = crate_roots(manifest)
        .iter()
        .filter_map(|root| Crate::load(root))
        .collect();
    let compiling: Vec<&Crate> = crates
        .iter()
        .filter(|krate| krate.files.iter().any(|file| sites.contains(file)))
        .collect();
    paths
        .iter()
        .map(|path| (path.clone(), labels_of(path, &compiling)))
        .collect()
}

/// [`read_labels`] for the type at `path`, in `crates`.
fn labels_of(path: &str, crates: &[&Crate]) -> RustLabels {
    let segments = match syn::parse_str::<syn::Path>(path) {
        Ok(parsed)
            if parsed.leading_colon.is_none()
                && parsed
                    .segments
                    .iter()
                    .all(|segment| segment.arguments.is_none()) =>
        {
            parsed
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect::<Vec<_>>()
        }
        _ => return RustLabels::Unreadable("it is not a plain path".to_owned()),
    };
    if segments.first().is_none_or(|first| first != "crate") {
        return RustLabels::Unreadable("`[types]` doesn't name it by a `crate::` path".to_owned());
    }
    let mut matches = Vec::new();
    for krate in crates {
        match krate.resolve(&[], &segments, 0) {
            Resolved::Item(module, name) => match krate.parse_arms_of(&module, &name) {
                Ok(arms) => matches.push(arms),
                Err(why) => return RustLabels::Unreadable(why),
            },
            // This crate doesn't have the type: none of its queries
            // decodes into it.
            Resolved::Absent | Resolved::Module(_) => {}
            Resolved::Unknown(why) => return RustLabels::Unreadable(why),
        }
    }
    if matches.is_empty() {
        return RustLabels::Unreadable(
            "it is not defined in the deployed sources typedpg reads".to_owned(),
        );
    }
    RustLabels::Read(matches)
}

/// The root files of the package's library and binaries, as Cargo finds
/// them: `[lib] path` or `src/lib.rs`; each `[[bin]] path`, `src/main.rs`,
/// `src/bin/*.rs` and `src/bin/*/main.rs`.
fn crate_roots(manifest: &Path) -> Vec<PathBuf> {
    let base = match manifest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let table: toml::Table = std::fs::read_to_string(manifest)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default();
    let target_path = |target: &toml::Value| {
        target
            .get("path")
            .and_then(toml::Value::as_str)
            .map(|path| base.join(path))
    };
    let mut roots = Vec::new();
    roots.push(
        table
            .get("lib")
            .and_then(target_path)
            .unwrap_or_else(|| base.join("src/lib.rs")),
    );
    if let Some(bins) = table.get("bin").and_then(toml::Value::as_array) {
        roots.extend(bins.iter().filter_map(target_path));
    }
    roots.push(base.join("src/main.rs"));
    if let Ok(entries) = std::fs::read_dir(base.join("src/bin")) {
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter_map(|path| {
                if path.is_dir() {
                    Some(path.join("main.rs"))
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    Some(path)
                } else {
                    None
                }
            })
            .collect();
        found.sort();
        roots.extend(found);
    }
    let mut seen = HashSet::new();
    roots
        .into_iter()
        .filter(|root| root.is_file() && seen.insert(canonical(root)))
        .collect()
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// A module of a crate, as its sources write it.
struct Module {
    items: Vec<Item>,
    /// Whether a `#[cfg]` on it or a module it is in may leave it out.
    cfg: bool,
    /// Whether it may have items its sources don't show: a glob import, an
    /// item macro.
    opaque: bool,
}

/// A crate's modules, read from its root file through its `mod`
/// declarations.
#[derive(Default)]
struct Crate {
    /// By path from the crate root (the root: empty).
    modules: HashMap<Vec<String>, Module>,
    /// Modules declared and not read (`#[path]`, a file missing or that
    /// doesn't parse): what is in them is unknown.
    unread: HashSet<Vec<String>>,
    /// The files its modules are in (canonical).
    files: HashSet<PathBuf>,
}

/// What a path names in a [`Crate`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resolved {
    Module(Vec<String>),
    /// A type (an enum, a struct, a union) of the module.
    Item(Vec<String>, String),
    /// Nothing of the crate's.
    Absent,
    /// The sources don't tell, and why.
    Unknown(String),
}

/// How many `use` imports a path is followed through.
const MAX_IMPORTS: usize = 32;

impl Crate {
    fn load(root: &Path) -> Option<Crate> {
        let file = parse(root)?;
        let mut krate = Crate::default();
        krate.files.insert(canonical(root));
        let dir = root.parent().unwrap_or(Path::new(".")).to_path_buf();
        let cfg = has_cfg(&file.attrs);
        krate.add(Vec::new(), file.items, cfg, &dir);
        Some(krate)
    }

    /// Add module `path`, its `items` and the modules they declare, whose
    /// files are in `dir`.
    fn add(&mut self, path: Vec<String>, items: Vec<Item>, cfg: bool, dir: &Path) {
        for item in &items {
            let Item::Mod(module) = item else {
                continue;
            };
            let name = module.ident.to_string();
            let child: Vec<String> = path.iter().cloned().chain([name.clone()]).collect();
            let child_cfg = cfg || has_cfg(&module.attrs);
            let child_dir = dir.join(&name);
            if module.attrs.iter().any(|attr| attr.path().is_ident("path")) {
                self.unread.insert(child);
                continue;
            }
            if let Some((_, items)) = &module.content {
                self.add(child, items.clone(), child_cfg, &child_dir);
                continue;
            }
            let file = [dir.join(format!("{name}.rs")), child_dir.join("mod.rs")]
                .into_iter()
                .find(|file| file.is_file());
            match file
                .as_deref()
                .and_then(|file| parse(file).map(|parsed| (file, parsed)))
            {
                Some((file, parsed)) => {
                    self.files.insert(canonical(file));
                    let cfg = child_cfg || has_cfg(&parsed.attrs);
                    self.add(child, parsed.items, cfg, &child_dir);
                }
                None => {
                    self.unread.insert(child);
                }
            }
        }
        let opaque = items.iter().any(|item| match item {
            Item::Use(import) => has_glob(&import.tree),
            // A `macro_rules!` definition defines no item; an invocation may.
            Item::Macro(mac) => mac.ident.is_none(),
            Item::Verbatim(_) => true,
            _ => false,
        });
        self.modules.insert(path, Module { items, cfg, opaque });
    }

    /// What `segments` names from module `from`, as a path in a type or a
    /// `use` is resolved.
    fn resolve(&self, from: &[String], segments: &[String], depth: usize) -> Resolved {
        let Some((first, rest)) = segments.split_first() else {
            return Resolved::Module(from.to_vec());
        };
        let mut at = match first.as_str() {
            "crate" => Resolved::Module(Vec::new()),
            "self" => Resolved::Module(from.to_vec()),
            "super" => match from.split_last() {
                Some((_, parent)) => Resolved::Module(parent.to_vec()),
                None => return Resolved::Absent,
            },
            _ => self.lookup(from, first, depth),
        };
        for segment in rest {
            at = match at {
                Resolved::Module(module) if segment == "super" => match module.split_last() {
                    Some((_, parent)) => Resolved::Module(parent.to_vec()),
                    None => Resolved::Absent,
                },
                Resolved::Module(module) => self.lookup(&module, segment, depth),
                // An associated item: not a type of the crate's.
                Resolved::Item(..) => Resolved::Absent,
                done @ (Resolved::Absent | Resolved::Unknown(_)) => return done,
            };
        }
        at
    }

    /// What `name` names in `module`'s type namespace.
    fn lookup(&self, module: &[String], name: &str, depth: usize) -> Resolved {
        if self.unread.contains(module) {
            return Resolved::Unknown("a module it may be in is not read".to_owned());
        }
        let Some(read) = self.modules.get(module) else {
            return Resolved::Unknown("a module it may be in is not read".to_owned());
        };
        let cfg = |attrs: &[Attribute]| read.cfg || has_cfg(attrs);
        let found = |attrs: &[Attribute], resolved: Resolved| {
            if cfg(attrs) {
                Resolved::Unknown("it depends on `#[cfg]`".to_owned())
            } else {
                resolved
            }
        };
        for item in &read.items {
            match item {
                Item::Mod(child) if child.ident == name => {
                    let path: Vec<String> =
                        module.iter().cloned().chain([name.to_owned()]).collect();
                    if self.unread.contains(&path) {
                        return Resolved::Unknown("a module it may be in is not read".to_owned());
                    }
                    return found(&child.attrs, Resolved::Module(path));
                }
                Item::Enum(item) if item.ident == name => {
                    return found(
                        &item.attrs,
                        Resolved::Item(module.to_vec(), name.to_owned()),
                    );
                }
                Item::Struct(item) if item.ident == name => {
                    return found(
                        &item.attrs,
                        Resolved::Item(module.to_vec(), name.to_owned()),
                    );
                }
                Item::Union(item) if item.ident == name => {
                    return found(
                        &item.attrs,
                        Resolved::Item(module.to_vec(), name.to_owned()),
                    );
                }
                Item::Type(item) if item.ident == name => {
                    return Resolved::Unknown("it is a type alias".to_owned());
                }
                Item::Use(import) => {
                    if let Some(path) = imported(&import.tree, name) {
                        if import.leading_colon.is_some() {
                            return Resolved::Absent;
                        }
                        if depth >= MAX_IMPORTS {
                            return Resolved::Unknown("its imports are too deep".to_owned());
                        }
                        let resolved = self.resolve(module, &path, depth + 1);
                        return found(&import.attrs, resolved);
                    }
                }
                _ => {}
            }
        }
        if read.opaque {
            Resolved::Unknown("a glob import or a macro may define it".to_owned())
        } else {
            Resolved::Absent
        }
    }

    /// The arms of the `match` on the text that the `FromStr` of type
    /// `name` of `module` is, or why it can't be read.
    fn parse_arms_of(&self, module: &[String], name: &str) -> Result<Vec<LabelArm>, String> {
        let target = Resolved::Item(module.to_vec(), name.to_owned());
        let mut impls = Vec::new();
        for (path, read) in &self.modules {
            for item in &read.items {
                let Item::Impl(imp) = item else { continue };
                let Some((trait_path, _)) = &imp.trait_ else {
                    continue;
                };
                if imp.modifiers.polarity.is_some()
                    || !imp.generics.params.is_empty()
                    || !self.is_from_str(path, trait_path)
                {
                    continue;
                }
                let syn::Type::Path(self_ty) = &*imp.self_ty else {
                    continue;
                };
                if self_ty.qself.is_some()
                    || self_ty
                        .path
                        .segments
                        .iter()
                        .any(|segment| !segment.arguments.is_none())
                {
                    continue;
                }
                let segments: Vec<String> = self_ty
                    .path
                    .segments
                    .iter()
                    .map(|segment| segment.ident.to_string())
                    .collect();
                if self_ty.path.leading_colon.is_none()
                    && self.resolve(path, &segments, 0) == target
                {
                    impls.push((imp, read.cfg || has_cfg(&imp.attrs)));
                }
            }
        }
        let (imp, cfg) = match impls.as_slice() {
            [] => {
                return Err(
                    "no `impl FromStr` for it is written in the deployed sources: a \
                            derive or a macro may generate it"
                        .to_owned(),
                );
            }
            [one] => *one,
            _ => return Err("more than one `impl FromStr` for it is written".to_owned()),
        };
        if cfg {
            return Err("its `FromStr` depends on `#[cfg]`".to_owned());
        }
        let enumeration = self.modules[module]
            .items
            .iter()
            .find_map(|item| match item {
                Item::Enum(item) if item.ident == name => Some(item),
                _ => None,
            });
        read_impl(imp, name, enumeration)
    }

    /// Whether `path`, written in `module`, names the standard library's
    /// `FromStr` (`std::str::FromStr`, or `FromStr` / `str::FromStr`
    /// imported from it).
    fn is_from_str(&self, module: &[String], path: &syn::Path) -> bool {
        if path
            .segments
            .iter()
            .any(|segment| !segment.arguments.is_none())
        {
            return false;
        }
        let segments: Vec<String> = path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        let std_path = |segments: &[String]| {
            matches!(segments, [krate, str, from_str]
                if (krate == "std" || krate == "core") && str == "str" && from_str == "FromStr")
        };
        let imports = |name: &str| {
            self.modules.get(module).and_then(|read| {
                read.items.iter().find_map(|item| match item {
                    Item::Use(import) if !has_cfg(&import.attrs) => imported(&import.tree, name),
                    _ => None,
                })
            })
        };
        match segments.as_slice() {
            [_, _, _] => std_path(&segments),
            [str, from_str]
                if str == "str" && from_str == "FromStr" && path.leading_colon.is_none() =>
            {
                imports("str").is_some_and(|mut full| {
                    full.push("FromStr".to_owned());
                    std_path(&full)
                })
            }
            [from_str] if from_str == "FromStr" && path.leading_colon.is_none() => {
                imports("FromStr").is_some_and(|full| std_path(&full))
            }
            _ => false,
        }
    }
}

/// The arms of `imp`'s `from_str`, a `match` on its parameter.
fn read_impl(
    imp: &ItemImpl,
    name: &str,
    enumeration: Option<&ItemEnum>,
) -> Result<Vec<LabelArm>, String> {
    let shape = || "its `FromStr` is not a `match` on the text".to_owned();
    let function = imp
        .items
        .iter()
        .find_map(|item| match item {
            ImplItem::Fn(function) if function.sig.ident == "from_str" => Some(function),
            _ => None,
        })
        .ok_or_else(shape)?;
    if has_cfg(&function.attrs) {
        return Err("its `FromStr` depends on `#[cfg]`".to_owned());
    }
    let mut inputs = function.sig.inputs.iter();
    let (Some(syn::FnArg::Typed(input)), None) = (inputs.next(), inputs.next()) else {
        return Err(shape());
    };
    let Pat::Ident(parameter) = &*input.pat else {
        return Err(shape());
    };
    if parameter.subpat.is_some() || parameter.by_ref.is_some() {
        return Err(shape());
    }
    let [Stmt::Expr(body, None)] = function.block.stmts.as_slice() else {
        return Err(shape());
    };
    let Expr::Match(matched) = strip(body) else {
        return Err(shape());
    };
    if !matched.attrs.is_empty() || !is_ident(strip(&matched.expr), &parameter.ident.to_string()) {
        return Err(shape());
    }
    Ok(matched
        .arms
        .iter()
        .map(|arm| label_arm(arm, name, enumeration))
        .collect())
}

/// What `arm` does with the texts it matches.
fn label_arm(arm: &Arm, name: &str, enumeration: Option<&ItemEnum>) -> LabelArm {
    let (pattern, guarded) = match &arm.pat {
        Pat::Guard(guard) => (&*guard.pat, true),
        pattern => (pattern, false),
    };
    let decodes = if guarded || !arm.attrs.is_empty() {
        None
    } else {
        outcome(&arm.body, name, enumeration)
    };
    match pattern_labels(pattern) {
        Pattern::Labels(labels) => LabelArm {
            labels: Some(labels),
            decodes,
        },
        Pattern::Any => LabelArm {
            labels: None,
            decodes,
        },
        // A lowercase identifier is a binding by convention, but may name a
        // constant: the arm may not be reached by every text. Failing,
        // it is read as failing on them (a finding either way); decoding,
        // it doesn't say.
        Pattern::Binding => LabelArm {
            labels: None,
            decodes: decodes.filter(|decodes| !decodes),
        },
        Pattern::Other => LabelArm {
            labels: None,
            decodes: None,
        },
    }
}

enum Pattern {
    /// String literals.
    Labels(BTreeSet<String>),
    /// `_`.
    Any,
    /// A lowercase identifier.
    Binding,
    /// Anything else.
    Other,
}

fn pattern_labels(pattern: &Pat) -> Pattern {
    match pattern {
        Pat::Lit(literal) if literal.attrs.is_empty() => match &literal.lit {
            Lit::Str(text) => Pattern::Labels(BTreeSet::from([text.value()])),
            _ => Pattern::Other,
        },
        Pat::Or(or) if or.attrs.is_empty() => {
            let mut labels = BTreeSet::new();
            for case in &or.cases {
                match pattern_labels(case) {
                    Pattern::Labels(case) => labels.extend(case),
                    _ => return Pattern::Other,
                }
            }
            Pattern::Labels(labels)
        }
        Pat::Paren(paren) if paren.attrs.is_empty() => pattern_labels(&paren.pat),
        Pat::Wild(wild) if wild.attrs.is_empty() => Pattern::Any,
        Pat::Ident(ident)
            if ident.attrs.is_empty()
                && ident.subpat.is_none()
                && ident.by_ref.is_none()
                && ident
                    .ident
                    .to_string()
                    .starts_with(|c: char| c.is_lowercase() || c == '_') =>
        {
            Pattern::Binding
        }
        _ => Pattern::Other,
    }
}

/// Whether an arm's `body` decodes (`Ok(Kind::A)`), fails (`Err(…)`), or
/// `None` when that isn't plain.
fn outcome(body: &Expr, name: &str, enumeration: Option<&ItemEnum>) -> Option<bool> {
    let Expr::Call(call) = strip(body) else {
        return None;
    };
    if !call.attrs.is_empty() || call.args.len() != 1 {
        return None;
    }
    let Expr::Path(function) = strip(&call.func) else {
        return None;
    };
    if function.qself.is_some()
        || function
            .path
            .segments
            .iter()
            .any(|segment| !segment.arguments.is_none())
    {
        return None;
    }
    let segments: Vec<String> = function
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    let constructor = match segments.as_slice() {
        [constructor] => constructor,
        [result, constructor] if result == "Result" => constructor,
        [krate, module, result, constructor]
            if (krate == "std" || krate == "core") && module == "result" && result == "Result" =>
        {
            constructor
        }
        _ => return None,
    };
    match constructor.as_str() {
        "Err" => Some(false),
        "Ok" => {
            let Expr::Path(value) = strip(&call.args[0]) else {
                return None;
            };
            if value.qself.is_some() || !value.attrs.is_empty() {
                return None;
            }
            // A variant behind `#[cfg]` may not be there: nor is the arm.
            let variant = match value.path.segments.iter().collect::<Vec<_>>().as_slice() {
                [owner, variant] if owner.ident == "Self" || owner.ident == name => {
                    Some(variant.ident.to_string())
                }
                _ => None,
            };
            let gated = variant.is_some_and(|variant| {
                enumeration.is_some_and(|enumeration| {
                    enumeration
                        .variants
                        .iter()
                        .any(|v| v.ident == variant && has_cfg(&v.attrs))
                })
            });
            (!gated).then_some(true)
        }
        _ => None,
    }
}

/// `expr` without the parentheses, groups and plain blocks around it.
fn strip(expr: &Expr) -> &Expr {
    match expr {
        Expr::Paren(paren) if paren.attrs.is_empty() => strip(&paren.expr),
        Expr::Group(group) if group.attrs.is_empty() => strip(&group.expr),
        Expr::Block(block) if block.attrs.is_empty() && block.label.is_none() => {
            match block.block.stmts.as_slice() {
                [Stmt::Expr(inner, None)] => strip(inner),
                _ => expr,
            }
        }
        _ => expr,
    }
}

fn is_ident(expr: &Expr, name: &str) -> bool {
    matches!(expr, Expr::Path(path)
        if path.attrs.is_empty() && path.qself.is_none() && path.path.is_ident(name))
}

/// The path `tree` imports as `name` (`use a::b::Kind`, `use a::b::X as
/// Kind`, `use a::b::{self as Kind}`), from the `use`'s start.
fn imported(tree: &UseTree, name: &str) -> Option<Vec<String>> {
    fn walk(tree: &UseTree, prefix: &mut Vec<String>, name: &str) -> Option<Vec<String>> {
        match tree {
            UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                let found = walk(&path.tree, prefix, name);
                prefix.pop();
                found
            }
            UseTree::Name(leaf) if leaf.ident == "self" => {
                (prefix.last().is_some_and(|last| last == name)).then(|| prefix.clone())
            }
            UseTree::Name(leaf) if leaf.ident == name => {
                Some(prefix.iter().cloned().chain([name.to_owned()]).collect())
            }
            UseTree::Rename(rename) if rename.rename == name => {
                if rename.ident == "self" {
                    Some(prefix.clone())
                } else {
                    Some(
                        prefix
                            .iter()
                            .cloned()
                            .chain([rename.ident.to_string()])
                            .collect(),
                    )
                }
            }
            UseTree::Group(group) => group.items.iter().find_map(|tree| walk(tree, prefix, name)),
            _ => None,
        }
    }
    walk(tree, &mut Vec::new(), name)
}

fn has_glob(tree: &UseTree) -> bool {
    match tree {
        UseTree::Path(path) => has_glob(&path.tree),
        UseTree::Glob(_) => true,
        UseTree::Group(group) => group.items.iter().any(has_glob),
        UseTree::Name(_) | UseTree::Rename(_) => false,
    }
}

/// Whether `attrs` may leave their item out of the build: a `#[cfg]`, or a
/// `#[cfg_attr]` that may apply one (`#![cfg_attr(docsrs, feature(…))]`
/// doesn't).
fn has_cfg(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if attr.path().is_ident("cfg") {
            return true;
        }
        if !attr.path().is_ident("cfg_attr") {
            return false;
        }
        let Ok(list) = attr.meta.require_list() else {
            return true;
        };
        // The attributes after the predicate, at the top level.
        list.tokens
            .clone()
            .into_iter()
            .skip_while(|token| !matches!(token, TokenTree::Punct(punct) if punct.as_char() == ','))
            .any(|token| matches!(token, TokenTree::Ident(ident) if ident == "cfg" || ident == "cfg_attr"))
    })
}

fn parse(path: &Path) -> Option<syn::File> {
    syn::parse_file(&std::fs::read_to_string(path).ok()?).ok()
}
