//! `embed_migrations!("path")` — bake a `MigrationSource` from a directory
//! of `NNNN_description.sql` files into the binary at compile time.
//!
//! Walks the directory at macro-expansion time, validates the filename
//! format the same way `MigrationSource::from_dir` does, and emits a call
//! to `MigrationSource::from_embedded` populated with `include_str!`
//! references — so each migration's contents land in the binary as a
//! `&'static str` and changes to the files re-trigger a rebuild via
//! `include_str!`'s tracking.
//!
//! The references name the files relative to the invoking crate's
//! `CARGO_MANIFEST_DIR` (see [`crate::include_path`]): an absolute path in
//! the expansion would make the same crate expand differently in each
//! checkout, defeating every shared build cache.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use proc_macro2::TokenStream;
use quote::quote;
use syn::{LitStr, parse::Parse};

pub struct EmbedInput {
    path: LitStr,
}

impl Parse for EmbedInput {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        Ok(Self {
            path: input.parse()?,
        })
    }
}

pub fn expand(input: EmbedInput) -> syn::Result<TokenStream> {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").map_err(|_| {
        syn::Error::new(
            input.path.span(),
            "CARGO_MANIFEST_DIR is not set — embed_migrations! must run under cargo",
        )
    })?;
    expand_in(input, Path::new(&manifest_dir))
}

/// [`expand`], for the crate at `manifest_dir`.
fn expand_in(input: EmbedInput, manifest_dir: &Path) -> syn::Result<TokenStream> {
    let span = input.path.span();

    // Resolve the user-supplied path (e.g. "./migrations") relative to the
    // crate that's invoking the macro, mirroring how `include_str!` works.
    let raw_path = input.path.value();
    let abs_path = manifest_dir.join(&raw_path);
    if !abs_path.is_dir() {
        return Err(syn::Error::new(
            span,
            format!(
                "embed_migrations! path is not a directory: {} (resolved to {})",
                raw_path,
                abs_path.display(),
            ),
        ));
    }

    let entries = std::fs::read_dir(&abs_path).map_err(|e| {
        syn::Error::new(
            span,
            format!("failed to read directory {}: {e}", abs_path.display()),
        )
    })?;

    // Two passes mirroring MigrationSource::from_dir: collect down files
    // by base name first, then attach to up files.
    let mut down_files: HashMap<String, PathBuf> = HashMap::new();
    let mut up_files: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| syn::Error::new(span, e.to_string()))?;
        let path = entry.path();
        if path.is_dir() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(base) = file_name.strip_suffix(".down.sql") {
            down_files.insert(base.to_owned(), path);
        } else if let Some(stem) = file_name.strip_suffix(".sql") {
            up_files.push((stem.to_owned(), path));
        }
    }

    // Validate each stem follows NNNN_description and sort by version. We
    // reproduce the validator inline (rather than calling into the runtime
    // crate) so the macro stays free of runtime deps.
    let mut entries: Vec<(String, PathBuf, Option<PathBuf>)> = Vec::with_capacity(up_files.len());
    for (stem, up_path) in up_files {
        validate_stem(&stem, &up_path).map_err(|msg| syn::Error::new(span, msg))?;
        let down_path = down_files.remove(&stem);
        entries.push((stem, up_path, down_path));
    }
    entries.sort_by(|a, b| typedpg_core::migrations::compare_migration_names(&a.0, &b.0));

    // Generate the call to MigrationSource::from_embedded. Each up/down
    // path goes through include_str!, so cargo re-runs the macro when any
    // SQL file changes. The path is relative to the invoking crate (see
    // `crate::include_path`): the expansion must not name the checkout.
    let tuples = entries.iter().map(|(stem, up, down)| {
        let stem_lit = LitStr::new(stem, span);
        let up = crate::include_path::include_str(up, manifest_dir);
        let down_tokens = match down {
            Some(d) => {
                let d = crate::include_path::include_str(d, manifest_dir);
                quote! { ::core::option::Option::Some(#d) }
            }
            None => quote! { ::core::option::Option::None },
        };
        quote! { ( #stem_lit, #up, #down_tokens ) }
    });

    // A file added to the directory is in no `include_str!` yet.
    let inventory = crate::recorded::inventory();
    Ok(quote! {{
        #inventory
        ::typedpg::migrate::MigrationSource::from_embedded([
            #(#tuples),*
        ])
        .expect("embed_migrations! produced an invalid MigrationSource (this is a bug)")
    }})
}

/// Inline copy of `MigrationSource::from_dir`'s stem validator. Returning
/// the same error wording keeps the user experience consistent across the
/// runtime and macro paths.
fn validate_stem(stem: &str, path: &std::path::Path) -> Result<(), String> {
    let underscore_pos = stem.find('_').ok_or_else(|| {
        format!(
            "migration file does not follow NNNN_description.sql format: {}",
            path.display()
        )
    })?;
    let prefix = &stem[..underscore_pos];
    let description = &stem[underscore_pos + 1..];
    if prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!(
            "migration file does not have a numeric prefix (NNNN_...): {}",
            path.display()
        ));
    }
    if description.is_empty() {
        return Err(format!(
            "migration file has no description after prefix: {}",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{EmbedInput, expand_in};

    fn expand_from(manifest_dir: &Path, path: &str) -> String {
        let input: EmbedInput = syn::parse_str(&format!("{path:?}")).unwrap();
        expand_in(input, manifest_dir).unwrap().to_string()
    }

    /// The expansion must not name the checkout: the same crate expanded in
    /// two checkouts has to produce the same tokens, or no build cache
    /// (sccache, `target/` copied between worktrees) can be reused.
    #[test]
    fn the_expansion_names_the_migrations_relative_to_the_crate() {
        let dir = tempfile::tempdir().unwrap();
        let migrations = dir.path().join("migrations");
        std::fs::create_dir_all(&migrations).unwrap();
        std::fs::write(migrations.join("0001_init.sql"), "CREATE TABLE a ();").unwrap();
        std::fs::write(migrations.join("0001_init.down.sql"), "DROP TABLE a;").unwrap();
        std::fs::write(migrations.join("0002_more.sql"), "CREATE TABLE b ();").unwrap();

        let manifest_dir = dir.path();
        let text = expand_from(manifest_dir, "./migrations");

        assert!(
            !text.contains(&manifest_dir.display().to_string()),
            "{text}"
        );
        assert!(text.contains("CARGO_MANIFEST_DIR"), "{text}");
        assert!(text.contains("concat"), "{text}");
        assert!(text.contains("migrations/0001_init.sql"), "{text}");
        assert!(text.contains("migrations/0001_init.down.sql"), "{text}");
        assert!(text.contains("migrations/0002_more.sql"), "{text}");
        // The stem the runtime keys on stays the bare `NNNN_description`.
        assert!(text.contains("\"0001_init\""), "{text}");
        assert!(!text.contains("/0001_init\""), "{text}");
    }

    /// The same directory expanded from two different checkouts yields the
    /// same tokens.
    #[test]
    fn two_checkouts_of_the_same_crate_expand_alike() {
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        for dir in [one.path(), two.path()] {
            std::fs::create_dir_all(dir.join("migrations")).unwrap();
            std::fs::write(dir.join("migrations/0001_init.sql"), "CREATE TABLE a ();").unwrap();
        }
        assert_eq!(
            expand_from(one.path(), "./migrations"),
            expand_from(two.path(), "./migrations"),
        );
    }

    /// A directory named outside the crate cannot be spelled relative to it,
    /// so it keeps its absolute path — the one case the fix cannot cover.
    #[test]
    fn a_path_outside_the_crate_keeps_its_absolute_spelling() {
        let crate_dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let shared = elsewhere.path().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("0001_init.sql"), "SELECT 1;").unwrap();

        let text = expand_from(crate_dir.path(), &shared.display().to_string());
        assert!(
            text.contains(&shared.join("0001_init.sql").display().to_string()),
            "{text}"
        );
        assert!(
            !text.contains(&crate_dir.path().display().to_string()),
            "{text}"
        );
    }
}
