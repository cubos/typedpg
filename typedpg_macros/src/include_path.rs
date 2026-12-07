//! How the generated code names the source files it embeds or depends on.
//!
//! Every path a macro writes into its expansion is part of the crate's
//! fingerprint, so an absolute path — the checkout's own
//! `CARGO_MANIFEST_DIR` — makes the same crate expand differently in two
//! checkouts of the same revision: a worktree, a copy of `target/`, a
//! shared build cache (`sccache`) all see two unrelated crates, and nothing
//! is reused.
//!
//! The emitted `include_str!` therefore names the file relative to the
//! invoking crate's `CARGO_MANIFEST_DIR`, through
//! `concat!(env!("CARGO_MANIFEST_DIR"), "/", "<relative>")`. Both macros
//! are built into the compiler: the path is resolved in the crate that
//! invokes the macro, exactly as a plain literal would be, and the file is
//! tracked as a dependency the same way. The macro itself still reads the
//! files through the absolute path at expansion time; only the tokens are
//! relative.

use std::path::{Component, Path};

use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::LitStr;

/// The `include_str!` call reading `path`, for the crate invoking the macro.
///
/// `manifest_dir` is that crate's `CARGO_MANIFEST_DIR`, which the macro
/// resolved `path` against. A path outside it — an absolute path in the
/// config, which cannot be named relative to the crate — is emitted as it
/// is: there is no checkout-independent spelling for it.
pub fn include_str(path: &Path, manifest_dir: &Path) -> TokenStream {
    let Some(relative) = relative_to(path, manifest_dir) else {
        let literal = LitStr::new(&path.to_string_lossy(), Span::call_site());
        return quote! { ::core::include_str!(#literal) };
    };
    let relative = LitStr::new(&relative, Span::call_site());
    quote! {
        ::core::include_str!(::core::concat!(
            ::core::env!("CARGO_MANIFEST_DIR"),
            "/",
            #relative,
        ))
    }
}

/// `path` as the invoking crate spells it: relative to `manifest_dir`, with
/// `/` separators and no `./` segments. `None` when it is not under it.
fn relative_to(path: &Path, manifest_dir: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for component in path.strip_prefix(manifest_dir).ok()?.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            // A configured `../shared/migrations` reaches outside the crate
            // but keeps its meaning in every checkout.
            Component::ParentDir => parts.push("..".to_owned()),
            Component::CurDir => {}
            // An absolute path is not under the manifest dir: a rooted
            // component only shows up after a mismatch strip_prefix misses
            // (a Windows drive, a second root).
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::{include_str, relative_to};

    #[test]
    fn a_path_in_the_crate_is_named_relative_to_the_manifest_dir() {
        let manifest = std::path::Path::new("/checkout/app");
        let path = manifest.join("migrations").join("0001_init.sql");
        assert_eq!(
            relative_to(&path, manifest).as_deref(),
            Some("migrations/0001_init.sql")
        );

        let tokens = include_str(&path, manifest).to_string();
        assert!(tokens.contains("CARGO_MANIFEST_DIR"), "{tokens}");
        assert!(tokens.contains("concat"), "{tokens}");
        assert!(tokens.contains("0001_init.sql"), "{tokens}");
        // The expansion carries no absolute path: the same crate is the
        // same tokens in every checkout.
        assert!(!tokens.contains("/checkout"), "{tokens}");
    }

    #[test]
    fn dot_and_parent_segments_survive() {
        let manifest = std::path::Path::new("/checkout/app");
        let path = manifest.join("./migrations/../migrations/0001_init.sql");
        assert_eq!(
            relative_to(&path, manifest).as_deref(),
            Some("migrations/../migrations/0001_init.sql")
        );
        let shared = manifest.join("../shared/migrations/0001_init.sql");
        assert_eq!(
            relative_to(&shared, manifest).as_deref(),
            Some("../shared/migrations/0001_init.sql")
        );
    }

    #[test]
    fn an_absolute_path_elsewhere_stays_a_literal() {
        let manifest = std::path::Path::new("/checkout/app");
        let path = std::path::Path::new("/elsewhere/migrations/0001_init.sql");
        assert_eq!(relative_to(path, manifest), None);
        let tokens = include_str(path, manifest).to_string();
        assert!(
            tokens.contains("/elsewhere/migrations/0001_init.sql"),
            "{tokens}"
        );
        assert!(!tokens.contains("CARGO_MANIFEST_DIR"), "{tokens}");
    }
}
