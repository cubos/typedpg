//! The query record: what a crate's queries were found to be, written by
//! `typedpg_build`'s build script and read by the `sql!` and `copy_in!`
//! macros.
//!
//! The record is what lets a compiler cache reuse a crate after a migration:
//! the compilation depends on the record's hash ([`HASH_ENV`]) instead of
//! the migrations. So everything in it must stay the same when a migration
//! doesn't change what a query compiles to: no OID the database assigns
//! (they shift with every object created before), no path, no migration, and
//! a fixed order. And everything the macros generate from must be in it, or
//! in the crate's sources: what is left out would change unnoticed.
//!
//! Not a public API.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use typedpg_core::QualifiedName;
use typedpg_core::config::ResolvedConfig;

use crate::{AnalyzedColumn, AnalyzedCopyIn, AnalyzedQuery, PgCatalog, SimplifyOptions, Type};

/// The environment variable the build script gives the crate, holding the
/// hash of its record.
pub const HASH_ENV: &str = "TYPEDPG_QUERY_RECORD";

/// The record's file name in `OUT_DIR`.
pub const FILE_NAME: &str = "typedpg_query_record.json";

/// The inventory's file name, beside `OUT_DIR`: a hash of the migrations'
/// directories and the manifest, which the build script keeps under Forge.
///
/// Forge finds a crate in its store by the files the stored compilation
/// read, without expanding the macros again, so a migration *added* since
/// would go unnoticed by what reads the migrations while the crate compiles:
/// a query that isn't recorded, `embed_migrations!`. Those read the
/// inventory too. It is not in `OUT_DIR`, which is in the key of the whole
/// crate.
pub const INVENTORY_NAME: &str = "typedpg_migrations.inventory";

/// What wrote the record: one written by another version of the analyzer is
/// not read.
const FORMAT: &str = concat!(env!("CARGO_PKG_VERSION"), "/1");

/// A crate's recorded queries.
#[derive(Debug, Serialize, Deserialize)]
pub struct QueryRecord {
    format: String,
    /// Each database with recorded queries; the default one has no name.
    databases: Vec<RecordedDatabase>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RecordedDatabase {
    name: Option<String>,
    config: RecordedConfig,
    queries: Vec<Recorded<RecordedQuery>>,
    copies: Vec<Recorded<CopyTarget>>,
}

/// The configuration the generated code or the analysis depends on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedConfig {
    types: BTreeMap<String, String>,
    roles: Vec<String>,
    simplify: bool,
    simplify_disabled: Vec<String>,
}

impl RecordedConfig {
    pub fn of(config: &ResolvedConfig<'_>) -> Self {
        let simplify = SimplifyOptions::from_config(&config.simplify);
        RecordedConfig {
            types: config
                .types
                .iter()
                .map(|(name, rust)| (name.to_string(), rust.clone()))
                .collect(),
            roles: config.roles().to_vec(),
            simplify: simplify.enabled,
            simplify_disabled: simplify
                .disabled
                .iter()
                .map(|rule| rule.name().to_owned())
                .collect(),
        }
    }
}

/// A statement as the source has it, and what it was found to be.
#[derive(Debug, Serialize, Deserialize)]
struct Recorded<T> {
    text: String,
    /// The roles it was checked as.
    roles: Vec<String>,
    analysis: T,
}

/// A query's analysis, with what the generated code reads from the catalog
/// besides.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedQuery {
    pub query: AnalyzedQuery,
    pub oids: TypeOids,
}

impl RecordedQuery {
    pub fn new(query: AnalyzedQuery, catalog: &PgCatalog) -> Self {
        let oids = TypeOids::of(&query, catalog);
        RecordedQuery { query, oids }
    }
}

/// What the code generated for a `copy_in!` is made from: an
/// [`AnalyzedCopyIn`] without the table's OID.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CopyTarget {
    pub copy_sql: String,
    pub describe_sql: String,
    pub columns: Vec<AnalyzedColumn>,
}

impl From<AnalyzedCopyIn> for CopyTarget {
    fn from(target: AnalyzedCopyIn) -> Self {
        CopyTarget {
            copy_sql: target.copy_sql,
            describe_sql: target.describe_sql,
            columns: target.columns,
        }
    }
}

/// FirstGenbkiObjectId (transam.h): the OIDs below it are the ones the
/// catalog's `.dat` files assign by hand, the same in every database of
/// every installation. Objects from there to FirstNormalObjectId (16384)
/// get theirs while `initdb` runs (genbki, then the views and
/// `information_schema`), so a release may number them differently; user
/// and extension types get theirs from the database's OID counter.
const FIRST_GENBKI_OBJECT_ID: u32 = 10_000;

/// A type's OID, when it is worth knowing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeOid {
    /// The same in every database (below `FirstGenbkiObjectId`).
    Fixed(u32),
    /// The database's own: which one it is depends on what was created
    /// before, so it is never sent nor recorded.
    Assigned,
}

impl TypeOid {
    fn new(oid: crate::PgTypeOid) -> Self {
        if oid.get() < FIRST_GENBKI_OBJECT_ID {
            TypeOid::Fixed(oid.get())
        } else {
            TypeOid::Assigned
        }
    }

    /// The OID, when it is the same in every database.
    pub fn fixed(self) -> Option<u32> {
        match self {
            TypeOid::Fixed(oid) => Some(oid),
            TypeOid::Assigned => None,
        }
    }
}

/// The OIDs of the types a query names, and of their arrays.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeOids(Vec<NamedType>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct NamedType {
    name: QualifiedName,
    oid: TypeOid,
    array: Option<TypeOid>,
}

impl TypeOids {
    /// The types `query`'s parameters and columns are made of.
    pub fn of(query: &AnalyzedQuery, catalog: &PgCatalog) -> Self {
        let mut oids = TypeOids::default();
        let fields = query.spreads.iter().flat_map(|s| &s.fields);
        for ty in (query.params.iter().map(|p| &p.pg_type))
            .chain(fields.map(|f| &f.pg_type))
            .chain(query.columns.iter().map(|c| &c.pg_type))
        {
            oids.collect(ty, catalog);
        }
        oids.0.sort_by(|a, b| a.name.cmp(&b.name));
        oids
    }

    fn collect(&mut self, ty: &Type, catalog: &PgCatalog) {
        match ty {
            Type::Basic { schema, name, .. } | Type::Enum { schema, name, .. } => {
                self.add(schema, name, catalog);
            }
            Type::Domain {
                schema, name, base, ..
            } => {
                self.add(schema, name, catalog);
                self.collect(base, catalog);
            }
            Type::Range {
                schema,
                name,
                subtype,
                ..
            } => {
                self.add(schema, name, catalog);
                self.collect(subtype, catalog);
            }
            Type::Array { element, name, .. } => {
                if let Some(name) = name {
                    self.add(&name.schema, &name.name, catalog);
                }
                self.collect(element, catalog);
            }
            Type::Composite {
                schema,
                name,
                fields,
                ..
            } => {
                self.add(schema, name, catalog);
                for field in fields {
                    self.collect(&field.ty, catalog);
                }
            }
            Type::AnonymousRecord { fields } => {
                // What it is described as.
                self.add("pg_catalog", "record", catalog);
                for field in fields {
                    self.collect(&field.ty, catalog);
                }
            }
        }
    }

    fn add(&mut self, schema: &str, name: &str, catalog: &PgCatalog) {
        if self.get(schema, name).is_some() {
            return;
        }
        if let Some(ty) = catalog.resolve_type_by_name(Some(schema), name) {
            self.0.push(NamedType {
                name: QualifiedName::new(schema, name),
                oid: TypeOid::new(ty.oid),
                array: ty.typarray.map(TypeOid::new),
            });
        }
    }

    fn get(&self, schema: &str, name: &str) -> Option<&NamedType> {
        self.0
            .iter()
            .find(|t| t.name.schema == schema && t.name.name == name)
    }

    /// The OID of the type `schema.name`.
    pub fn named(&self, schema: &str, name: &str) -> Option<TypeOid> {
        self.get(schema, name).map(|t| t.oid)
    }

    /// The OID of the type of the arrays of `schema.name`.
    pub fn array_of(&self, schema: &str, name: &str) -> Option<TypeOid> {
        self.get(schema, name)?.array
    }
}

/// Collects a crate's record.
#[derive(Debug, Default)]
pub struct RecordBuilder {
    databases: BTreeMap<Option<String>, DatabaseBuilder>,
}

#[derive(Debug)]
struct DatabaseBuilder {
    config: RecordedConfig,
    /// By roles and text: in a fixed order, a repeated statement once.
    queries: BTreeMap<(Vec<String>, String), RecordedQuery>,
    copies: BTreeMap<(Vec<String>, String), CopyTarget>,
}

impl RecordBuilder {
    fn database(&mut self, name: Option<&str>, config: &RecordedConfig) -> &mut DatabaseBuilder {
        self.databases
            .entry(name.map(str::to_owned))
            .or_insert_with(|| DatabaseBuilder {
                config: config.clone(),
                queries: BTreeMap::new(),
                copies: BTreeMap::new(),
            })
    }

    pub fn query(
        &mut self,
        database: Option<&str>,
        config: &RecordedConfig,
        roles: Vec<String>,
        text: String,
        query: RecordedQuery,
    ) {
        self.database(database, config)
            .queries
            .insert((roles, text), query);
    }

    pub fn copy_in(
        &mut self,
        database: Option<&str>,
        config: &RecordedConfig,
        roles: Vec<String>,
        text: String,
        target: CopyTarget,
    ) {
        self.database(database, config)
            .copies
            .insert((roles, text), target);
    }

    /// The record's text: the same for the same queries, analyses and
    /// configuration.
    pub fn finish(self) -> String {
        fn list<T>(statements: BTreeMap<(Vec<String>, String), T>) -> Vec<Recorded<T>> {
            statements
                .into_iter()
                .map(|((roles, text), analysis)| Recorded {
                    text,
                    roles,
                    analysis,
                })
                .collect()
        }
        let record = QueryRecord {
            format: FORMAT.to_owned(),
            databases: self
                .databases
                .into_iter()
                .map(|(name, database)| RecordedDatabase {
                    name,
                    config: database.config,
                    queries: list(database.queries),
                    copies: list(database.copies),
                })
                .collect(),
        };
        serde_json::to_string(&record).expect("a record has string keys only")
    }
}

/// A database's recorded statements, by roles and text.
type Statements<T> = HashMap<(Vec<String>, String), T>;

/// A record read back, to look statements up in.
#[derive(Debug)]
pub struct RecordReader(Vec<ReadDatabase>);

#[derive(Debug)]
struct ReadDatabase {
    name: Option<String>,
    config: RecordedConfig,
    queries: Statements<RecordedQuery>,
    copies: Statements<CopyTarget>,
}

impl RecordReader {
    /// Reads a record's text; `None` for one this version didn't write.
    pub fn parse(text: &str) -> Option<Self> {
        fn index<T>(statements: Vec<Recorded<T>>) -> Statements<T> {
            statements
                .into_iter()
                .map(|s| ((s.roles, s.text), s.analysis))
                .collect()
        }
        let record: QueryRecord = serde_json::from_str(text).ok()?;
        (record.format == FORMAT).then(|| {
            RecordReader(
                record
                    .databases
                    .into_iter()
                    .map(|database| ReadDatabase {
                        name: database.name,
                        config: database.config,
                        queries: index(database.queries),
                        copies: index(database.copies),
                    })
                    .collect(),
            )
        })
    }

    /// The database `name`, as configured by `config`: one recorded under
    /// another configuration says nothing about this one.
    fn database(&self, name: Option<&str>, config: &RecordedConfig) -> Option<&ReadDatabase> {
        self.0
            .iter()
            .find(|d| d.name.as_deref() == name && d.config == *config)
    }

    pub fn query(
        &self,
        database: Option<&str>,
        config: &RecordedConfig,
        roles: &[String],
        text: &str,
    ) -> Option<&RecordedQuery> {
        self.database(database, config)?
            .queries
            .get(&(roles.to_vec(), text.to_owned()))
    }

    pub fn copy_in(
        &self,
        database: Option<&str>,
        config: &RecordedConfig,
        roles: &[String],
        text: &str,
    ) -> Option<&CopyTarget> {
        self.database(database, config)?
            .copies
            .get(&(roles.to_vec(), text.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(migrations: &[&str]) -> PgCatalog {
        let mut catalog = PgCatalog::new().unwrap();
        for sql in migrations {
            catalog.apply_sql(sql).unwrap();
        }
        catalog
    }

    fn config() -> RecordedConfig {
        let config: typedpg_core::config::Config =
            "[package]\nname = \"x\"\n".parse().expect("a manifest");
        RecordedConfig::of(&config.resolve(None).unwrap())
    }

    fn record(catalog: &PgCatalog, queries: &[&str], copies: &[&str]) -> String {
        let mut record = RecordBuilder::default();
        for sql in queries {
            let query = RecordedQuery::new(catalog.analyze(sql).unwrap(), catalog);
            record.query(None, &config(), Vec::new(), (*sql).to_owned(), query);
        }
        for target in copies {
            let analyzed = catalog.analyze_copy_in(target).unwrap();
            let text = (*target).to_owned();
            record.copy_in(None, &config(), Vec::new(), text, analyzed.into());
        }
        record.finish()
    }

    const SCHEMA: &str = "CREATE TYPE mood AS ENUM ('ok', 'sad');
         CREATE DOMAIN pos AS int CHECK (VALUE > 0);
         CREATE TYPE pair AS (x int, y mood);
         CREATE TABLE t (
             a int NOT NULL CHECK (a BETWEEN 1 AND 10), n numeric(10,2) CHECK (n < 1.5),
             big int8 CHECK (big > -9000000000000000000), d date CHECK (d >= '2020-01-01'),
             m mood, ms mood[], p pos, ps pos[], pr pair, r int4range, name varchar(5) NOT NULL
         );
         CREATE TABLE u (b int NOT NULL);";

    const QUERIES: &[&str] = &[
        "SELECT * FROM t WHERE a = $a AND m = $m AND r = $r",
        "SELECT a FROM t WHERE a NOT IN (SELECT b FROM u WHERE b > $x)",
        "INSERT INTO t (a, name, m) VALUES $..rows { a, name, m? } RETURNING ROW(a, pr) AS r",
        "SELECT a FROM t WHERE a IN $..ids",
        "SELECT CASE WHEN a > 1 THEN 'x' ELSE 'y' END AS c, t AS whole FROM t",
    ];

    /// Everything of an analysis comes back as it was: what is lost would
    /// make the code generated from the record another.
    #[test]
    fn a_record_reads_back_as_it_was_written() {
        let catalog = catalog(&[SCHEMA]);
        let text = record(&catalog, QUERIES, &["t (a, name, m)"]);
        let read = RecordReader::parse(&text).unwrap();
        for sql in QUERIES {
            let expected = RecordedQuery::new(catalog.analyze(sql).unwrap(), &catalog);
            let found = read.query(None, &config(), &[], sql).unwrap();
            assert_eq!(format!("{found:?}"), format!("{expected:?}"));
        }
        let expected = CopyTarget::from(catalog.analyze_copy_in("t (a, name, m)").unwrap());
        let found = read
            .copy_in(None, &config(), &[], "t (a, name, m)")
            .unwrap();
        assert_eq!(format!("{found:?}"), format!("{expected:?}"));

        assert!(read.query(None, &config(), &[], "SELECT 1").is_none());
        assert!(read.query(Some("x"), &config(), &[], QUERIES[0]).is_none());
        let role = ["app".to_owned()];
        assert!(read.query(None, &config(), &role, QUERIES[0]).is_none());
    }

    /// A migration that shifts every OID the database assigns, but changes
    /// no query, changes no byte.
    #[test]
    fn an_unrelated_migration_leaves_the_record_as_it_was() {
        let before = record(&catalog(&[SCHEMA]), QUERIES, &["t"]);
        let unrelated = "CREATE TABLE coupons (id serial PRIMARY KEY, code text);
                         CREATE TYPE color AS ENUM ('red');";
        assert_eq!(
            before,
            record(&catalog(&[unrelated, SCHEMA]), QUERIES, &["t"])
        );
        assert_eq!(
            before,
            record(&catalog(&[SCHEMA, unrelated]), QUERIES, &["t"])
        );
    }

    #[test]
    fn the_order_the_queries_are_found_in_does_not_matter() {
        let catalog = catalog(&[SCHEMA]);
        let mut reversed = QUERIES.to_vec();
        reversed.reverse();
        reversed.push(QUERIES[0]);
        assert_eq!(
            record(&catalog, QUERIES, &[]),
            record(&catalog, &reversed, &[])
        );
    }

    #[test]
    fn a_record_of_another_version_is_not_read() {
        let text = record(&catalog(&[SCHEMA]), QUERIES, &[]);
        assert!(RecordReader::parse(&text.replace(FORMAT, "0.0.1/1")).is_none());
        assert!(RecordReader::parse("{}").is_none());
    }

    /// The configuration is compared as the macros read it.
    #[test]
    fn a_query_recorded_under_another_configuration_is_not_found() {
        let text = record(&catalog(&[SCHEMA]), QUERIES, &[]);
        let read = RecordReader::parse(&text).unwrap();
        for changed in [
            "types = { mood = \"crate::Mood\" }",
            "simplify = false",
            "simplify = { not_in = false }",
            "database = { roles = [\"app\"] }",
        ] {
            let manifest =
                format!("[package]\nname = \"x\"\n[package.metadata.typedpg]\n{changed}\n");
            let config: typedpg_core::config::Config = manifest.parse().unwrap();
            let config = RecordedConfig::of(&config.resolve(None).unwrap());
            assert!(
                read.query(None, &config, &[], QUERIES[0]).is_none(),
                "{changed}"
            );
        }
    }

    /// The build script analyzes on several threads over one catalog.
    #[test]
    fn a_catalog_is_shared_between_threads() {
        fn shared<T: Send + Sync>() {}
        shared::<PgCatalog>();
    }
}
