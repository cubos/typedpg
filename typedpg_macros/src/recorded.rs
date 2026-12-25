//! Reading the query record `typedpg_build`'s build script wrote (see
//! [`typedpg_analyzer::record`]).
//!
//! A statement found in it is not analyzed again, and the crate depends on
//! the record's hash instead of the migrations. The record is only an
//! optimization: without one, or without the statement in it, the macros
//! analyze the statement themselves.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use proc_macro2::TokenStream;
use sha2::{Digest, Sha256};
use typedpg_analyzer::record::{
    CopyTarget, FILE_NAME, HASH_ENV, INVENTORY_NAME, RecordReader, RecordedConfig, RecordedQuery,
};
use typedpg_core::config::ResolvedConfig;

thread_local! {
    /// The record last read, under its path and hash: every statement of a
    /// crate looks into the same one. The hash is the content's, so what was
    /// read under it stays right.
    static RECORD: RefCell<Option<Kept>> = const { RefCell::new(None) };
}

/// A record, under its path and hash.
type Kept = ((PathBuf, String), Rc<RecordReader>);

/// The crate's record, when its build script wrote one.
fn record() -> Option<Rc<RecordReader>> {
    let hash = std::env::var(HASH_ENV).ok()?;
    let path = PathBuf::from(std::env::var_os("OUT_DIR")?).join(FILE_NAME);
    let key = (path, hash);
    RECORD.with(|kept| {
        let mut kept = kept.borrow_mut();
        if let Some((k, record)) = &*kept
            && *k == key
        {
            return Some(Rc::clone(record));
        }
        let record = Rc::new(read(&key.0, &key.1)?);
        *kept = Some((key, Rc::clone(&record)));
        Some(record)
    })
}

/// The record at `path`, if its content is the one `hash` names: Cargo never
/// cleans `OUT_DIR`, so a file may be left from another build.
fn read(path: &std::path::Path, hash: &str) -> Option<RecordReader> {
    let text = std::fs::read_to_string(path).ok()?;
    let found: String = Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    (found == hash).then(|| RecordReader::parse(&text))?
}

/// The recorded query `text` of `database`, checked as `roles`.
pub fn query(
    database: Option<&str>,
    config: &ResolvedConfig<'_>,
    roles: &[String],
    text: &str,
) -> Option<RecordedQuery> {
    record()?
        .query(database, &RecordedConfig::of(config), roles, text)
        .cloned()
}

/// The recorded `copy_in!` target `text` of `database`, checked as `roles`.
pub fn copy_in(
    database: Option<&str>,
    config: &ResolvedConfig<'_>,
    roles: &[String],
    text: &str,
) -> Option<CopyTarget> {
    record()?
        .copy_in(database, &RecordedConfig::of(config), roles, text)
        .cloned()
}

/// The item that makes the crate depend on the record: a compiler cache
/// sees the hash, and only the hash.
pub fn dependency() -> TokenStream {
    quote::quote! { const _: &str = ::core::env!(#HASH_ENV); }
}

/// The item that makes the crate depend on the inventory of the migrations,
/// when its build script keeps one ([`INVENTORY_NAME`]).
pub fn inventory() -> Option<TokenStream> {
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR")?);
    if !out_dir.with_file_name(INVENTORY_NAME).is_file() {
        return None;
    }
    let relative = format!("/../{INVENTORY_NAME}");
    Some(quote::quote! {
        const _: &str = ::core::include_str!(::core::concat!(
            ::core::env!("OUT_DIR"),
            #relative
        ));
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_left_from_another_build_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let text = typedpg_analyzer::record::RecordBuilder::default().finish();
        let hash: String = Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(read(&path, &hash).is_none());
        std::fs::write(&path, &text).unwrap();
        assert!(read(&path, &hash).is_some());
        std::fs::write(&path, format!("{text} ")).unwrap();
        assert!(read(&path, &hash).is_none());
    }
}
