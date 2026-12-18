//! DDL application test binary.
//!
//! Each submodule tests a DDL feature by:
//! 1. Applying a sequence of migrations (via `build` or `try_apply`)
//! 2. Asserting the resulting schema snapshot state, or the specific
//!    `DdlError` variant when the migration is expected to fail.
//!
//! Compare with the `query` binary, which tests query analysis semantics
//! against a prepared schema — not schema construction itself.

#[macro_use]
mod common;

// ── Feature files ────────────────────────────────────────────────────────────
#[path = "ddl/alter_table.rs"]
mod alter_table;
#[path = "ddl/casts.rs"]
mod casts;
#[path = "ddl/catalog_depend.rs"]
mod catalog_depend;
#[path = "ddl/catalog_state.rs"]
mod catalog_state;
#[path = "ddl/constraints.rs"]
mod constraints;
#[path = "ddl/create_table.rs"]
mod create_table;
#[path = "ddl/do_block_errors.rs"]
mod do_block_errors;
#[path = "ddl/drop.rs"]
mod drop_objects;
#[path = "ddl/enforced.rs"]
mod enforced;
#[path = "ddl/extensions.rs"]
mod extensions;
#[path = "ddl/functions.rs"]
mod functions;
#[path = "ddl/generated.rs"]
mod generated;
#[path = "ddl/located.rs"]
mod located;
#[path = "ddl/misc.rs"]
mod misc;
#[path = "ddl/not_null.rs"]
mod not_null;
#[path = "ddl/operators.rs"]
mod operators;
#[path = "ddl/postgres_18_7.rs"]
mod postgres_18_7;
#[path = "ddl/privileges.rs"]
mod privileges;
#[path = "ddl/procedures.rs"]
mod procedures;
#[path = "ddl/rename.rs"]
mod rename;
#[path = "ddl/schemas.rs"]
mod schemas;
#[path = "ddl/temporal.rs"]
mod temporal;
#[path = "ddl/third_party_extensions.rs"]
mod third_party_extensions;
#[path = "ddl/types.rs"]
mod types;
#[path = "ddl/uncertain.rs"]
mod uncertain;
#[path = "ddl/views.rs"]
mod views;

// ── Coverage gaps (empty; populate as features get covered) ──────────────────
#[path = "ddl/indexes.rs"]
mod indexes;
#[path = "ddl/inheritance.rs"]
mod inheritance;
#[path = "ddl/sequences.rs"]
mod sequences;
#[path = "ddl/triggers.rs"]
mod triggers;
