//! Check the queries when a migration changes, before the crate is compiled.
//!
//! See `typedpg_build::record_queries` for details.
fn main() {
    typedpg_build::record_queries();
}
