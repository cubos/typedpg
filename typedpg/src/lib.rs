//! Typed PostgreSQL access with compile-time query verification.
//!
//! `typedpg` checks your SQL queries against a real PostgreSQL schema at compile time,
//! generating type-safe Rust code with zero runtime overhead. Write plain SQL, get full
//! type safety.
//!
//! # Philosophy
//!
//! - **Postgres-only** -- no abstraction over multiple databases. Embraces PostgreSQL
//!   features like `JSONB`, advisory locks, and `CREATE DOMAIN`.
//! - **SQL-native** -- write real SQL, not a Rust DSL. The `sql!` macro takes a SQL
//!   string and verifies it at compile time.
//! - **Compile-time checked** -- the proc macro reads your migrations, reconstructs the
//!   PostgreSQL schema in memory, and statically type-checks every query against it.
//!   No external server, no live database connection — just the migrations on disk.
//! - **Human-friendly syntax** -- use `$name` for parameters instead of `$1`. Use
//!   `$..spread` for bulk inserts. Get named fields on output structs, not positional
//!   indices.
//!
//! # Quick start
//!
//! Add to your `Cargo.toml`:
//!
//! ```toml
//! [dependencies]
//! typedpg = "0.8"
//! deadpool-postgres = "0.14"
//! tokio-postgres = "0.7"
//! tokio = { version = "1", features = ["full"] }
//!
//! [package.metadata.typedpg.database]
//! migrations = "./migrations"
//! ```
//!
//! Optionally, add a `build.rs` next to your `Cargo.toml` so that *adding*
//! a migration file re-checks the `sql!` macros too (see [Rebuilding when
//! migrations change](#rebuilding-when-migrations-change)):
//!
//! ```ignore
//! // build.rs
//! fn main() {
//!     typedpg::build::track_migrations();
//! }
//! ```
//!
//! ```toml
//! [build-dependencies]
//! typedpg = "0.8"
//! ```
//!
//! Create `migrations/0001_create_users.sql`:
//!
//! ```sql
//! CREATE TABLE users (
//!     id    SERIAL PRIMARY KEY,
//!     name  TEXT NOT NULL,
//!     email TEXT NOT NULL UNIQUE
//! );
//! ```
//!
//! Use it:
//!
//! ```rust,ignore
//! use typedpg::sql;
//!
//! let users = sql!(pool, "SELECT id, name, email FROM users")
//!     .fetch_all()
//!     .await?;
//!
//! for user in &users {
//!     println!("{}: {} ({})", user.id, user.name, user.email);
//! }
//! ```
//!
//! That's it. The macro statically analyses every query against the schema built from
//! your migrations — purely at compile time, with no database connection required.
//!
//! # Configuration
//!
//! Every setting has a default; migrations are read from `./migrations`:
//!
//! ```toml
//! [package.metadata.typedpg.database]
//! migrations = "./migrations"             # optional, the default
//! extra_migrations = ["../shared/migrations"]  # optional, compile-time only
//!
//! [package.metadata.typedpg.migrations]
//! table = "public._migrations"            # optional, tracking table name
//! lock_id = 713705                        # optional, advisory lock ID
//! use_transaction = true                  # optional, wrap each migration in a tx
//! fail_on_drift = true                    # optional, abort if applied migration's statements changed
//!
//! [package.metadata.typedpg.types]          # optional, PG type → Rust type
//! user_preferences = "crate::UserPrefs"   # a JSONB domain (serde)
//! user_role = "crate::UserRole"           # an enum (Display + FromStr)
//! "public.address" = "crate::Address"     # a composite (rebuilt field by field)
//! "extensions.ltree" = "String"           # any other type (ToSql + FromSql)
//! ```
//!
//! A key typedpg does not know is a compile error, not silently ignored.
//!
//! Crates that talk to more than one database declare each additional one
//! under `[package.metadata.typedpg.databases.<name>]` (same shape: `database`,
//! `migrations`, `types`) and select it at the call site with
//! `sql!(db = <name>, ...)`. See the [Multiple databases](#multiple-databases)
//! section below.
//!
//! # Rebuilding when migrations change
//!
//! The `sql!` macro reads your migration files at compile time and records
//! the ones it read as dependencies of the generated code (the way
//! `include_str!` does): editing or deleting a migration recompiles the
//! crate, re-running every `sql!`.
//!
//! A file dependency can't see a file *added* to the directory. A one-line
//! `build.rs` calling [`build::track_migrations`] tells Cargo to watch every
//! migration directory (recursively, so future files count too) and to
//! recompile when their contents change. See the [`build`] module for
//! details.
//!
//! In a workspace with many crates, the `typedpg_build` crate's
//! `record_queries()` replaces it, so that a compiler cache such as sccache
//! reuses the crates whose queries a migration doesn't affect.
//!
//! # The `sql!` macro
//!
//! The macro verifies your SQL at compile time and generates an anonymous struct
//! for the result columns. It supports four terminal methods:
//!
//! ```rust,ignore
//! use typedpg::sql;
//!
//! # async fn example(pool: &deadpool_postgres::Pool) -> Result<(), typedpg::Error> {
//! // fetch_all -- returns Vec<Row>. Use for SELECT queries expecting multiple rows.
//! let users = sql!(pool, "SELECT id, name FROM users")
//!     .fetch_all()
//!     .await?;
//!
//! // fetch_one -- returns a single Row. Returns Error::NoRows { .. } if empty.
//! let user = sql!(pool, "SELECT id, name FROM users WHERE id = $id", id = 1)
//!     .fetch_one()
//!     .await?;
//!
//! // fetch_optional -- returns Option<Row>. Use when the row might not exist.
//! let maybe_user = sql!(pool, "SELECT id, name FROM users WHERE id = $id", id = 42)
//!     .fetch_optional()
//!     .await?;
//!
//! // execute -- returns u64 (number of affected rows). Use for INSERT/UPDATE/DELETE.
//! let rows_affected = sql!(pool, "DELETE FROM users WHERE id = $id", id = 1)
//!     .execute()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Named parameters
//!
//! Parameters use `$name` syntax in SQL. You can provide values with explicit
//! assignment or rely on scope capture (like closures):
//!
//! ```rust,ignore
//! use typedpg::sql;
//!
//! # async fn example(pool: &deadpool_postgres::Pool) -> Result<(), typedpg::Error> {
//! // Explicit assignment
//! let user = sql!(
//!     pool,
//!     "SELECT id, name FROM users WHERE email = $email",
//!     email = "alice@example.com"
//! )
//!     .fetch_one()
//!     .await?;
//!
//! // Scope capture -- if a variable `email` is in scope, just use $email
//! let email = "alice@example.com".to_string();
//! let user = sql!(
//!     pool,
//!     "SELECT id, name FROM users WHERE email = $email"
//! )
//!     .fetch_one()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Bulk insert with `$..spread`
//!
//! Insert multiple rows in a single statement using the spread syntax. The macro
//! expands `$..items { field1, field2 }` into a multi-row `VALUES` clause:
//!
//! ```rust,ignore
//! use typedpg::sql;
//!
//! # struct NewUser { name: String, email: String }
//! # async fn example(pool: &deadpool_postgres::Pool) -> Result<(), typedpg::Error> {
//! let new_users = vec![
//!     NewUser { name: "Alice".into(), email: "alice@example.com".into() },
//!     NewUser { name: "Bob".into(),   email: "bob@example.com".into() },
//! ];
//!
//! let rows_affected = sql!(
//!     pool,
//!     "INSERT INTO users (name, email) VALUES $..new_users { name, email }"
//! )
//!     .execute()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Domain types (JSONB)
//!
//! Map PostgreSQL `CREATE DOMAIN ... AS JSONB` types to Rust structs that
//! implement `serde::Serialize` and `serde::Deserialize`. Configure the mapping
//! in `Cargo.toml`:
//!
//! ```toml
//! [package.metadata.typedpg.types]
//! user_preferences = "crate::domains::UserPreferences"
//! ```
//!
//! Then the `sql!` macro automatically serializes and deserializes through the
//! mapped Rust type instead of raw `serde_json::Value`.
//!
//! # Transactions
//!
//! The [`Executor`] trait is implemented for `tokio_postgres::Transaction`, so you
//! can pass a transaction directly to `sql!`:
//!
//! ```rust,ignore
//! use typedpg::sql;
//!
//! # async fn example(pool: &deadpool_postgres::Pool) -> Result<(), typedpg::Error> {
//! let mut client = pool.get().await?;
//! let tx = client.transaction().await?;
//!
//! sql!(&tx, "INSERT INTO users (name, email) VALUES ($name, $email)",
//!     name = "Charlie", email = "charlie@example.com")
//!     .execute()
//!     .await?;
//!
//! sql!(&tx, "UPDATE users SET name = $name WHERE email = $email",
//!     name = "Charles", email = "charlie@example.com")
//!     .execute()
//!     .await?;
//!
//! tx.commit().await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Mapping rows to your own structs
//!
//! `sql!` synthesises an anonymous result struct for every query. When you
//! want to return a struct you already own — typically a domain type shared
//! across several queries — derive [`FromRow`] and use the `fetch_*_as::<T>`
//! methods generated alongside the default ones:
//!
//! ```rust,ignore
//! #[derive(typedpg::FromRow)]
//! struct User {
//!     id: i32,
//!     name: String,
//!     email: Option<String>,
//! }
//!
//! let user: User = sql!(pool, "SELECT id, name, email FROM users WHERE id = $id", id = 1)
//!     .fetch_one_as::<User>()
//!     .await?;
//! ```
//!
//! `T` is checked against the query at compile time: each field must have an
//! output column of the same name (a `"col!"` / `"col?"` alias names the
//! column `col`), and the field's type must be the column's Rust type, or an
//! `Option` of it — `age: i32` for a nullable `age` is a compile error. The
//! row is decoded the way `sql!` decodes its own struct, so fields of mapped
//! enum, JSONB-domain and composite types work too.
//!
//! # Multiple databases
//!
//! Declare a named database under `[package.metadata.typedpg.databases.<name>]`
//! in your `Cargo.toml` (each with its own `migrations`, `[migrations]`
//! runner settings, and `[types]` map), then select it at the call site with
//! a `db = <name>` prefix:
//!
//! ```rust,ignore
//! // Default database (uses the top-level [typedpg.database] config)
//! let users = sql!(app_pool, "SELECT id, name FROM users")
//!     .fetch_all().await?;
//!
//! // Named database (uses [typedpg.databases.analytics.*])
//! let metrics = sql!(db = analytics, warehouse_pool,
//!     "SELECT kind, total FROM daily_metrics")
//!     .fetch_all().await?;
//! ```
//!
//! `typedpg` does not multiplex pools — the executor (`app_pool` /
//! `warehouse_pool`) is still your responsibility. The `db = ...` prefix only
//! tells the compile-time analyzer which schema to type-check against.
//!
//! # Migrations (programmatic API)
//!
//! Use the [`migrate`] module to run migrations at application startup:
//!
//! ```rust,no_run
//! use typedpg::migrate::{MigrationSource, MigrationsConfig, run};
//! use std::path::Path;
//!
//! # async fn example() -> Result<(), typedpg::Error> {
//! // Connect directly with tokio-postgres for migrations
//! let (mut client, connection) =
//!     tokio_postgres::connect("host=localhost dbname=mydb user=postgres", tokio_postgres::NoTls).await?;
//! tokio::spawn(connection);
//!
//! let source = MigrationSource::from_dir(Path::new("./migrations"))?;
//! let config = MigrationsConfig::default();
//! let applied = run(&mut client, &source, &config).await?;
//! println!("Applied {} migrations", applied.len());
//! # Ok(())
//! # }
//! ```
//!
//! For binaries that should ship without their migration files on disk, the
//! [`macro@embed_migrations`] macro bakes the SQL into the binary at compile
//! time:
//!
//! ```rust,ignore
//! use typedpg::migrate::{MigrationsConfig, run};
//!
//! let source = typedpg::embed_migrations!("./migrations");
//! let applied = run(&mut client, &source, &MigrationsConfig::default()).await?;
//! ```
//!
//! See the [`migrate`] module for details on [`migrate::status`] and [`migrate::revert`].
//!
//! # Pool setup
//!
//! `typedpg` does **not** create or manage connection pools — that is the
//! application's responsibility. This crate implements [`Executor`] for common
//! pool types so you can pass them directly to `sql!`.
//!
//! ## With `deadpool-postgres` (default feature: `deadpool`)
//!
//! ```rust,no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use deadpool_postgres::{Config, Runtime};
//! use tokio_postgres::NoTls;
//!
//! let mut cfg = Config::new();
//! cfg.url = Some(std::env::var("DATABASE_URL")?);
//! let pool = cfg.create_pool(Some(Runtime::Tokio1), NoTls)?;
//!
//! // Pass `&pool` directly to sql! -- acquires a connection automatically
//! // Or get a dedicated connection: pool.get().await?
//! # Ok(())
//! # }
//! ```
//!
//! ## With `bb8-postgres` (feature: `bb8`)
//!
//! ```toml
//! typedpg = { version = "0.8", default-features = false, features = ["bb8"] }
//! bb8-postgres = "0.9"
//! ```
//!
//! # The `Executor` trait
//!
//! The [`Executor`] trait abstracts over connection types. It is implemented for:
//!
//! | Type | Feature | Behavior |
//! |------|---------|----------|
//! | `deadpool_postgres::Pool` | `deadpool` (default) | Acquires a connection per query |
//! | `deadpool_postgres::Object` | `deadpool` (default) | Uses the pooled connection |
//! | `bb8::Pool<PostgresConnectionManager<Tls>>` | `bb8` | Acquires a connection per query |
//! | `tokio_postgres::Client` | always | Uses the raw client directly |
//! | `tokio_postgres::Transaction<'_>` | always | Executes within the transaction |
//!
//! You do not call `Executor` methods directly -- the `sql!` macro generates code
//! that is generic over any `Executor` implementation.
//!
//! # Type mapping
//!
//! The following PostgreSQL types are supported and mapped to Rust types automatically:
//!
//! | PostgreSQL type | Rust type |
//! |-----------------|-----------|
//! | `bool` | `bool` |
//! | `int2` / `smallint` | `i16` |
//! | `int4` / `integer` | `i32` |
//! | `int8` / `bigint` | `i64` |
//! | `float4` / `real` | `f32` |
//! | `float8` / `double precision` | `f64` |
//! | `numeric` / `decimal` | `rust_decimal::Decimal` |
//! | `text` / `varchar` / `char(n)` / `name` | `String` |
//! | `"char"` | `i8` |
//! | `bytea` | `Vec<u8>` |
//! | `uuid` | `uuid::Uuid` |
//! | `date` | `chrono::NaiveDate` |
//! | `time` | `chrono::NaiveTime` |
//! | `timestamp` | `chrono::NaiveDateTime` |
//! | `timestamptz` | `chrono::DateTime<chrono::Utc>` |
//! | `timetz` | [`types::TimeTz`] |
//! | `interval` | [`types::Interval`] |
//! | `json` / `jsonb` | `serde_json::Value` |
//! | `inet` | `cidr::IpInet` (crate `cidr` 0.3) |
//! | `cidr` | `cidr::IpCidr` |
//! | `macaddr` | `eui48::MacAddress` (crate `eui48` 1) |
//! | `oid`, `xid`, `cid`, `regclass` and the other `reg*` types | `u32` |
//! | `xid8` | [`types::Xid8`] |
//! | `oid8` | [`types::Oid8`] |
//! | `pg_lsn` | [`types::PgLsn`] |
//! | ranges (`int4range`, `tstzrange`, …) | [`types::Range<T>`] |
//! | built-in multiranges (`int4multirange`, …) | [`types::MultiRange<T>`] |
//! | `void` | `()` |
//! | `T[]` | `Vec<T>` |
//!
//! Types declared in your own schema — JSONB domains, enums, and types from
//! extensions like `pgvector` — are mapped through the
//! `[package.metadata.typedpg.{domains, enums, types}]` sections shown above.
//! See `typedpg_macros::pg_type_map` for the full set of recognized built-ins.
//!
//! Composite types and anonymous `ROW(...)` / subquery records are decoded
//! into a Rust struct synthesized by the `sql!` macro, one typed field per
//! composite attribute (nested composites nest). Pointing a composite at a
//! pre-existing struct via `[package.metadata.typedpg.types]` makes the
//! macro rebuild *that* struct field-by-field instead — its field names must
//! match the composite's attributes.
//!
//! Nullable columns (no `NOT NULL` constraint) are wrapped in `Option<T>`.

mod copy;
mod decode;
pub mod error;
pub mod executor;
pub mod from_row;
pub mod migrate;
mod pool; // Executor impls for pool types (deadpool, bb8)
mod spread;
pub mod stream;
pub mod types;

pub use error::Error;
pub use executor::Executor;
pub use from_row::FromRow;
pub use stream::{QueryStream, RowStream};

/// Build-script helpers — re-exported from `typedpg_core`.
///
/// Call [`build::track_migrations`] from your crate's `build.rs` so the `sql!`
/// macro is re-checked whenever a migration file is added (edits are tracked
/// without it).
pub use typedpg_core::build;

pub use typedpg_macros::FromRow;
/// Re-export the `embed_migrations!` macro from `typedpg_macros`.
///
/// See the [`macro@embed_migrations`] documentation for usage details.
pub use typedpg_macros::embed_migrations;
/// Re-export the `sql!` macro from `typedpg_macros`.
///
/// See the [`macro@sql`] documentation for full syntax, examples, and
/// configuration details.
pub use typedpg_macros::sql;

/// Re-export the `copy_in!` macro from `typedpg_macros`: bulk-load rows with
/// a binary `COPY ... FROM STDIN`. See [`macro@copy_in`].
pub use typedpg_macros::copy_in;

// Re-export rust_decimal so generated code can reference it.
pub use rust_decimal;

/// Re-exports used by the `sql!` macro generated code.
/// Not part of the public API — do not rely on these directly.
#[doc(hidden)]
pub mod __private {
    pub use crate::copy::CopyRow;
    pub use crate::decode::{read_column, read_named_column};
    pub use crate::executor::{
        ParamType, UnspecifiedKind, run_execute, run_query, run_query_stream,
    };
    pub use crate::spread::{
        ARRAY_THRESHOLD, MAX_PARAMS, SqlPiece, ValuesItem, spread_budget, spread_sql, uses_arrays,
    };
    pub use bytes;
    pub use tokio_postgres;

    use bytes::{Buf, BytesMut};
    use tokio_postgres::types::{Format, FromSql, IsNull, Kind, ToSql, Type, to_sql_checked};

    /// Reads (and binds) a value as `T` through the type its binary format
    /// is that of, where `T`'s `FromSql` / `ToSql` impl would refuse the
    /// value's own type:
    ///
    /// - an array of a domain is an array of the domain's base type.
    ///   PostgreSQL describes a domain-typed column by its base type, but an
    ///   array of a domain has its own array type, whose element is the
    ///   domain — and `FromSql` impls (`Vec<i32>`, `Vec<serde_json::Value>`)
    ///   accept only their base element types;
    /// - the `reg*` OID alias types (`regclass`, `regtype`, …), `xid` and
    ///   `cid` are `oid`s: an unsigned 4-byte integer, read as `u32`;
    /// - `record[]` is an array of `record`s: `tokio_postgres` knows it as a
    ///   pseudo-type, which `Vec`'s impls refuse (and its `from_sql`
    ///   panics on, expecting an array).
    ///
    /// Arrays of either are bound with their own element type OID in the
    /// array header, which `array_recv` checks.
    ///
    /// An `int2vector` / `oidvector` (read as a `Vec` of its elements) is
    /// bound in its text form, `1 2 3`: its receive function refuses the
    /// binary form of an empty one (`array_recv` makes it zero-dimensional,
    /// and `int2vectorrecv` wants one dimension).
    #[doc(hidden)]
    #[derive(Debug)]
    pub struct BaseTyped<T>(pub T);

    /// The 4-byte unsigned types `u32`'s impls (which accept only `oid`)
    /// read and write.
    fn is_oid_like(ty: &Type) -> bool {
        matches!(
            *ty,
            Type::REGPROC
                | Type::REGPROCEDURE
                | Type::REGOPER
                | Type::REGOPERATOR
                | Type::REGCLASS
                | Type::REGTYPE
                | Type::REGNAMESPACE
                | Type::REGROLE
                | Type::REGCOLLATION
                | Type::REGCONFIG
                | Type::REGDICTIONARY
                | Type::XID
                | Type::CID
        )
    }

    /// The type a value of `ty` is (de)serialized as, if not `ty` itself.
    fn wire_type(ty: &Type) -> Option<Type> {
        if is_oid_like(ty) {
            return Some(Type::OID);
        }
        if *ty == Type::RECORD_ARRAY {
            return Some(Type::new(
                ty.name().to_owned(),
                ty.oid(),
                Kind::Array(Type::RECORD),
                ty.schema().to_owned(),
            ));
        }
        let Kind::Array(member) = ty.kind() else {
            return None;
        };
        let mut base = member;
        while let Kind::Domain(inner) = base.kind() {
            base = inner;
        }
        let base = if is_oid_like(base) {
            Type::OID
        } else if std::ptr::eq(base, member) {
            return None;
        } else {
            base.clone()
        };
        Some(Type::new(
            ty.name().to_owned(),
            ty.oid(),
            Kind::Array(base),
            ty.schema().to_owned(),
        ))
    }

    impl<'a, T: FromSql<'a>> FromSql<'a> for BaseTyped<T> {
        fn from_sql(
            ty: &Type,
            raw: &'a [u8],
        ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
            Self::from_sql_nullable(ty, Some(raw))
        }

        fn from_sql_null(ty: &Type) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
            Self::from_sql_nullable(ty, None)
        }

        fn from_sql_nullable(
            ty: &Type,
            raw: Option<&'a [u8]>,
        ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
            match wire_type(ty) {
                Some(wire) => T::from_sql_nullable(&wire, raw).map(BaseTyped),
                None => T::from_sql_nullable(ty, raw).map(BaseTyped),
            }
        }

        fn accepts(ty: &Type) -> bool {
            match wire_type(ty) {
                Some(wire) => T::accepts(&wire),
                None => T::accepts(ty),
            }
        }
    }

    /// Whether `ty` is `int2vector` or `oidvector`, bound in text.
    fn is_vector(ty: &Type) -> bool {
        matches!(*ty, Type::INT2_VECTOR | Type::OID_VECTOR)
    }

    /// The text form (`1 2 3`) of the binary array `bytes` of `int2` or
    /// `oid` elements (`ty`: `int2vector` or `oidvector`).
    fn vector_text(
        ty: &Type,
        mut bytes: &[u8],
        out: &mut BytesMut,
    ) -> Result<(), Box<dyn std::error::Error + Sync + Send>> {
        let malformed = || format!("typedpg: malformed {} array", ty.name());
        if bytes.len() < 12 {
            return Err(malformed().into());
        }
        let ndim = bytes.get_i32();
        bytes.advance(8); // the NULL flag and the element type
        let mut count = 1i64;
        for _ in 0..ndim {
            if bytes.len() < 8 {
                return Err(malformed().into());
            }
            count *= i64::from(bytes.get_i32());
            bytes.advance(4); // the lower bound
        }
        if ndim == 0 {
            count = 0;
        }
        let mut text = String::new();
        for i in 0..count {
            if bytes.len() < 4 {
                return Err(malformed().into());
            }
            let len = bytes.get_i32();
            if len < 0 {
                return Err(
                    format!("typedpg: an element of an {} cannot be NULL", ty.name()).into(),
                );
            }
            let len = len as usize;
            if bytes.len() < len {
                return Err(malformed().into());
            }
            let value = match (*ty == Type::INT2_VECTOR, len) {
                (true, 2) => i64::from(bytes.get_i16()),
                (false, 4) => i64::from(bytes.get_u32()),
                _ => return Err(malformed().into()),
            };
            if i > 0 {
                text.push(' ');
            }
            text.push_str(&value.to_string());
        }
        out.extend_from_slice(text.as_bytes());
        Ok(())
    }

    impl<T: ToSql> ToSql for BaseTyped<T> {
        fn to_sql(
            &self,
            ty: &Type,
            out: &mut BytesMut,
        ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
            if is_vector(ty) {
                let mut binary = BytesMut::new();
                let is_null = self.0.to_sql(ty, &mut binary)?;
                if let IsNull::No = is_null {
                    vector_text(ty, &binary, out)?;
                }
                return Ok(is_null);
            }
            let Some(wire) = wire_type(ty) else {
                return self.0.to_sql(ty, out);
            };
            let start = out.len();
            let is_null = self.0.to_sql(&wire, out)?;
            // The element type OID: bytes 8..12 of the binary array format.
            if let (IsNull::No, Kind::Array(member)) = (&is_null, ty.kind()) {
                out[start + 8..start + 12].copy_from_slice(&member.oid().to_be_bytes());
            }
            Ok(is_null)
        }

        fn accepts(ty: &Type) -> bool {
            match wire_type(ty) {
                Some(wire) => T::accepts(&wire),
                None => T::accepts(ty),
            }
        }

        fn encode_format(&self, ty: &Type) -> Format {
            if is_vector(ty) {
                Format::Text
            } else {
                self.0.encode_format(ty)
            }
        }

        to_sql_checked!();
    }

    /// A `void` value, which has no bytes (`void_send` sends none): the
    /// `sql!` macro reads a `void` column as `()` through it.
    #[derive(Debug)]
    pub struct Void;

    impl<'a> FromSql<'a> for Void {
        fn from_sql(
            _ty: &Type,
            _raw: &'a [u8],
        ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
            Ok(Void)
        }

        fn accepts(ty: &Type) -> bool {
            *ty == Type::VOID
        }
    }

    /// Bridge type for PostgreSQL enums.
    ///
    /// `tokio_postgres` will not decode/encode a PG enum as `String` directly:
    /// `FromSql`/`ToSql` for `String` only accept `TEXT`/`VARCHAR`/etc. Enum
    /// values travel on the wire as plain UTF-8 label bytes, so we expose a
    /// thin wrapper whose `accepts` matches any `Kind::Enum` type.
    #[derive(Debug)]
    pub struct EnumString(pub String);

    impl<'a> FromSql<'a> for EnumString {
        fn from_sql(
            _ty: &Type,
            raw: &'a [u8],
        ) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
            Ok(EnumString(std::str::from_utf8(raw)?.to_owned()))
        }

        fn accepts(ty: &Type) -> bool {
            matches!(ty.kind(), Kind::Enum(_))
        }
    }

    impl ToSql for EnumString {
        fn to_sql(
            &self,
            _ty: &Type,
            out: &mut BytesMut,
        ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
            out.extend_from_slice(self.0.as_bytes());
            Ok(IsNull::No)
        }

        fn accepts(ty: &Type) -> bool {
            // (`copy_in!` encodes an enum as `text`, its label's format.)
            matches!(ty.kind(), Kind::Enum(_)) || *ty == Type::TEXT
        }

        to_sql_checked!();
    }

    /// Converts a bare string-like value or an `Option<T: Into<String>>` into
    /// `Option<String>` so callers of `sql!` can pass either at a site that
    /// expects a nullable string parameter.
    ///
    /// Impls are concrete for common string types to avoid coherence
    /// conflicts with a hypothetical future `Option<T>: Into<String>`.
    pub trait IntoOptionString {
        fn into_option_string(self) -> Option<String>;
    }

    impl IntoOptionString for &str {
        fn into_option_string(self) -> Option<String> {
            Some(self.to_owned())
        }
    }

    impl IntoOptionString for String {
        fn into_option_string(self) -> Option<String> {
            Some(self)
        }
    }

    impl IntoOptionString for &String {
        fn into_option_string(self) -> Option<String> {
            Some(self.clone())
        }
    }

    impl<T: Into<String>> IntoOptionString for Option<T> {
        fn into_option_string(self) -> Option<String> {
            self.map(Into::into)
        }
    }

    /// What a `bytea` parameter takes: bytes, and not text. `Vec<u8>` also
    /// converts from `String` and `&str`, which would bind hex text (say, a
    /// digest's `Display`) silently as its UTF-8 bytes; a caller that means
    /// a text's bytes writes `.into_bytes()` / `.as_bytes()`.
    pub trait IntoBytes {
        fn into_bytes(self) -> Vec<u8>;
    }

    impl IntoBytes for Vec<u8> {
        fn into_bytes(self) -> Vec<u8> {
            self
        }
    }

    impl IntoBytes for &Vec<u8> {
        fn into_bytes(self) -> Vec<u8> {
            self.clone()
        }
    }

    impl IntoBytes for &[u8] {
        fn into_bytes(self) -> Vec<u8> {
            self.to_vec()
        }
    }

    impl IntoBytes for &mut [u8] {
        fn into_bytes(self) -> Vec<u8> {
            self.to_vec()
        }
    }

    impl<const N: usize> IntoBytes for [u8; N] {
        fn into_bytes(self) -> Vec<u8> {
            self.to_vec()
        }
    }

    impl<const N: usize> IntoBytes for &[u8; N] {
        fn into_bytes(self) -> Vec<u8> {
            self.to_vec()
        }
    }

    impl<const N: usize> IntoBytes for &mut [u8; N] {
        fn into_bytes(self) -> Vec<u8> {
            self.to_vec()
        }
    }

    impl IntoBytes for Box<[u8]> {
        fn into_bytes(self) -> Vec<u8> {
            self.into_vec()
        }
    }

    impl IntoBytes for std::borrow::Cow<'_, [u8]> {
        fn into_bytes(self) -> Vec<u8> {
            self.into_owned()
        }
    }

    impl IntoBytes for std::collections::VecDeque<u8> {
        fn into_bytes(self) -> Vec<u8> {
            self.into()
        }
    }

    impl IntoBytes for std::collections::BinaryHeap<u8> {
        fn into_bytes(self) -> Vec<u8> {
            self.into_vec()
        }
    }

    // (`to_vec`, not `From`: `Vec<u8>: From<Bytes>` needs `bytes` 1.2.)
    impl IntoBytes for bytes::Bytes {
        fn into_bytes(self) -> Vec<u8> {
            self.to_vec()
        }
    }

    impl IntoBytes for &bytes::Bytes {
        fn into_bytes(self) -> Vec<u8> {
            self.to_vec()
        }
    }

    impl IntoBytes for bytes::BytesMut {
        fn into_bytes(self) -> Vec<u8> {
            self.to_vec()
        }
    }

    /// What a `json` / `jsonb` parameter takes: a JSON value, and neither
    /// text nor an `Option`. `serde_json::Value` also converts from
    /// `String` / `&str` (a JSON *string*: JSON text would be stored as one,
    /// quoted, not parsed) and from `Option<T>` / `()` (JSON `null`: a
    /// `None` would pass a NOT NULL parameter as `'null'`).
    pub trait IntoJson {
        fn into_json(self) -> serde_json::Value;
    }

    macro_rules! into_json_via_from {
        ($($t:ty),* $(,)?) => {$(
            impl IntoJson for $t {
                fn into_json(self) -> serde_json::Value {
                    serde_json::Value::from(self)
                }
            }
        )*};
    }

    into_json_via_from!(
        serde_json::Value,
        serde_json::Number,
        serde_json::Map<String, serde_json::Value>,
        bool,
        i8,
        i16,
        i32,
        i64,
        isize,
        u8,
        u16,
        u32,
        u64,
        usize,
        f32,
        f64,
    );

    impl IntoJson for &serde_json::Value {
        fn into_json(self) -> serde_json::Value {
            self.clone()
        }
    }

    impl<T: Into<serde_json::Value>> IntoJson for Vec<T> {
        fn into_json(self) -> serde_json::Value {
            serde_json::Value::from(self)
        }
    }

    impl<T: Clone + Into<serde_json::Value>> IntoJson for &[T] {
        fn into_json(self) -> serde_json::Value {
            serde_json::Value::from(self)
        }
    }

    impl<T: Into<serde_json::Value>, const N: usize> IntoJson for [T; N] {
        fn into_json(self) -> serde_json::Value {
            serde_json::Value::from(self)
        }
    }

    /// What a `date` parameter takes: a `NaiveDate`, not the
    /// `NaiveDateTime` it also converts from (dropping the time).
    pub trait IntoDate {
        fn into_date(self) -> chrono::NaiveDate;
    }

    impl IntoDate for chrono::NaiveDate {
        fn into_date(self) -> chrono::NaiveDate {
            self
        }
    }

    /// Collect any `IntoIterator` whose items convert into `T` into a
    /// `Vec<T>`. Used by generated code for `Vec<T>` parameters so callers
    /// can pass `Vec<&str>`, `[&str; N]`, `[T; N]`, etc., in addition to an
    /// exact `Vec<T>`.
    pub fn into_flex_vec<T, I>(iter: I) -> Vec<T>
    where
        I: IntoIterator,
        I::Item: Into<T>,
    {
        iter.into_iter().map(Into::into).collect()
    }

    // -----------------------------------------------------------------------
    // Composite / record (de)serialization
    //
    // PostgreSQL's binary wire format for a `record` value (and, identically,
    // for any named composite type) is *self-describing*: an `i32` field
    // count, then for each field a `u32` type OID, an `i32` byte length
    // (`-1` for SQL NULL), and the field body. Because every field carries
    // its own OID inline, a value can be decoded with no catalog round-trip.
    //
    // The `sql!` macro synthesizes a Rust struct for every composite column
    // and anonymous `ROW(...)` / subquery record it sees, and emits a manual
    // `FromSql` impl that drives [`RecordReader`].
    // -----------------------------------------------------------------------

    /// Boxed error used across the record (de)serialization helpers.
    type BoxError = Box<dyn std::error::Error + Sync + Send>;

    /// Returns `true` when `ty` is a composite / record type — i.e. a value
    /// the synthesized record structs know how to decode. Domains are
    /// unwrapped to their base type.
    ///
    /// Used by the `accepts` method of generated `FromSql` / `ToSql` impls.
    pub fn record_accepts(ty: &Type) -> bool {
        match ty.kind() {
            Kind::Composite(_) => true,
            Kind::Domain(inner) => record_accepts(inner),
            _ => *ty == Type::RECORD,
        }
    }

    /// Streaming reader over the binary wire format of a `record` / composite.
    ///
    /// Generated `FromSql` impls construct one with [`RecordReader::new`],
    /// call [`RecordReader::read_field`] once per struct field, and close with
    /// [`RecordReader::finish`].
    pub struct RecordReader<'a> {
        buf: &'a [u8],
        declared: usize,
        consumed: usize,
    }

    impl<'a> RecordReader<'a> {
        /// Parse the leading `i32` field count. Fails on a truncated buffer.
        pub fn new(mut raw: &'a [u8]) -> Result<Self, BoxError> {
            if raw.remaining() < 4 {
                return Err("record wire format: truncated field count".into());
            }
            let declared = raw.get_i32();
            if declared < 0 {
                return Err("record wire format: negative field count".into());
            }
            Ok(RecordReader {
                buf: raw,
                declared: declared as usize,
                consumed: 0,
            })
        }

        /// Decode the next field as `T`, reconstructing its PG type from the
        /// OID carried inline. A user-defined OID with no built-in mapping
        /// falls back to [`Type::RECORD`] — harmless, since the synthesized
        /// nested structs ignore the passed type and re-read the inline OIDs.
        pub fn read_field<T: FromSql<'a>>(&mut self) -> Result<T, BoxError> {
            self.read_field_inner(None)
        }

        /// Decode the next field as `T`, decoding it as `expected` rather than
        /// the type reconstructed from the inline OID.
        ///
        /// Needed for types whose `FromSql` impl is type-sensitive (notably
        /// `serde_json::Value`, which strips a version byte only for `JSONB`)
        /// when the inline OID is a user type — e.g. a domain over `jsonb` —
        /// that does not resolve back to a built-in.
        pub fn read_field_with<T: FromSql<'a>>(&mut self, expected: &Type) -> Result<T, BoxError> {
            self.read_field_inner(Some(expected))
        }

        fn read_field_inner<T: FromSql<'a>>(
            &mut self,
            expected: Option<&Type>,
        ) -> Result<T, BoxError> {
            if self.consumed >= self.declared {
                return Err(format!(
                    "record wire format: tried to read field {} but only {} present",
                    self.consumed + 1,
                    self.declared,
                )
                .into());
            }
            if self.buf.remaining() < 8 {
                return Err("record wire format: truncated field header".into());
            }
            let oid = self.buf.get_u32();
            let len = self.buf.get_i32();
            let field_ty = match expected {
                Some(ty) => ty.clone(),
                None => Type::from_oid(oid).unwrap_or(Type::RECORD),
            };
            let body = if len < 0 {
                None
            } else {
                let len = len as usize;
                if self.buf.remaining() < len {
                    return Err("record wire format: truncated field body".into());
                }
                let (head, tail) = self.buf.split_at(len);
                self.buf = tail;
                Some(head)
            };
            self.consumed += 1;
            BaseTyped::<T>::from_sql_nullable(&field_ty, body).map(|v| v.0)
        }

        /// Assert the record carried exactly `expected` fields. Generated
        /// code passes its statically known field count.
        pub fn finish(self, expected: usize) -> Result<(), BoxError> {
            if self.declared != expected {
                return Err(format!(
                    "record wire format: expected {expected} fields, got {}",
                    self.declared,
                )
                .into());
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod record_tests {
        use super::*;

        /// Build a record wire payload from `(oid, body)` field tuples;
        /// `body = None` encodes a SQL NULL field.
        fn encode(fields: &[(u32, Option<&[u8]>)]) -> Vec<u8> {
            let mut buf = Vec::new();
            buf.extend_from_slice(&(fields.len() as i32).to_be_bytes());
            for (oid, body) in fields {
                buf.extend_from_slice(&oid.to_be_bytes());
                match body {
                    Some(b) => {
                        buf.extend_from_slice(&(b.len() as i32).to_be_bytes());
                        buf.extend_from_slice(b);
                    }
                    None => buf.extend_from_slice(&(-1i32).to_be_bytes()),
                }
            }
            buf
        }

        #[test]
        fn reads_scalar_fields() {
            // (int4 = 7, text = "hi")
            let wire = encode(&[
                (Type::INT4.oid(), Some(&7i32.to_be_bytes())),
                (Type::TEXT.oid(), Some(b"hi")),
            ]);
            let mut r = RecordReader::new(&wire).unwrap();
            let a: i32 = r.read_field().unwrap();
            let b: String = r.read_field().unwrap();
            r.finish(2).unwrap();
            assert_eq!(a, 7);
            assert_eq!(b, "hi");
        }

        #[test]
        fn reads_null_field_into_option() {
            let wire = encode(&[(Type::INT4.oid(), None)]);
            let mut r = RecordReader::new(&wire).unwrap();
            let v: Option<i32> = r.read_field().unwrap();
            r.finish(1).unwrap();
            assert!(v.is_none());
        }

        #[test]
        fn null_field_into_non_option_errors() {
            let wire = encode(&[(Type::INT4.oid(), None)]);
            let mut r = RecordReader::new(&wire).unwrap();
            assert!(r.read_field::<i32>().is_err());
        }

        #[test]
        fn finish_rejects_field_count_mismatch() {
            let wire = encode(&[(Type::INT4.oid(), Some(&1i32.to_be_bytes()))]);
            let mut r = RecordReader::new(&wire).unwrap();
            let _: i32 = r.read_field().unwrap();
            assert!(r.finish(2).is_err());
        }

        #[test]
        fn reading_past_declared_count_errors() {
            let wire = encode(&[(Type::INT4.oid(), Some(&1i32.to_be_bytes()))]);
            let mut r = RecordReader::new(&wire).unwrap();
            let _: i32 = r.read_field().unwrap();
            assert!(r.read_field::<i32>().is_err());
        }

        #[test]
        fn truncated_count_errors() {
            assert!(RecordReader::new(&[0u8, 0]).is_err());
        }

        #[test]
        fn truncated_body_errors() {
            // declares one int4 field but the body claims 8 bytes, supplies 2
            let mut wire = Vec::new();
            wire.extend_from_slice(&1i32.to_be_bytes());
            wire.extend_from_slice(&Type::INT4.oid().to_be_bytes());
            wire.extend_from_slice(&8i32.to_be_bytes());
            wire.extend_from_slice(&[0u8, 0]);
            let mut r = RecordReader::new(&wire).unwrap();
            assert!(r.read_field::<i32>().is_err());
        }

        #[test]
        fn record_accepts_matches_record_and_composite() {
            assert!(record_accepts(&Type::RECORD));
            assert!(!record_accepts(&Type::INT4));
        }
    }
}
