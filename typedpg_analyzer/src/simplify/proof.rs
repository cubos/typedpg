//! Proofs the simplification rules share. Each answers only from what PG
//! enforces at every statement — `attnotnull` (validated), the relation
//! kinds that store what they declare — never from what the analyzer's
//! nullability inference trusts (CHECKs, `NOT VALID` or deferrable
//! constraints, foreign keys). Every helper errs on the side of "not
//! proven": a missed simplification is fine, a wrong one is not.

use std::collections::HashSet;

use typedpg_pg_query::NodeRef;
use typedpg_pg_query::ast::{
    AExprKind, BoolExprType, ColumnRef, JoinType, Node, Node as N, SelectStmt,
};

use super::Ctx;
use crate::coerce::{CoercionContext, CoercionPath};
use crate::oid::{PgClassOid, PgCollationOid, PgProcOid, PgTypeOid};
use crate::pg_catalog::{PgCatalog, ProKind, ProVolatile, RelKind, TypType};

/// OIDs below this are PG's own objects (`FirstNormalObjectId`).
const FIRST_NORMAL_OBJECT_ID: u32 = 16384;

/// A column reference resolved to the base-table column it reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedColumn {
    pub rel: PgClassOid,
    pub attnum: i16,
    /// An outer join (or a grouping set) can make the reference NULL even
    /// where the column can't be.
    pub nullable_side: bool,
}

/// A FROM item of a [`FromScope`].
#[derive(Debug, Clone)]
pub(crate) enum Item {
    /// A base table: the name it is referenced by (its alias, or its
    /// name, with the schema it was written with when it has no alias).
    Table {
        schema: Option<String>,
        refname: String,
        rel: PgClassOid,
        nullable: bool,
        /// The names this item exposes, with their attnums: the table's own,
        /// or as an alias column list (`t AS x(a, b)`) renames the first
        /// ones by position.
        columns: Vec<(String, i16)>,
    },
    /// A FROM item that isn't a base table — a CTE reference, a FROM
    /// subquery, a VALUES list, a FROM function — whose columns' types are
    /// known: each column's name, its type (`None` when not proven) and
    /// whether its collation is deterministic. `refname` is the name it can
    /// be qualified by, empty when it has none.
    Value {
        refname: String,
        columns: Vec<(String, Option<PgTypeOid>, bool)>,
    },
    /// Anything else (a subquery, function, CTE or view whose columns aren't
    /// known, a join with an alias): a reference that may be to it resolves
    /// to nothing. `refname` is the
    /// name it can be qualified by; `None` when it isn't known — PG names
    /// an unaliased function after the function (`FROM unnest(…)` is
    /// `unnest`), an unaliased subquery, VALUES or table function after
    /// rules of its own — and then it may bind any qualifier.
    Opaque { refname: Option<String> },
}

impl Item {
    /// The attnum this item exposes as `column`, when it is a base table.
    fn attnum(&self, column: &str) -> Option<i16> {
        match self {
            Item::Table { columns, .. } => columns
                .iter()
                .find(|(name, _)| name == column)
                .map(|(_, attnum)| *attnum),
            Item::Value { .. } | Item::Opaque { .. } => None,
        }
    }

    /// Whether an unqualified `column` may bind to this item.
    fn has_column(&self, column: &str) -> bool {
        match self {
            Item::Table { .. } => self.attnum(column).is_some() || is_system_column(column),
            Item::Value { columns, .. } => columns.iter().any(|(name, _, _)| name == column),
            Item::Opaque { .. } => true,
        }
    }
}

/// The FROM scope of one query level (a SELECT, or an UPDATE/DELETE),
/// with the scopes of the levels it is nested in: what a column reference
/// in its target list, WHERE or HAVING resolves to. (Not its JOIN ... ON
/// clauses, which see fewer items, nor its ORDER BY / GROUP BY, which can
/// name output columns.)
pub(crate) struct FromScope<'a> {
    items: Vec<Item>,
    /// GROUPING SETS / ROLLUP / CUBE: a grouped column can read NULL.
    grouping_sets: bool,
    parent: Option<&'a FromScope<'a>>,
    /// This scope is a query level nested in the level its `parent`
    /// describes, whose visible namespace is `items` rather than a `FROM`
    /// of its own: a `LATERAL` FROM subquery sees the items to its left but
    /// is still nested in the enclosing query level (its aggregates may
    /// belong to that level).
    nested: bool,
}

impl<'a> FromScope<'a> {
    /// The scope a SELECT's target list, WHERE and HAVING see. A set
    /// operation or a VALUES has no FROM of its own: its scope resolves
    /// nothing.
    pub(crate) fn of_select(
        ctx: &Ctx<'_>,
        select: &SelectStmt,
        parent: Option<&'a FromScope<'a>>,
    ) -> FromScope<'a> {
        if select.op != typedpg_pg_query::ast::SetOperation::SetopNone
            || !select.values_lists.is_empty()
        {
            return Self::opaque(parent);
        }
        let ctes = cte_names(ctx);
        let mut items = Vec::new();
        for from in &select.from_clause {
            from_item(ctx, &ctes, from.as_ref(), false, &mut items);
        }
        let grouping_sets = select.group_clause.iter().any(|g| {
            g.as_ref()
                .is_some_and(|g| g.nodes().any(|(n, _)| matches!(n, NodeRef::GroupingSet(_))))
        });
        FromScope {
            items,
            grouping_sets,
            parent,
            nested: false,
        }
    }

    /// The scope of a list of FROM items alone (a join's two sides, for
    /// its ON condition), within `parent`.
    pub(crate) fn of_items(
        ctx: &Ctx<'_>,
        from: &[Option<&Node>],
        parent: Option<&'a FromScope<'a>>,
    ) -> FromScope<'a> {
        let ctes = cte_names(ctx);
        let mut items = Vec::new();
        for f in from {
            from_item(ctx, &ctes, *f, false, &mut items);
        }
        FromScope {
            items,
            grouping_sets: false,
            parent,
            nested: false,
        }
    }

    /// [`Self::of_items`] for the items to the left of a `LATERAL` FROM
    /// item: a query level nested in the levels around the `FROM` clause,
    /// seeing exactly those items (see [`Self::has_parent`]).
    pub(crate) fn of_items_nested(
        ctx: &Ctx<'_>,
        from: &[Option<&Node>],
        parent: Option<&'a FromScope<'a>>,
    ) -> FromScope<'a> {
        FromScope {
            nested: true,
            ..Self::of_items(ctx, from, parent)
        }
    }

    /// A level of `items` alone (a `LATERAL` FROM subquery's items to its
    /// left, built from the relations already known): `parent` around it,
    /// `nested` when it is a query level nested in that parent (see
    /// [`Self::has_parent`]).
    pub(crate) fn level(
        items: Vec<Item>,
        parent: Option<&'a FromScope<'a>>,
        nested: bool,
    ) -> FromScope<'a> {
        FromScope {
            items,
            grouping_sets: false,
            parent,
            nested,
        }
    }

    /// This level's items in place of `of_select`'s: the same `FROM`
    /// clause described with what the cardinality proof knows of its items
    /// (a FROM subquery's or CTE's typed output columns as a value item),
    /// keeping `of_select`'s grouping-sets flag and parent.
    pub(crate) fn with_items(self, items: Vec<Item>) -> FromScope<'a> {
        FromScope { items, ..self }
    }

    /// Whether an unqualified `column` may bind to an item of this level or
    /// of a level around it (an item whose columns aren't known may hold it).
    pub(crate) fn may_bind_column(&self, column: &str) -> bool {
        let mut level = Some(self);
        while let Some(scope) = level {
            if scope.items.iter().any(|item| item.has_column(column)) {
                return true;
            }
            level = scope.parent;
        }
        false
    }

    /// A level with no items (a `FROM` subquery that could not resolve
    /// anything against the levels around it), parented by `parent`.
    pub(crate) fn empty(parent: Option<&'a FromScope<'a>>) -> FromScope<'a> {
        Self::level(Vec::new(), parent, false)
    }

    /// The levels around this one.
    pub(crate) fn parent(&self) -> Option<&'a FromScope<'a>> {
        self.parent
    }

    /// The scope an UPDATE's SET and WHERE, or a DELETE's WHERE, see: the
    /// target relation and the FROM / USING items.
    pub(crate) fn of_dml(
        ctx: &Ctx<'_>,
        relation: Option<&typedpg_pg_query::ast::RangeVar>,
        from: &[Option<Node>],
        parent: Option<&'a FromScope<'a>>,
    ) -> FromScope<'a> {
        let ctes = cte_names(ctx);
        let mut items = Vec::new();
        match relation {
            Some(rv) => range_var(ctx, &ctes, rv, false, &mut items),
            None => items.push(Item::Opaque { refname: None }),
        }
        for f in from {
            from_item(ctx, &ctes, f.as_ref(), false, &mut items);
        }
        FromScope {
            items,
            grouping_sets: false,
            parent,
            nested: false,
        }
    }

    /// A level whose references resolve to nothing: one with a FROM item
    /// no column of can be known, the parents included (a reference may be
    /// to it rather than to them).
    pub(crate) fn opaque(parent: Option<&'a FromScope<'a>>) -> FromScope<'a> {
        FromScope {
            items: vec![Item::Opaque { refname: None }],
            grouping_sets: false,
            parent,
            nested: false,
        }
    }

    /// Whether this scope belongs to a level nested in an outer query
    /// level: `false` for the top level of a statement, a CTE body written
    /// there or a top-level set-operation branch.
    pub(crate) fn has_parent(&self) -> bool {
        self.nested || self.parent.is_some()
    }

    /// Whether `col`, written at this level, may be resolved by one of its
    /// own items rather than a parent level's: `false` only when none of
    /// them can bind it. For moving an expression into this level from the
    /// one around it.
    pub(crate) fn may_bind_here(&self, _ctx: &Ctx<'_>, col: &ColumnRef) -> bool {
        let Some(fields) = col
            .fields
            .iter()
            .map(|f| match f.as_ref() {
                Some(N::String(s)) => Some(s.sval.as_str()),
                _ => None,
            })
            .collect::<Option<Vec<&str>>>()
        else {
            return true;
        };
        let (table, column) = match fields.as_slice() {
            [c] => (None, *c),
            [t, c] => (Some(*t), *c),
            // A schema-qualified reference: compare by table name only.
            [_, t, c] => (Some(*t), *c),
            _ => return true,
        };
        self.items.iter().any(|item| match (item, table) {
            (Item::Opaque { .. }, None) => true,
            (Item::Opaque { refname }, Some(t)) => refname.as_deref().is_none_or(|r| r == t),
            (Item::Table { refname, .. } | Item::Value { refname, .. }, Some(t)) => refname == t,
            (Item::Table { .. } | Item::Value { .. }, None) => item.has_column(column),
        })
    }

    /// The `(schema, refname)` of the table an unqualified `column` binds
    /// to, as [`Self::resolve`] finds it: the schema only when written and
    /// the table has no alias.
    pub(crate) fn binding_item(
        &self,
        _ctx: &Ctx<'_>,
        column: &str,
    ) -> Option<(Option<String>, String)> {
        let mut level = Some(self);
        while let Some(scope) = level {
            let mut found = None;
            for item in &scope.items {
                match item {
                    Item::Opaque { .. } | Item::Value { .. } => return None,
                    Item::Table {
                        schema, refname, ..
                    } => {
                        if item.attnum(column).is_some() || is_system_column(column) {
                            if found.is_some() {
                                return None;
                            }
                            found = Some((schema.clone(), refname.clone()));
                        }
                    }
                }
            }
            if found.is_some() {
                return found;
            }
            level = scope.parent;
        }
        None
    }

    /// The column `col` reads, or `None` when it isn't provably a plain
    /// column of a base table in this scope or a parent one.
    pub(crate) fn resolve(&self, ctx: &Ctx<'_>, col: &ColumnRef) -> Option<ResolvedColumn> {
        let fields: Vec<&str> = col
            .fields
            .iter()
            .map(|f| match f.as_ref() {
                Some(N::String(s)) => Some(s.sval.as_str()),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let (schema, table, column) = match fields.as_slice() {
            [c] => (None, None, *c),
            [t, c] => (None, Some(*t), *c),
            [s, t, c] => (Some(*s), Some(*t), *c),
            _ => return None,
        };
        let mut level = Some(self);
        while let Some(scope) = level {
            let mut found = None;
            for item in &scope.items {
                let matches = match (item, table) {
                    (Item::Opaque { .. }, None) => return None,
                    (Item::Opaque { refname }, Some(t)) => {
                        if refname.as_deref().is_none_or(|r| r == t) {
                            return None;
                        }
                        false
                    }
                    (Item::Value { .. }, None) => return None,
                    (Item::Value { refname, .. }, Some(t)) => {
                        if refname == t {
                            return None;
                        }
                        false
                    }
                    (
                        Item::Table {
                            schema: item_schema,
                            refname,
                            rel,
                            ..
                        },
                        _,
                    ) => {
                        let named = match (schema, table) {
                            (None, None) => true,
                            (None, Some(t)) => refname == t,
                            (Some(s), Some(t)) => {
                                refname == t
                                    && match item_schema {
                                        Some(is) => is == s,
                                        None => ctx.catalog.pg_class.get(rel).is_some_and(|c| {
                                            ctx.catalog.namespace_name(c.relnamespace) == Some(s)
                                        }),
                                    }
                            }
                            (Some(_), None) => false,
                        };
                        named
                            && (table.is_some()
                                || item.attnum(column).is_some()
                                || is_system_column(column))
                    }
                };
                if matches {
                    if found.is_some() {
                        // Ambiguous, or a USING / NATURAL join's merged
                        // column: not one table's.
                        return None;
                    }
                    found = Some(item);
                }
            }
            if let Some(item @ Item::Table { rel, nullable, .. }) = found {
                let attnum = item.attnum(column)?;
                return Some(ResolvedColumn {
                    rel: *rel,
                    attnum,
                    nullable_side: *nullable || scope.grouping_sets,
                });
            }
            if found.is_some() {
                return None;
            }
            level = scope.parent;
        }
        None
    }

    /// The type of the column `col` reads, with whether its collation is
    /// deterministic: a base table's, or one of a [`Item::Value`] item's —
    /// a CTE reference, a FROM subquery, a VALUES list or a FROM function
    /// whose columns are known. Walks the levels like [`Self::resolve`]: the
    /// nearest level a name matches in decides, and an ambiguous match, an
    /// opaque item or a column whose type isn't known makes it give up. A
    /// value item has no system columns and no schema-qualified name.
    pub(crate) fn resolve_value(
        &self,
        ctx: &Ctx<'_>,
        col: &ColumnRef,
    ) -> Option<(PgTypeOid, bool)> {
        let fields: Vec<&str> = col
            .fields
            .iter()
            .map(|f| match f.as_ref() {
                Some(N::String(s)) => Some(s.sval.as_str()),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let (schema, table, column) = match fields.as_slice() {
            [c] => (None, None, *c),
            [t, c] => (None, Some(*t), *c),
            [s, t, c] => (Some(*s), Some(*t), *c),
            _ => return None,
        };
        let mut level = Some(self);
        while let Some(scope) = level {
            let mut found = None;
            for item in &scope.items {
                let matches = match (item, table) {
                    (Item::Opaque { .. }, None) => return None,
                    (Item::Opaque { refname }, Some(t)) => {
                        if refname.as_deref().is_none_or(|r| r == t) {
                            return None;
                        }
                        false
                    }
                    (
                        Item::Table {
                            schema: item_schema,
                            refname,
                            rel,
                            ..
                        },
                        _,
                    ) => {
                        let named = match (schema, table) {
                            (None, None) => true,
                            (None, Some(t)) => refname == t,
                            (Some(s), Some(t)) => {
                                refname == t
                                    && match item_schema {
                                        Some(is) => is == s,
                                        None => ctx.catalog.pg_class.get(rel).is_some_and(|c| {
                                            ctx.catalog.namespace_name(c.relnamespace) == Some(s)
                                        }),
                                    }
                            }
                            (Some(_), None) => false,
                        };
                        named
                            && (table.is_some()
                                || item.attnum(column).is_some()
                                || is_system_column(column))
                    }
                    // A value item never has a schema-qualified name, and
                    // unqualified references bind only to a column it lists.
                    (Item::Value { .. }, None) => item.has_column(column),
                    (Item::Value { refname, .. }, Some(t)) => schema.is_none() && refname == t,
                };
                if matches {
                    if found.is_some() {
                        // Ambiguous: not one item's.
                        return None;
                    }
                    found = Some(item);
                }
            }
            if let Some(item) = found {
                return match item {
                    Item::Table { rel, .. } => {
                        let attnum = item.attnum(column)?;
                        let attr = ctx
                            .catalog
                            .attributes_of(*rel)
                            .iter()
                            .find(|a| a.attnum == attnum)?;
                        Some((
                            attr.atttypid,
                            deterministic_collation(ctx.catalog, attr.attcollation),
                        ))
                    }
                    Item::Value { columns, .. } => {
                        let mut found = columns.iter().filter(|(name, _, _)| name == column);
                        let (_, typ, deterministic) = match (found.next(), found.next()) {
                            (Some(column), None) => column,
                            _ => return None,
                        };
                        Some(((*typ)?, *deterministic))
                    }
                    Item::Opaque { .. } => None,
                };
            }
            level = scope.parent;
        }
        None
    }
}

/// Whether a collation compares equal strings as equal: none (the database
/// default), or one `pg_collation` records as deterministic.
fn deterministic_collation(catalog: &PgCatalog, collation: Option<PgCollationOid>) -> bool {
    collation.is_none_or(|c| {
        catalog
            .pg_collation
            .get(&c)
            .is_some_and(|collation| collation.collisdeterministic)
    })
}

/// PG's system column names, which every table has besides its own.
pub(super) fn is_system_column(name: &str) -> bool {
    matches!(
        name,
        "tableoid" | "ctid" | "xmin" | "xmax" | "cmin" | "cmax" | "oid"
    )
}

/// Every CTE name declared anywhere in the statement: a relation name
/// equal to one may be a reference to it.
fn cte_names(ctx: &Ctx<'_>) -> HashSet<String> {
    ctx.tree
        .nodes()
        .filter_map(|(n, _)| match n {
            NodeRef::CommonTableExpr(c) => Some(c.ctename.clone()),
            _ => None,
        })
        .collect()
}

/// Add the items a FROM entry brings into scope. `nullable`: the entry is
/// on the nullable side of an outer join.
fn from_item(
    ctx: &Ctx<'_>,
    ctes: &HashSet<String>,
    from: Option<&Node>,
    nullable: bool,
    items: &mut Vec<Item>,
) {
    match from {
        Some(N::RangeVar(rv)) => range_var(ctx, ctes, rv, nullable, items),
        Some(N::JoinExpr(j)) => {
            if let Some(alias) = &j.alias {
                // The alias hides the joined tables' names.
                items.push(Item::Opaque {
                    refname: Some(alias.aliasname.clone()),
                });
                return;
            }
            if let Some(alias) = &j.join_using_alias {
                items.push(Item::Opaque {
                    refname: Some(alias.aliasname.clone()),
                });
            }
            let (left_nullable, right_nullable) = match j.jointype {
                JoinType::JoinInner => (false, false),
                JoinType::JoinLeft => (false, true),
                JoinType::JoinRight => (true, false),
                _ => (true, true),
            };
            for (side, side_nullable) in [(&j.larg, left_nullable), (&j.rarg, right_nullable)] {
                // A missing side falls to the opaque arm, as before.
                from_item(ctx, ctes, side.as_ref(), nullable || side_nullable, items);
            }
        }
        Some(N::RangeSubselect(s)) => items.push(Item::Opaque {
            refname: s.alias.as_ref().map(|a| a.aliasname.clone()),
        }),
        Some(N::RangeFunction(f)) => items.push(Item::Opaque {
            refname: f.alias.as_ref().map(|a| a.aliasname.clone()),
        }),
        _ => items.push(Item::Opaque { refname: None }),
    }
}

/// Add a relation reference: a base table whose stored rows hold what
/// its columns declare, or an opaque item.
fn range_var(
    ctx: &Ctx<'_>,
    ctes: &HashSet<String>,
    rv: &typedpg_pg_query::ast::RangeVar,
    nullable: bool,
    items: &mut Vec<Item>,
) {
    let alias = rv.alias.as_ref();
    let refname = alias.map_or_else(|| rv.relname.clone(), |a| a.aliasname.clone());
    let schema = (!rv.schemaname.is_empty()).then(|| rv.schemaname.clone());
    let opaque = || Item::Opaque {
        refname: Some(refname.clone()),
    };
    if schema.is_none() && ctes.contains(&rv.relname) || !rv.catalogname.is_empty() {
        items.push(opaque());
        return;
    }
    let Some(class) = ctx.catalog.resolve_table(schema.as_deref(), &rv.relname) else {
        items.push(opaque());
        return;
    };
    if !stored_tree(ctx.catalog, class.oid) {
        items.push(opaque());
        return;
    }
    let mut attrs: Vec<_> = ctx
        .catalog
        .attributes_of(class.oid)
        .iter()
        .filter(|a| a.attnum > 0)
        .collect();
    attrs.sort_by_key(|a| a.attnum);
    let mut columns: Vec<(String, i16)> = attrs
        .iter()
        .map(|a| (a.attname.clone(), a.attnum))
        .collect();
    if let Some(alias) = alias {
        if alias.colnames.len() > columns.len() {
            items.push(opaque());
            return;
        }
        for (column, rename) in columns.iter_mut().zip(&alias.colnames) {
            let Some(N::String(name)) = rename else {
                items.push(opaque());
                return;
            };
            column.0 = name.sval.clone();
        }
    }
    items.push(Item::Table {
        schema: if alias.is_some() { None } else { schema },
        refname,
        rel: class.oid,
        nullable,
        columns,
    });
}

/// Every relation a scan of `rel` reads: `rel` and its inheritance
/// children and partitions, recursively.
pub(crate) fn inheritance_tree(catalog: &PgCatalog, rel: PgClassOid) -> Vec<PgClassOid> {
    let mut out = Vec::new();
    let mut pending = vec![rel];
    let mut seen = HashSet::new();
    while let Some(r) = pending.pop() {
        if !seen.insert(r) {
            continue;
        }
        out.push(r);
        pending.extend(
            catalog
                .pg_inherits
                .iter()
                .filter(|i| i.inhparent == r)
                .map(|i| i.inhrelid),
        );
    }
    out
}

/// Whether every relation a scan of `rel` reads ([`inheritance_tree`]) is
/// a table or a partitioned table: what PG stores and checks there is what
/// it declares. A foreign table (which can be an inheritance child or a
/// partition) holds whatever its server returns — PG enforces neither its
/// NOT NULLs nor its other constraints — and a view or anything else isn't
/// stored at all.
pub(crate) fn stored_tree(catalog: &PgCatalog, rel: PgClassOid) -> bool {
    inheritance_tree(catalog, rel).into_iter().all(|r| {
        catalog
            .pg_class
            .get(&r)
            .is_some_and(|c| matches!(c.relkind, RelKind::Table | RelKind::Partitioned))
    })
}

/// Whether column `attnum` of `rel` holds no NULL in any row a scan of
/// `rel` returns: a validated NOT NULL on it and on every inheritance
/// child or partition (a `NO INHERIT` one, or a child's own `NOT VALID`
/// one, would let a child hold a NULL).
pub(crate) fn column_not_null(catalog: &PgCatalog, rel: PgClassOid, attnum: i16) -> bool {
    let Some(attr) = catalog
        .attributes_of(rel)
        .iter()
        .find(|a| a.attnum == attnum)
    else {
        return false;
    };
    let name = attr.attname.clone();
    stored_tree(catalog, rel)
        && inheritance_tree(catalog, rel).into_iter().all(|r| {
            catalog.attribute_by_name(r, &name).is_some_and(|a| {
                // A virtual generated column is computed as it is read:
                // its expression, not a stored value.
                a.attgenerated != Some(crate::pg_catalog::AttGenerated::Virtual)
                    && catalog.attr_proven_not_null(a)
            })
        })
}

/// OIDs below this are the ones PG's catalog files assign by hand
/// (`FirstGenbkiObjectId`): the same objects in every installation.
const FIRST_GENBKI_OBJECT_ID: u32 = 10_000;

/// Whether `t` is a built-in type, or a domain over one.
fn builtin_type(catalog: &PgCatalog, t: crate::oid::PgTypeOid) -> bool {
    catalog.unwrap_domain(t).get() < FIRST_GENBKI_OBJECT_ID
}

/// Whether `left = right`, between non-NULL operands of these types, is
/// never NULL: the operator `=` resolves to is a built-in one whose
/// function returns NULL only for a NULL argument, both types are
/// built-in (or domains over built-in ones), and the operator takes
/// exactly those types (domains unwrapped), so PG coerces neither operand
/// first. A user `=` — on a domain or a type of its own, or one the
/// search path finds first — may return NULL for any input, and so may a
/// user cast PG inserts before a built-in one: there `x NOT IN (…)` and
/// `NOT EXISTS (… x = y)` part.
pub(crate) fn builtin_strict_equality(
    catalog: &PgCatalog,
    left: crate::oid::PgTypeOid,
    right: crate::oid::PgTypeOid,
) -> bool {
    builtin_operator_exact(catalog, "=", left, right)
        .is_some_and(|op| op.code.is_some_and(|p| null_only_on_null_proc(catalog, p)))
}

/// The built-in operator `name` resolves to between `left` and `right`
/// (both built-in types or domains over them), when it takes exactly
/// those types once domains are unwrapped: no coercion runs before it.
fn builtin_operator_exact(
    catalog: &PgCatalog,
    name: &str,
    left: crate::oid::PgTypeOid,
    right: crate::oid::PgTypeOid,
) -> Option<crate::lookup::ResolvedOperator> {
    if !builtin_type(catalog, left) || !builtin_type(catalog, right) {
        return None;
    }
    let op = catalog.find_operator(name, Some(left), right)?;
    let declared = catalog.pg_operator.get(&op.oid)?;
    (op.oid.get() < FIRST_GENBKI_OBJECT_ID
        && declared.oprleft == Some(catalog.unwrap_domain(left))
        && declared.oprright == catalog.unwrap_domain(right))
    .then_some(op)
}

/// `unknown`: an untyped literal, which takes the other operand's type.
const UNKNOWN: u32 = 705;

/// `anyenum`: the operand type of the enum comparison operators.
const ANYENUM: u32 = 3500;

/// `interval`.
const INTERVAL: u32 = 1186;

/// `FRAMEOPTION_DEFAULTS` (`RANGE UNBOUNDED PRECEDING TO CURRENT ROW`),
/// the frame the parser gives a window that writes none
/// (`src/include/nodes/parsenodes.h`): no frame expression of its own.
const FRAMEOPTION_DEFAULTS: i32 = 0x422;

/// The comparison operators [`cannot_error`] accepts.
const COMPARISONS: &[&str] = &["=", "<>", "!=", "<", "<=", ">", ">="];

/// Where an expression's collation comes from.
#[derive(Clone, Copy)]
enum OperandCollation {
    /// A column's (`attcollation`), with implicit derivation — also when
    /// a cast or function passes it on (`varchar_col::text`,
    /// `lower(col)`).
    Column(Option<crate::oid::PgCollationOid>),
    /// A constant, parameter, or expression of no collatable input: its
    /// type's (`typcollation`) once coerced, with implicit derivation too.
    OfType,
}

/// What an expression [`cannot_error`] accepts evaluates to: its type,
/// when known (`None`: a parameter of a type the proof doesn't model,
/// which can't be an operand), and where its collation comes from.
#[derive(Clone, Copy)]
struct Typed {
    ty: Option<crate::oid::PgTypeOid>,
    coll: OperandCollation,
}

impl Typed {
    fn of(ty: crate::oid::PgTypeOid) -> Typed {
        Typed {
            ty: Some(ty),
            coll: OperandCollation::OfType,
        }
    }
}

/// `DEFAULT_COLLATION_OID`: the database default, which an implicit
/// collation of the other side overrides without a conflict.
const DEFAULT_COLLATION: u32 = 100;

/// Whether comparing operands of these (coerced) types and collation
/// sources can't hit a collation conflict at run time. Every side's
/// derivation is implicit — a column's, and a constant's or parameter's,
/// which is its type's collation (`name`'s is "C") — so PG merges them
/// without complaint only when they are equal or one is the database
/// default (which the other then overrides). Two columns must agree
/// exactly; a collatable type whose collation can't be read is refused.
fn collations_agree(
    catalog: &PgCatalog,
    left: (crate::oid::PgTypeOid, OperandCollation),
    right: (crate::oid::PgTypeOid, OperandCollation),
) -> bool {
    let collatable = |t: crate::oid::PgTypeOid| catalog.get_type(t).map(|t| t.typcollation);
    let (Some(lcoll), Some(rcoll)) = (collatable(left.0), collatable(right.0)) else {
        return false;
    };
    if lcoll.is_none() && rcoll.is_none() {
        return true;
    }
    let effective =
        |(coll, source): (Option<crate::oid::PgCollationOid>, OperandCollation)| match source {
            OperandCollation::Column(c) => c,
            OperandCollation::OfType => coll,
        };
    match (left.1, right.1) {
        (OperandCollation::Column(a), OperandCollation::Column(b)) => a.is_some() && a == b,
        _ => {
            let (Some(a), Some(b)) = (effective((lcoll, left.1)), effective((rcoll, right.1)))
            else {
                return false;
            };
            a == b || a.get() == DEFAULT_COLLATION || b.get() == DEFAULT_COLLATION
        }
    }
}

/// Whether evaluating `expr` in `scope` can never raise an error, whatever
/// the rows:
///
/// - column references (not virtual generated ones), constants,
///   parameters;
/// - AND / OR / NOT, IS [NOT] NULL, IS [NOT] TRUE / FALSE / UNKNOWN of
///   such;
/// - `= <> < <= > >=`, IS [NOT] DISTINCT FROM, [NOT] BETWEEN and [NOT] IN
///   a list of constants and parameters, through a built-in operator,
///   between operands of one collation;
/// - the casts, implicit (to an operator's or function's argument type)
///   or written, and the functions of [`super::safe_builtins`]: those that
///   return a value for every input, like `int4` to `numeric` or
///   `lower(text)`. A cast with a typmod (`varchar(10)`, `numeric(5,2)`)
///   or to a domain is refused;
/// - `CURRENT_DATE`, `CURRENT_TIMESTAMP`, `LOCALTIMESTAMP` (without a
///   precision), `COALESCE` of such;
/// - a clock reading shifted by a bounded constant: `now() - interval '1
///   day'`, `current_date + 7` ([`super::safe_builtins::MAX_SHIFT_YEARS`]).
///
/// Anything else — arithmetic, a narrowing or parsing cast, another
/// function call, a pattern match — may fail on some row.
pub(crate) fn cannot_error(ctx: &Ctx<'_>, expr: Option<&Node>, scope: &FromScope<'_>) -> bool {
    typed(ctx, expr, scope).is_some()
}

/// [`cannot_error`], with what the expression evaluates to; `None` when
/// it may fail.
fn typed(ctx: &Ctx<'_>, expr: Option<&Node>, scope: &FromScope<'_>) -> Option<Typed> {
    use crate::oid::PgTypeOid;
    use typedpg_pg_query::ast::AConstValue;
    let catalog = ctx.catalog;
    let boolean = Typed::of(crate::pg_catalog::oid::BOOL);
    match expr? {
        N::ColumnRef(c) => {
            let r = scope.resolve(ctx, c)?;
            let attr = catalog
                .attributes_of(r.rel)
                .iter()
                .find(|a| a.attnum == r.attnum)?;
            (attr.attgenerated != Some(crate::pg_catalog::AttGenerated::Virtual)).then_some(Typed {
                ty: Some(attr.atttypid),
                coll: OperandCollation::Column(attr.attcollation),
            })
        }
        N::AConst(c) if c.isnull => Some(Typed::of(PgTypeOid::from_raw(UNKNOWN))),
        N::AConst(c) => Some(Typed::of(match c.val.as_ref()? {
            AConstValue::Integer(_) => crate::pg_catalog::oid::INT4,
            AConstValue::Float(f) => float_literal_type(&f.fval),
            AConstValue::Boolean(_) => crate::pg_catalog::oid::BOOL,
            AConstValue::String(_) => PgTypeOid::from_raw(UNKNOWN),
            // `bit`: its input runs as the query is parsed.
            AConstValue::BitString(_) => PgTypeOid::from_raw(1560),
        })),
        N::ParamRef(p) => {
            let param = ctx
                .analyzed
                .params
                .get(usize::try_from(p.number).ok()?.checked_sub(1)?)?;
            let ty = match &param.pg_type {
                crate::types::Type::Basic { schema, name, .. }
                | crate::types::Type::Domain { schema, name, .. }
                | crate::types::Type::Enum { schema, name, .. } => catalog
                    .resolve_type_by_name(Some(schema), name)
                    .map(|t| t.oid),
                _ => None,
            };
            Some(Typed {
                ty,
                coll: OperandCollation::OfType,
            })
        }
        N::BoolExpr(b) => b
            .args
            .iter()
            .all(|a| typed(ctx, a.as_ref(), scope).is_some())
            .then_some(boolean),
        N::NullTest(t) => typed(ctx, t.arg.as_ref(), scope).map(|_| boolean),
        N::BooleanTest(t) => typed(ctx, t.arg.as_ref(), scope).map(|_| boolean),
        N::AExpr(e) => {
            // `OPERATOR(schema.op)` names one PG's resolution doesn't pick.
            let (None, op) = name_parts(&e.name)? else {
                return None;
            };
            let (l, r) = (&e.lexpr, &e.rexpr);
            if l.is_none() || r.is_none() {
                return None;
            }
            match e.kind {
                AExprKind::AexprOp if COMPARISONS.contains(&op) => {
                    let (lt, rt) = (
                        typed(ctx, l.as_ref(), scope)?,
                        typed(ctx, r.as_ref(), scope)?,
                    );
                    comparison_cannot_error(catalog, op, lt, rt).then_some(boolean)
                }
                AExprKind::AexprOp if op == "+" || op == "-" => {
                    clock_shift(ctx, op, l.as_ref(), r.as_ref(), scope)
                }
                AExprKind::AexprDistinct | AExprKind::AexprNotDistinct if op == "=" => {
                    let (lt, rt) = (
                        typed(ctx, l.as_ref(), scope)?,
                        typed(ctx, r.as_ref(), scope)?,
                    );
                    comparison_cannot_error(catalog, "=", lt, rt).then_some(boolean)
                }
                // PG transforms `a BETWEEN b AND c` into `a >= b AND a <=
                // c`, and NOT BETWEEN into `a < b OR a > c`.
                AExprKind::AexprBetween | AExprKind::AexprNotBetween => {
                    let Some(N::List(bounds)) = r.as_ref() else {
                        return None;
                    };
                    let [lo, hi] = bounds.items.as_slice() else {
                        return None;
                    };
                    let (lower, upper) = if e.kind == AExprKind::AexprBetween {
                        (">=", "<=")
                    } else {
                        ("<", ">")
                    };
                    let x = typed(ctx, l.as_ref(), scope)?;
                    let (lo, hi) = (
                        typed(ctx, lo.as_ref(), scope)?,
                        typed(ctx, hi.as_ref(), scope)?,
                    );
                    (comparison_cannot_error(catalog, lower, x, lo)
                        && comparison_cannot_error(catalog, upper, x, hi))
                    .then_some(boolean)
                }
                AExprKind::AexprIn if op == "=" || op == "<>" => {
                    let Some(N::List(list)) = r.as_ref() else {
                        return None;
                    };
                    in_list_cannot_error(ctx, op, l.as_ref(), &list.items, scope).then_some(boolean)
                }
                _ => None,
            }
        }
        N::TypeCast(t) => {
            let target = plain_type_name(catalog, t.type_name.as_ref()?)?;
            let arg = typed(ctx, t.arg.as_ref(), scope)?;
            let source = arg.ty?;
            if source.get() == UNKNOWN {
                // An untyped literal is read by the type's input function
                // as the query is parsed, in both forms alike.
                return (catalog.get_type(target)?.typtype != TypType::Domain)
                    .then_some(Typed::of(target));
            }
            if target.get() >= FIRST_GENBKI_OBJECT_ID
                || !coerces_safely(catalog, source, target, CoercionContext::Explicit)
            {
                return None;
            }
            Some(Typed {
                ty: Some(target),
                coll: passed_on_collation(catalog, arg, target),
            })
        }
        N::FuncCall(f) => {
            if !f.agg_order.is_empty()
                || f.agg_filter.is_some()
                || f.over.is_some()
                || f.agg_within_group
                || f.agg_star
                || f.agg_distinct
                || f.func_variadic
            {
                return None;
            }
            let (schema, name) = name_parts(&f.funcname)?;
            let args = f
                .args
                .iter()
                .map(|a| {
                    if matches!(a, Some(N::NamedArgExpr(_))) {
                        return None;
                    }
                    let t = typed(ctx, a.as_ref(), scope)?;
                    Some((t, t.ty?))
                })
                .collect::<Option<Vec<_>>>()?;
            let types: Vec<PgTypeOid> = args.iter().map(|(_, t)| *t).collect();
            let resolved = crate::functions::resolve_function(
                catalog,
                schema,
                name,
                &types,
                &crate::functions::CallNotation::default(),
                false,
                None,
            )
            .ok()?;
            if !super::safe_builtins::function(resolved.oid)
                || resolved.arg_types.len() != types.len()
                || !types
                    .iter()
                    .zip(&resolved.arg_types)
                    .all(|(&s, &t)| coerces_safely(catalog, s, t, CoercionContext::Implicit))
                || args.iter().any(|(a, t)| {
                    matches!(a.coll, OperandCollation::Column(None))
                        && catalog
                            .get_type(*t)
                            .is_none_or(|t| t.typcollation.is_some())
                })
            {
                return None;
            }
            // `lower` / `upper` read their argument's collation: a column's
            // (or the type's default), never a conflict of two.
            let coll = match args.first() {
                Some((arg, _)) => passed_on_collation(catalog, *arg, resolved.return_type_oid),
                None => OperandCollation::OfType,
            };
            Some(Typed {
                ty: Some(resolved.return_type_oid),
                coll,
            })
        }
        N::SqlValueFunction(svf) => {
            use typedpg_pg_query::ast::SqlValueFunctionOp as Op;
            // The transaction's start time, as a date, timestamptz or
            // timestamp (`GetSQLCurrentDate`, `GetSQLCurrentTimestamp`,
            // `GetSQLLocalTimestamp`): a real clock reading, far from the
            // ends of every range. Not with a precision, which rounds.
            Some(Typed::of(match svf.op {
                Op::SvfopCurrentDate => crate::pg_catalog::oid::DATE,
                Op::SvfopCurrentTimestamp => crate::pg_catalog::oid::TIMESTAMPTZ,
                Op::SvfopLocaltimestamp => crate::pg_catalog::oid::TIMESTAMP,
                _ => return None,
            }))
        }
        N::CoalesceExpr(c) => {
            let args = c
                .args
                .iter()
                .map(|a| typed(ctx, a.as_ref(), scope))
                .collect::<Option<Vec<_>>>()?;
            let types = args.iter().map(|a| a.ty).collect::<Option<Vec<_>>>()?;
            let common = crate::coerce::select_common_type(&types, catalog).ok()?;
            if !types
                .iter()
                .all(|&t| coerces_safely(catalog, t, common, CoercionContext::Implicit))
            {
                return None;
            }
            // Implicit collations of the arguments merge; require them
            // equal rather than model the default giving way.
            let mut coll = OperandCollation::OfType;
            for a in &args {
                if let OperandCollation::Column(c) = passed_on_collation(catalog, *a, common) {
                    match coll {
                        OperandCollation::Column(prev) if prev != c => return None,
                        _ => coll = OperandCollation::Column(c),
                    }
                }
            }
            Some(Typed {
                ty: Some(common),
                coll,
            })
        }
        _ => None,
    }
}

/// `count([*])` as a call that can't fail, when PG resolves it to the
/// built-in aggregate: it only increments a counter, and a `count(expr)`'s
/// expression (and a FILTER) must itself be error-free. `DISTINCT` is
/// refused: it compares values with the type's equality operator, which a
/// user type may implement so that it raises.
///
/// `OVER ()` is accepted: one window over every row, with no partition,
/// ordering or frame expression to evaluate around the counter. Any other
/// window (`OVER (PARTITION BY …)`, `ORDER BY`, frames or a named window)
/// is refused, as are window functions in general.
fn count_call(
    ctx: &Ctx<'_>,
    f: &typedpg_pg_query::ast::FuncCall,
    scope: &FromScope<'_>,
) -> Option<Typed> {
    if f.agg_distinct || !f.agg_order.is_empty() || f.agg_within_group || f.func_variadic {
        return None;
    }
    if let Some(window) = &f.over
        && (!window.name.is_empty()
            || !window.refname.is_empty()
            || !window.partition_clause.is_empty()
            || !window.order_clause.is_empty()
            || window.frame_options != FRAMEOPTION_DEFAULTS
            || window.start_offset.is_some()
            || window.end_offset.is_some())
    {
        return None;
    }
    let (schema, name) = name_parts(&f.funcname)?;
    if name != "count" {
        return None;
    }
    let pg_catalog = ctx.catalog.pg_catalog_oid()?;
    let procs = ctx.catalog.find_functions(schema, name);
    if procs.is_empty()
        || procs
            .iter()
            .any(|p| p.prokind != ProKind::Aggregate || p.pronamespace != pg_catalog)
    {
        return None;
    }
    if f.agg_star {
        if !f.args.is_empty() {
            return None;
        }
    } else {
        let [arg] = f.args.as_slice() else {
            return None;
        };
        if matches!(arg, Some(N::NamedArgExpr(_))) {
            return None;
        }
        typed(ctx, arg.as_ref(), scope)?;
    }
    if f.agg_filter.is_some() {
        typed(ctx, f.agg_filter.as_ref(), scope)?;
    }
    Some(Typed::of(crate::pg_catalog::oid::INT8))
}

/// The type PG gives a `Float`-tagged literal (`make_const`): an integer
/// too large for the lexer's `int4` that `pg_strtoint64_safe` reads (its
/// prefixes and underscores included) is `int4` or `int8`, anything else
/// `numeric`.
fn float_literal_type(text: &str) -> crate::oid::PgTypeOid {
    use crate::pg_catalog::oid;
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let lower = digits.to_ascii_lowercase();
    let (radix, body) = match lower.get(..2) {
        Some("0x") => (16, &lower[2..]),
        Some("0o") => (8, &lower[2..]),
        Some("0b") => (2, &lower[2..]),
        _ => (10, lower.as_str()),
    };
    let body = body.replace('_', "");
    let value = i128::from_str_radix(&body, radix)
        .ok()
        .map(|v| if negative { -v } else { v });
    match value {
        Some(v) if i32::try_from(v).is_ok() => oid::INT4,
        Some(v) if i64::try_from(v).is_ok() => oid::INT8,
        _ => oid::NUMERIC,
    }
}

/// The type a cast's target names, when it is a plain one: no typmod
/// (a length or precision coercion may fail, or round), no array bounds,
/// no `%TYPE` or `SETOF`.
fn plain_type_name(
    catalog: &PgCatalog,
    tn: &typedpg_pg_query::ast::TypeName,
) -> Option<crate::oid::PgTypeOid> {
    if !tn.typmods.is_empty() || !tn.array_bounds.is_empty() || tn.setof || tn.pct_type {
        return None;
    }
    let (schema, name) = name_parts(&tn.names)?;
    catalog.resolve_type_by_name(schema, name).map(|t| t.oid)
}

/// The collation an expression of `arg` converted to `result` carries:
/// PG's `assign_collations` gives a collatable result the merged
/// collation of its collatable inputs, else the result type's own.
fn passed_on_collation(
    catalog: &PgCatalog,
    arg: Typed,
    result: crate::oid::PgTypeOid,
) -> OperandCollation {
    let collatable = |t: crate::oid::PgTypeOid| {
        catalog
            .get_type(t)
            .is_some_and(|t| t.typcollation.is_some())
    };
    match (arg.coll, arg.ty) {
        (OperandCollation::Column(c), Some(t)) if collatable(t) && collatable(result) => {
            OperandCollation::Column(c)
        }
        _ => OperandCollation::OfType,
    }
}

/// Whether coercing a value of `source` to `target` (an operator's or
/// function's argument type, a common type, or a written cast's target)
/// can't fail: no coercion, a domain's value read as its base type, a
/// binary-coercible relabel, a cast function of
/// [`super::safe_builtins::CAST_FUNCTIONS`], or an I/O conversion to
/// `text` from [`super::safe_builtins::IO_TO_TEXT`]. An untyped literal
/// is read by the target's input function as the query is parsed, the
/// same in both forms. A coercion to a domain (its CHECKs run) is refused.
fn coerces_safely(
    catalog: &PgCatalog,
    source: crate::oid::PgTypeOid,
    target: crate::oid::PgTypeOid,
    context: CoercionContext,
) -> bool {
    if source == target {
        return true;
    }
    if catalog
        .get_type(target)
        .is_none_or(|t| t.typtype == TypType::Domain)
    {
        return false;
    }
    if source.get() == UNKNOWN {
        return true;
    }
    let source = catalog.unwrap_domain(source);
    if source == target {
        return true;
    }
    if target.get() == ANYENUM {
        return catalog
            .get_type(source)
            .is_some_and(|t| t.typtype == TypType::Enum);
    }
    match crate::coerce::coercion_pathway(target, source, context, catalog) {
        Some(CoercionPath::Relabel) => true,
        Some(CoercionPath::Func) => catalog
            .cast_by_pair
            .get(&(source, target))
            .and_then(|c| catalog.pg_cast.get(c))
            .and_then(|c| c.castfunc)
            .is_some_and(super::safe_builtins::cast_function),
        Some(CoercionPath::CoerceViaIo) => {
            target == crate::pg_catalog::oid::TEXT
                && super::safe_builtins::IO_TO_TEXT.contains(&source)
        }
        Some(CoercionPath::ArrayCoerce) | None => false,
    }
}

/// Whether `left op right` (each already proved error-free) can't fail:
/// the operator PG resolves is a built-in one, both operands coerce to its
/// argument types safely ([`coerces_safely`]) — an enum to `anyenum`
/// too — and their collations can't conflict. Two untyped literals are
/// refused (PG resolves them as `text`, which isn't worth modelling). An
/// operator over a pseudo-type other than `anyenum` is refused: `record`'s
/// (`record_eq`, `record_cmp`) fails on a composite whose field type has no
/// comparison (`point`) or on two composites of different shapes, and
/// `anyarray`'s and `anyrange`'s compare elements the same way.
fn comparison_cannot_error(catalog: &PgCatalog, op: &str, left: Typed, right: Typed) -> bool {
    let (Some(lt), Some(rt)) = (left.ty, right.ty) else {
        return false;
    };
    if lt.get() == UNKNOWN && rt.get() == UNKNOWN {
        return false;
    }
    let Some(resolved) = catalog.find_operator(op, Some(lt), rt) else {
        return false;
    };
    let Some(declared) = catalog.pg_operator.get(&resolved.oid) else {
        return false;
    };
    let Some(oprleft) = declared.oprleft else {
        return false;
    };
    let polymorphic = |t: crate::oid::PgTypeOid| {
        t.get() != ANYENUM
            && catalog
                .get_type(t)
                .is_none_or(|t| t.typtype == TypType::Pseudo)
    };
    if resolved.oid.get() >= FIRST_GENBKI_OBJECT_ID
        || polymorphic(oprleft)
        || polymorphic(declared.oprright)
        || resolved
            .code
            .is_none_or(|p| p.get() >= FIRST_GENBKI_OBJECT_ID)
        || !coerces_safely(catalog, lt, oprleft, CoercionContext::Implicit)
        || !coerces_safely(catalog, rt, declared.oprright, CoercionContext::Implicit)
    {
        return false;
    }
    // An untyped literal takes the operator's argument type; its input
    // function runs as the query is parsed, for both forms alike.
    let as_coerced = |t: crate::oid::PgTypeOid, declared: crate::oid::PgTypeOid| {
        if t.get() == UNKNOWN {
            if declared.get() == ANYENUM {
                // The other side's enum.
                if lt.get() == UNKNOWN { rt } else { lt }
            } else {
                declared
            }
        } else {
            t
        }
    };
    collations_agree(
        catalog,
        (as_coerced(lt, oprleft), left.coll),
        (as_coerced(rt, declared.oprright), right.coll),
    )
}

/// Whether `x IN (a, b, …)` (`op` `=`) or `x NOT IN (a, b, …)` (`<>`) can't
/// fail, for a list of constants and parameters (written casts of them
/// included). PG's `transformAExprIn` turns two or more such items into
/// `x op ANY (ARRAY[…])` over their common type with `x`, each item coerced
/// to it, and compares a single one, or any list without a common array
/// type, item by item: each comparison, and each coercion, must be one
/// [`comparison_cannot_error`] and [`coerces_safely`] accept.
fn in_list_cannot_error(
    ctx: &Ctx<'_>,
    op: &str,
    x: Option<&Node>,
    items: &[Option<Node>],
    scope: &FromScope<'_>,
) -> bool {
    let catalog = ctx.catalog;
    let Some(x) = typed(ctx, x, scope) else {
        return false;
    };
    // An item with a column of this level is compared on its own; keep to
    // the items that never are.
    let constant = |n: Option<&Node>| {
        n.is_some_and(|n| {
            n.nodes()
                .all(|(n, _)| !matches!(n, NodeRef::ColumnRef(_) | NodeRef::SubLink(_)))
        })
    };
    if items.is_empty() || !items.iter().all(|n| constant(n.as_ref())) {
        return false;
    }
    let Some(typed_items) = items
        .iter()
        .map(|i| typed(ctx, i.as_ref(), scope))
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let pairwise = || {
        typed_items
            .iter()
            .all(|&i| comparison_cannot_error(catalog, op, x, i))
    };
    if typed_items.len() == 1 {
        return pairwise();
    }
    let Some(types) = std::iter::once(x.ty)
        .chain(typed_items.iter().map(|i| i.ty))
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let scalar = crate::coerce::select_common_type(&types, catalog)
        .ok()
        .filter(|&s| {
            crate::coerce::verify_common_type_from_oids(s, &types, catalog)
                && s != crate::pg_catalog::oid::RECORD
                && catalog.array_type_of(s).is_some()
        });
    match scalar {
        Some(scalar) => {
            typed_items.iter().all(|i| {
                i.ty.is_some_and(|t| coerces_safely(catalog, t, scalar, CoercionContext::Implicit))
            }) && comparison_cannot_error(catalog, op, x, Typed::of(scalar))
        }
        None => pairwise(),
    }
}

/// `clock op shift`, `op` `+` or `-`, when it can't fail: `clock` reads the
/// clock (`now()`, `transaction_timestamp()`, `statement_timestamp()`,
/// `CURRENT_TIMESTAMP`, `LOCALTIMESTAMP`, `CURRENT_DATE`), `shift` is a
/// finite `interval` literal (or, for a date, an integer literal) no field
/// of which exceeds [`super::safe_builtins::MAX_SHIFT_YEARS`], and the
/// operator PG resolves is one of
/// [`super::safe_builtins::CLOCK_SHIFT_OPERATORS`]. Those fail only when
/// the result leaves the type's range, which a clock reading moved by a
/// few thousand years can't. A parameter or column shift is unbounded, and
/// refused.
fn clock_shift(
    ctx: &Ctx<'_>,
    op: &str,
    clock: Option<&Node>,
    shift: Option<&Node>,
    scope: &FromScope<'_>,
) -> Option<Typed> {
    use typedpg_pg_query::ast::AConstValue;
    let catalog = ctx.catalog;
    let reads_clock = match clock? {
        N::FuncCall(f) => {
            let (schema, name) = name_parts(&f.funcname)?;
            f.args.is_empty()
                && crate::functions::resolve_function(
                    catalog,
                    schema,
                    name,
                    &[],
                    &crate::functions::CallNotation::default(),
                    false,
                    None,
                )
                .is_ok_and(|r| super::safe_builtins::CLOCK_FUNCTIONS.contains(&r.oid.get()))
        }
        N::SqlValueFunction(_) => true,
        _ => false,
    };
    // `typed` checks the clock call itself (a FuncCall's flags, a
    // SQLValueFunction without precision).
    let clock_type = typed(ctx, clock, scope)?.ty?;
    if !reads_clock {
        return None;
    }
    let years = super::safe_builtins::MAX_SHIFT_YEARS;
    let shift_type = match shift? {
        N::TypeCast(t) => {
            let target = plain_type_name(catalog, t.type_name.as_ref()?)?;
            let Some(N::AConst(c)) = t.arg.as_ref() else {
                return None;
            };
            let Some(AConstValue::String(s)) = c.val.as_ref() else {
                return None;
            };
            let (months, days, time) = {
                let session = crate::eval::Session::of(catalog);
                let interval = crate::pg_catalog::oid::INTERVAL;
                let (_, value) = crate::eval::input(&session, interval, None, &s.sval).value()?;
                crate::eval::interval(&value)?
            };
            let in_bounds = i64::from(months).abs() <= years * 12
                && i64::from(days).abs() <= years * 366
                && time.unsigned_abs() <= (years * 366 * 86_400 * 1_000_000).unsigned_abs();
            (target.get() == INTERVAL && in_bounds).then_some(target)?
        }
        N::AConst(c) => match c.val.as_ref()? {
            AConstValue::Integer(i) if i64::from(i.ival).abs() <= years * 366 => {
                crate::pg_catalog::oid::INT4
            }
            _ => return None,
        },
        _ => return None,
    };
    let resolved = catalog.find_operator(op, Some(clock_type), shift_type)?;
    let declared = catalog.pg_operator.get(&resolved.oid)?;
    (super::safe_builtins::clock_shift_operator(resolved.oid)
        && declared.oprleft == Some(clock_type)
        && declared.oprright == shift_type)
        .then_some(Typed::of(resolved.result_type_oid))
}
/// Whether running `select` (a subquery, in `scope`'s level: [`FromScope::of_select`]
/// of it) more or fewer times, or over rows it didn't reach before, can
/// never raise an error: its FROM only reads stored tables (joined with ON
/// conditions [`cannot_error`] accepts, or `USING` equalities no cast or
/// user operator runs, in a single FROM item), and every expression of it
/// — target list (`*` included), WHERE, GROUP BY, HAVING, DISTINCT ON,
/// ORDER BY — is one [`cannot_error`] accepts; LIMIT / OFFSET are
/// non-negative integer constants. No WITH, window or set operation.
pub(crate) fn error_free_select(ctx: &Ctx<'_>, select: &SelectStmt, scope: &FromScope<'_>) -> bool {
    error_free_select_with(ctx, select, scope, cannot_error)
}

/// [`error_free_select`] with `count(...)` accepted as an aggregate that
/// can't fail. The lint rules use it for a `LIMIT` / `DISTINCT` fix, and the
/// `distinct` and `union_all` simplifications withhold their rewrite on the
/// same proof: a `count` only increments a counter (an `OVER ()` adds no
/// window expression around it), so it can't raise and change the errors a
/// query reports.
pub(crate) fn error_free_select_allow_count(
    ctx: &Ctx<'_>,
    select: &SelectStmt,
    scope: &FromScope<'_>,
) -> bool {
    error_free_select_with(ctx, select, scope, cannot_error_or_count)
}

fn error_free_select_with(
    ctx: &Ctx<'_>,
    select: &SelectStmt,
    scope: &FromScope<'_>,
    check: fn(&Ctx<'_>, Option<&Node>, &FromScope<'_>) -> bool,
) -> bool {
    use typedpg_pg_query::ast::AConstValue;
    if select.op != typedpg_pg_query::ast::SetOperation::SetopNone
        || select.with_clause.is_some()
        || !select.window_clause.is_empty()
        || !select.values_lists.is_empty()
        || !select.locking_clause.is_empty()
    {
        return false;
    }
    let ctes = cte_names(ctx);
    let mut quals = Vec::new();
    if !select
        .from_clause
        .iter()
        .all(|f| reads_stored_tables(ctx, &ctes, f.as_ref(), &mut quals))
        || (!quals.is_empty() && select.from_clause.len() != 1)
    {
        return false;
    }
    let ok = |n: Option<&Node>| check(ctx, n, scope);
    let limit_ok = |n: Option<&Node>| match n {
        None => true,
        Some(N::AConst(c)) => {
            c.isnull || matches!(&c.val, Some(AConstValue::Integer(i)) if i.ival >= 0)
        }
        _ => false,
    };
    // An ON condition sees its own join's items and the levels around the
    // subquery's, not the subquery's other FROM items.
    quals.into_iter().all(|(q, join)| {
        let sides: Vec<Option<&Node>> = [&join.larg, &join.rarg]
            .into_iter()
            .flatten()
            .map(Some)
            .collect();
        check(ctx, q, &FromScope::of_items(ctx, &sides, scope.parent))
    }) && select.target_list.iter().all(|t| match t.as_ref() {
        Some(N::ResTarget(r)) => {
            r.indirection.is_empty()
                && r.val.is_some()
                && target_cannot_error(ctx, r.val.as_ref(), scope, check)
        }
        _ => false,
    }) && (select.where_clause.is_none() || ok(select.where_clause.as_ref()))
        && select.group_clause.iter().all(|n| ok(n.as_ref()))
        && (select.having_clause.is_none() || ok(select.having_clause.as_ref()))
        && select
            .distinct_clause
            .iter()
            .all(|d| d.is_none() || ok(d.as_ref()))
        && select.sort_clause.iter().all(|s| match s.as_ref() {
            Some(N::SortBy(by)) => {
                by.use_op.is_empty() && by.node.is_some() && ok(by.node.as_ref())
            }
            _ => false,
        })
        && limit_ok(select.limit_count.as_ref())
        && limit_ok(select.limit_offset.as_ref())
}

/// Whether a target-list value can't raise: a `*` or `q.*` expands to
/// plain columns of the level's base tables (see [`star_cannot_error`]);
/// anything else is `check`ed.
fn target_cannot_error(
    ctx: &Ctx<'_>,
    value: Option<&Node>,
    scope: &FromScope<'_>,
    check: fn(&Ctx<'_>, Option<&Node>, &FromScope<'_>) -> bool,
) -> bool {
    match value {
        Some(N::ColumnRef(column)) => match star_fields(column) {
            Some(qualifier) => star_cannot_error(ctx, scope, qualifier),
            None => check(ctx, value, scope),
        },
        _ => check(ctx, value, scope),
    }
}

/// The qualifier of a `*` or `q.*` column reference (`Some(None)` for a
/// bare `*`), or `None` when it isn't one.
fn star_fields(column: &ColumnRef) -> Option<Option<&str>> {
    let mut names = Vec::new();
    for (i, field) in column.fields.iter().enumerate() {
        match field.as_ref() {
            Some(N::String(s)) => names.push(s.sval.as_str()),
            Some(N::AStar(_)) if i + 1 == column.fields.len() => {
                return match names.as_slice() {
                    [] => Some(None),
                    [qualifier] => Some(Some(*qualifier)),
                    // `a.b.*` names no relation of this level.
                    _ => None,
                };
            }
            _ => return None,
        }
    }
    None
}

/// Whether every column a `*` or `q.*` expands to can be read without
/// raising: each is a plain column of a base table, never a virtual
/// generated one (whose value is computed as it is read). A star over an
/// item this can't see into gives up.
fn star_cannot_error(ctx: &Ctx<'_>, scope: &FromScope<'_>, qualifier: Option<&str>) -> bool {
    let mut matched = false;
    for item in &scope.items {
        match item {
            Item::Table {
                refname,
                rel,
                columns,
                ..
            } => {
                if qualifier.is_some_and(|q| q != refname) {
                    continue;
                }
                matched = true;
                if !columns
                    .iter()
                    .all(|(_, attnum)| column_cannot_error(ctx, *rel, *attnum))
                {
                    return false;
                }
            }
            Item::Opaque { refname } => {
                if qualifier.is_none_or(|q| refname.as_deref().is_none_or(|r| r == q)) {
                    return false;
                }
            }
            Item::Value { refname, .. } => {
                // A value item's columns are a subquery's, CTE's, VALUES
                // row's or function's outputs: reading one may evaluate an
                // expression that can raise.
                if qualifier.is_none_or(|q| refname == q) {
                    return false;
                }
            }
        }
    }
    matched
}

/// Whether `attnum` of `rel` is a stored column: a virtual generated one is
/// computed as it is read, so its expression can raise.
fn column_cannot_error(ctx: &Ctx<'_>, rel: PgClassOid, attnum: i16) -> bool {
    ctx.catalog
        .attributes_of(rel)
        .iter()
        .find(|a| a.attnum == attnum)
        .is_some_and(|a| a.attgenerated != Some(crate::pg_catalog::AttGenerated::Virtual))
}

/// [`cannot_error`], also accepting a whole `count(...)` call.
fn cannot_error_or_count(ctx: &Ctx<'_>, expr: Option<&Node>, scope: &FromScope<'_>) -> bool {
    match expr {
        Some(N::FuncCall(call)) if count_call(ctx, call, scope).is_some() => true,
        _ => cannot_error(ctx, expr, scope),
    }
}

/// Whether a FROM item reads stored tables only (no function, subquery,
/// CTE or view), collecting its ON conditions. A `USING` join is accepted
/// only when its implicit equality can't raise
/// ([`using_join_cannot_error`]).
fn reads_stored_tables<'n>(
    ctx: &Ctx<'_>,
    ctes: &HashSet<String>,
    from: Option<&'n Node>,
    quals: &mut Vec<(Option<&'n Node>, &'n typedpg_pg_query::ast::JoinExpr)>,
) -> bool {
    match from {
        Some(N::RangeVar(rv)) => {
            let schema = (!rv.schemaname.is_empty()).then_some(rv.schemaname.as_str());
            !(schema.is_none() && ctes.contains(&rv.relname))
                && ctx
                    .catalog
                    .resolve_table(schema, &rv.relname)
                    .is_some_and(|c| stored_tree(ctx.catalog, c.oid))
        }
        Some(N::JoinExpr(j)) => {
            if j.is_natural
                || (!j.using_clause.is_empty() && !using_join_cannot_error(ctx, ctes, j))
            {
                return false;
            }
            if j.quals.is_some() {
                quals.push((j.quals.as_ref(), j));
            }
            [&j.larg, &j.rarg]
                .into_iter()
                .all(|side| side.is_some() && reads_stored_tables(ctx, ctes, side.as_ref(), quals))
        }
        _ => false,
    }
}

/// Whether the equality a `USING (name)` join builds between its two plain
/// table references can't raise: both sides expose every name, and the `=`
/// PG resolves between their types is a built-in exact one — no cast and no
/// user operator runs. A side that isn't a plain table reference (or whose
/// alias column list can't be read) gives up.
fn using_join_cannot_error(
    ctx: &Ctx<'_>,
    ctes: &HashSet<String>,
    join: &typedpg_pg_query::ast::JoinExpr,
) -> bool {
    if join.using_clause.is_empty() {
        return false;
    }
    let mut names = Vec::new();
    for name in &join.using_clause {
        let Some(N::String(name)) = name.as_ref() else {
            return false;
        };
        names.push(name.sval.as_str());
    }
    let column_type = |side: Option<&Node>, name: &str| -> Option<crate::oid::PgTypeOid> {
        let Some(N::RangeVar(rv)) = side else {
            return None;
        };
        let schema = (!rv.schemaname.is_empty()).then_some(rv.schemaname.as_str());
        if !rv.catalogname.is_empty() || (schema.is_none() && ctes.contains(&rv.relname)) {
            return None;
        }
        let class = ctx.catalog.resolve_table(schema, &rv.relname)?;
        if !stored_tree(ctx.catalog, class.oid) {
            return None;
        }
        let mut attrs: Vec<_> = ctx
            .catalog
            .attributes_of(class.oid)
            .iter()
            .filter(|a| a.attnum > 0)
            .collect();
        attrs.sort_by_key(|a| a.attnum);
        let renames = rv.alias.as_ref().map_or(&[][..], |a| &a.colnames[..]);
        if renames.len() > attrs.len() {
            return None;
        }
        let mut found = None;
        for (i, attr) in attrs.iter().enumerate() {
            let exposed = match renames.get(i) {
                Some(rename) => match rename.as_ref() {
                    Some(N::String(name)) => name.sval.as_str(),
                    _ => return None,
                },
                None => attr.attname.as_str(),
            };
            if exposed == name {
                found = Some(attr.atttypid);
            }
        }
        found
    };
    names.iter().all(|name| {
        let (Some(left), Some(right)) = (
            column_type(join.larg.as_ref(), name),
            column_type(join.rarg.as_ref(), name),
        ) else {
            return false;
        };
        builtin_strict_equality(ctx.catalog, left, right)
            && builtin_strict_equality(ctx.catalog, right, left)
    })
}

/// `col` with the qualifier PG resolved it by: the alias (or name, with
/// its schema when written) of the table it reads, so that, moved into
/// another level, it can't be captured by a name that level adds. `None`
/// when [`FromScope::resolve`] can't place it.
pub(crate) fn qualified_column(
    ctx: &Ctx<'_>,
    col: &ColumnRef,
    scope: &FromScope<'_>,
) -> Option<ColumnRef> {
    scope.resolve(ctx, col)?;
    let fields: Vec<&str> = col
        .fields
        .iter()
        .map(|f| match f.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    if fields.len() > 1 {
        return Some(col.clone());
    }
    let string = |s: &str| {
        Some(N::String(typedpg_pg_query::NodeBox::new(
            typedpg_pg_query::ast::String { sval: s.to_owned() },
        )))
    };
    let (schema, refname) = scope.binding_item(ctx, fields[0])?;
    let mut out: Vec<Option<Node>> = schema.iter().map(|s| string(s)).collect();
    out.push(string(&refname));
    out.push(string(fields[0]));
    Some(ColumnRef {
        fields: out,
        location: col.location,
    })
}

/// Whether the SQL as written uses a name starting with `prefix` (case
/// insensitively): any identifier or string of its parse tree, decoded
/// (`U&"\005F…"` is `_…`), and its raw text.
pub(crate) fn written_names_use(ctx: &Ctx<'_>, prefix: &str) -> bool {
    let sql = &ctx.analyzed.sql;
    if sql.to_ascii_lowercase().contains(prefix) {
        return true;
    }
    let Ok(parsed) = typedpg_pg_query::parse(sql) else {
        return true;
    };
    let hit = |s: &str| s.to_ascii_lowercase().starts_with(prefix);
    let alias_hit = |a: Option<&typedpg_pg_query::ast::Alias>| {
        a.as_ref().is_some_and(|a| {
            hit(&a.aliasname)
                || a.colnames
                    .iter()
                    .any(|c| matches!(c, Some(N::String(s)) if hit(&s.sval)))
        })
    };
    parsed.tree.nodes().any(|(n, _)| match n {
        NodeRef::String(s) => hit(&s.sval),
        NodeRef::RangeVar(r) => {
            hit(&r.relname) || hit(&r.schemaname) || alias_hit(r.alias.as_deref())
        }
        NodeRef::RangeSubselect(r) => alias_hit(r.alias.as_deref()),
        NodeRef::RangeFunction(r) => alias_hit(r.alias.as_deref()),
        NodeRef::JoinExpr(j) => {
            alias_hit(j.alias.as_deref()) || alias_hit(j.join_using_alias.as_deref())
        }
        NodeRef::ResTarget(r) => hit(&r.name),
        NodeRef::CommonTableExpr(c) => hit(&c.ctename),
        _ => false,
    })
}

/// The collation of column `attnum` of `rel` (`None`: not collatable),
/// `Err` when the column doesn't exist.
pub(crate) fn column_collation(
    catalog: &PgCatalog,
    rel: PgClassOid,
    attnum: i16,
) -> Result<Option<crate::oid::PgCollationOid>, ()> {
    catalog
        .attributes_of(rel)
        .iter()
        .find(|a| a.attnum == attnum)
        .map(|a| a.attcollation)
        .ok_or(())
}

/// The type of column `attnum` of `rel`.
pub(crate) fn column_type(
    catalog: &PgCatalog,
    rel: PgClassOid,
    attnum: i16,
) -> Option<crate::oid::PgTypeOid> {
    catalog
        .attributes_of(rel)
        .iter()
        .find(|a| a.attnum == attnum)
        .map(|a| a.atttypid)
}

/// `sql[range]`, to embed in other SQL: with a newline after it when it
/// ends in a `--` comment (or cut inside one), which would otherwise
/// swallow whatever is written after it.
pub(crate) fn embed_source(sql: &str, range: std::ops::Range<usize>) -> String {
    let text = &sql[range];
    let ends_in_line_comment = match typedpg_pg_query::scan(text) {
        Ok(scanned) => scanned.tokens.last().is_some_and(|t| {
            t.token == typedpg_pg_query::ast::Token::SqlComment
                || usize::try_from(t.end).is_ok_and(|end| text[end..].contains("--"))
        }),
        // Unscannable (cut inside a string or comment): be safe.
        Err(_) => true,
    };
    if ends_in_line_comment {
        format!("{text}\n")
    } else {
        text.to_owned()
    }
}

/// Whether `expr`, evaluated in `scope`, can never be NULL by what PG
/// enforces: a column of a base table with a validated NOT NULL (on its
/// inheritance children too) that no outer join or grouping set makes
/// nullable; a non-NULL constant (cast from a string literal, too); an
/// AND / OR / NOT of such; or a built-in operator or function every
/// overload of which returns NULL only for a NULL argument, over such.
pub(crate) fn strictly_not_null(ctx: &Ctx<'_>, expr: Option<&Node>, scope: &FromScope<'_>) -> bool {
    match expr {
        Some(N::ColumnRef(c)) => scope
            .resolve(ctx, c)
            .is_some_and(|r| !r.nullable_side && column_not_null(ctx.catalog, r.rel, r.attnum)),
        Some(N::AConst(c)) => !c.isnull && c.val.is_some(),
        Some(N::TypeCast(t)) => matches!(
            t.arg.as_ref(),
            Some(N::AConst(c)) if !c.isnull
                && matches!(c.val, Some(typedpg_pg_query::ast::AConstValue::String(_)))
        ),
        Some(N::BoolExpr(b)) => {
            matches!(
                b.boolop,
                BoolExprType::AndExpr | BoolExprType::OrExpr | BoolExprType::NotExpr
            ) && b
                .args
                .iter()
                .all(|a| strictly_not_null(ctx, a.as_ref(), scope))
        }
        Some(N::AExpr(e)) => {
            e.kind == AExprKind::AexprOp
                && null_only_on_null_operator(ctx.catalog, &e.name, e.lexpr.is_some())
                && [&e.lexpr, &e.rexpr]
                    .into_iter()
                    .filter(|a| a.is_some())
                    .all(|a| strictly_not_null(ctx, a.as_ref(), scope))
        }
        Some(N::FuncCall(f)) => {
            f.agg_order.is_empty()
                && f.agg_filter.is_none()
                && f.over.is_none()
                && !f.agg_within_group
                && !f.agg_star
                && !f.agg_distinct
                && !f.func_variadic
                && null_only_on_null_function(ctx.catalog, &f.funcname)
                && f.args.iter().all(|a| {
                    !matches!(a, Some(N::NamedArgExpr(_)))
                        && strictly_not_null(ctx, a.as_ref(), scope)
                })
        }
        _ => false,
    }
}

/// The `[schema, name]` / `[name]` strings of a qualified name.
fn name_parts(name: &[Option<Node>]) -> Option<(Option<&str>, &str)> {
    let parts: Vec<&str> = name
        .iter()
        .map(|n| match n.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    match parts.as_slice() {
        [name] => Some((None, *name)),
        [schema, name] => Some((Some(*schema), *name)),
        _ => None,
    }
}

/// Whether the built-in routine `proc` is a plain function returning NULL
/// only when an argument is NULL.
fn null_only_on_null_proc(catalog: &PgCatalog, proc: PgProcOid) -> bool {
    catalog.pg_proc.get(&proc).is_some_and(|p| {
        p.oid.get() < FIRST_NORMAL_OBJECT_ID
            && p.prokind == ProKind::Function
            && p.proisstrict
            && !p.proretset
            && !crate::builtin_nullability::NULLABLE_STRICT
                .contains(&crate::functions::proc_signature(p, catalog).as_str())
    })
}

/// Whether every operator named `name` of the arity (prefix or binary)
/// is a built-in one returning NULL only for a NULL operand — whichever
/// one the expression resolved to. Operators of every schema count, not
/// just the search path's.
fn null_only_on_null_operator(catalog: &PgCatalog, name: &[Option<Node>], binary: bool) -> bool {
    let Some((_, op)) = name_parts(name) else {
        return false;
    };
    let mut any = false;
    for o in catalog.pg_operator.values() {
        if o.oprname != op || o.oprleft.is_some() != binary {
            continue;
        }
        any = true;
        if o.oid.get() >= FIRST_NORMAL_OBJECT_ID
            || !o
                .oprcode
                .is_some_and(|p| null_only_on_null_proc(catalog, p))
        {
            return false;
        }
    }
    any
}

/// [`null_only_on_null_operator`] for a function call: every function of
/// that name on the search path (or in the schema it names).
fn null_only_on_null_function(catalog: &PgCatalog, name: &[Option<Node>]) -> bool {
    let Some((schema, func)) = name_parts(name) else {
        return false;
    };
    let candidates = catalog.find_functions(schema, func);
    !candidates.is_empty()
        && candidates
            .iter()
            .all(|p| null_only_on_null_proc(catalog, p.oid))
}

/// Whether the schema has a volatile function PG may call where the
/// parse tree shows no call: a cast function (an implicit or assignment
/// cast runs unwritten, `WHERE v = 1` over a type with one), a type's
/// support function (its input or output function runs on an I/O
/// conversion), or one a domain's CHECK calls (it runs on every coercion
/// to the domain). Built-in ones never are; when the schema adds one,
/// every expression is taken to be volatile.
fn hidden_volatile_calls(catalog: &PgCatalog) -> bool {
    const PG_TYPE: u32 = 1247;
    const PG_PROC: u32 = 1255;
    const PG_CONSTRAINT: u32 = 2606;
    let volatile = |p: PgProcOid| {
        catalog
            .pg_proc
            .get(&p)
            .is_none_or(|p| p.provolatile == ProVolatile::Volatile)
    };
    catalog
        .pg_cast
        .values()
        .any(|c| c.castfunc.is_some_and(volatile))
        || catalog.iter_pg_depend().any(|d| {
            matches!(d.classid.get(), PG_TYPE | PG_CONSTRAINT)
                && d.refclassid.get() == PG_PROC
                && volatile(PgProcOid::from_raw(d.refobjid.get()))
        })
}

/// Whether a semi- or anti-join rewrite of the site at `site_location`
/// (the rewritten expression's own node: a NOT IN's `NOT`) can't make
/// something at its level run on rows the site used to filter out first.
///
/// A sublink qual is applied where the planner puts it — on a scan, below
/// a join whose ON (or a pulled-up derived table's, view's or LATERAL
/// item's qual, or a FROM function's argument) runs after it — and the
/// written order wins cost ties. As a join, the site moves above all of
/// those, and anything that can fail there now sees every row (`JOIN u ON
/// t.id = u.k AND 10 / (u.z * t.a) > 1` dividing by zero on the row the
/// NOT IN vetoed). The same holds for any level the site's query is pulled
/// up into. So the site qualifies in two places only, of the top-level
/// statement (the outermost SELECT, not a set operation, or the top-level
/// UPDATE / DELETE), and not inside any sublink or subquery there:
///
/// - the WHERE of a SELECT without any locking clause (`FOR UPDATE`, `FOR
///   NO KEY UPDATE`, `FOR SHARE`, `FOR KEY SHARE`, at any level), when
///   every FROM item of the level is a stored table or a join of them (no
///   subquery, function, LATERAL, VALUES, CTE, view, USING / NATURAL
///   join), every JOIN ON condition passes [`cannot_error`] in its own
///   join's scope, and [`siblings_cannot_error`] holds for the WHERE;
/// - its target list (a SELECT's, locking or not, or an UPDATE's SET
///   values): evaluated only on the rows every qual let through, so
///   nothing is reordered around it, whatever the FROM. A correlated NOT
///   EXISTS there still gains an index probe over an unhashed NOT IN's
///   rescans.
///
/// Never an UPDATE's, DELETE's (or MERGE's) WHERE, nor a locking SELECT's:
/// in READ COMMITTED a row a concurrent transaction updated is rechecked
/// by EvalPlanQual, which re-evaluates a SubPlan qual on the new version
/// but re-joins the row with the anti-join's inner side as fetched — it
/// doesn't exclude it. With `t(id, v)` = (1, 0), (5, 0), `bn(id)` = (2),
/// and a concurrent `UPDATE t SET id = 2 WHERE id = 1` committing while
/// `UPDATE t SET v = 7 WHERE id NOT IN (SELECT id FROM bn) RETURNING id`
/// waits, the written statement updates 5 only; `… WHERE NOT EXISTS
/// (SELECT 1 FROM bn WHERE t.id = bn.id)` updates 5 and 2 (PG 18.6).
/// A target-list or SET-value site is a SubPlan in both forms, evaluated
/// per row: the same experiment gives the same rows and values for both.
///
/// Anywhere else — HAVING (where a NOT EXISTS isn't pulled up anyway), a
/// nested query, a CTE — it doesn't.
pub(crate) fn rewrite_site_is_safe(ctx: &Ctx<'_>, site_location: i32) -> bool {
    site_position(ctx, site_location).is_some()
}

/// [`rewrite_site_is_safe`], for the WHERE only: a target-list or SET-value
/// site doesn't qualify. For a rewrite that is only a gain as a join — a
/// NOT EXISTS in a target list stays a correlated SubPlan, scanning the
/// subquery per row where NOT IN hashed it once.
pub(crate) fn where_site_is_safe(ctx: &Ctx<'_>, site_location: i32) -> bool {
    site_position(ctx, site_location) == Some(SitePosition::Where)
}

/// Where [`rewrite_site_is_safe`] accepted a site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SitePosition {
    Where,
    Values,
}

fn site_position(ctx: &Ctx<'_>, site_location: i32) -> Option<SitePosition> {
    fn reaches(node: NodeRef<'_>, at: i32) -> bool {
        if node.location() == Some(at) {
            return true;
        }
        if matches!(node, NodeRef::SubLink(_) | NodeRef::SelectStmt(_)) {
            return false;
        }
        node.children().into_iter().any(|c| reaches(c, at))
    }
    let reaches_in = |n: Option<&Node>| n.is_some_and(|n| reaches(n.to_ref(), site_location));
    let top = ctx.tree.stmts.first().and_then(|s| s.stmt.as_ref())?;
    let ctes = cte_names(ctx);
    // The WHERE of a level whose FROM is `from`.
    let where_safe = |from: &[Option<Node>], where_clause: Option<&Node>, scope: &FromScope<'_>| {
        let mut quals = Vec::new();
        from.iter()
            .all(|f| reads_stored_tables(ctx, &ctes, f.as_ref(), &mut quals))
            && quals.into_iter().all(|(q, join)| {
                let sides: Vec<Option<&Node>> = [&join.larg, &join.rarg]
                    .into_iter()
                    .flatten()
                    .map(Some)
                    .collect();
                cannot_error(ctx, q, &FromScope::of_items(ctx, &sides, None))
            })
            && siblings_cannot_error(ctx, where_clause, site_location, scope)
    };
    // Any row locking: EvalPlanQual rechecks a locked row it re-fetched.
    let locks = ctx
        .tree
        .nodes()
        .any(|(n, _)| matches!(n, NodeRef::LockingClause(_)));
    match top {
        N::SelectStmt(s) => {
            if s.op != typedpg_pg_query::ast::SetOperation::SetopNone {
                return None;
            }
            if s.target_list.iter().any(|n| reaches_in(n.as_ref())) {
                return Some(SitePosition::Values);
            }
            match &s.where_clause {
                w @ Some(_) if !locks && reaches_in(w.as_ref()) => {
                    let scope = FromScope::of_select(ctx, s, None);
                    where_safe(&s.from_clause, w.as_ref(), &scope).then_some(SitePosition::Where)
                }
                _ => None,
            }
        }
        // SET values are evaluated per row to update; the WHERE is
        // rechecked by EvalPlanQual.
        N::UpdateStmt(u) => u
            .target_list
            .iter()
            .any(|n| reaches_in(n.as_ref()))
            .then_some(SitePosition::Values),
        _ => None,
    }
}

/// Whether everything evaluated next to a rewrite site can't fail: every
/// expression of the site's `clause` (the WHERE, JOIN ON or HAVING it sits
/// in) other than the site itself — the other conjuncts, and the OR / NOT
/// arms around the site — passes [`cannot_error`] in `scope` (the clause's
/// level) and runs only built-in code. `site_location` is the location of
/// the rewritten expression's own node (a NOT IN's `NOT`).
///
/// Cost order can't be relied on to run those siblings after the site.
/// A hashed SubPlan costs one `cpu_operator_cost` per tuple, the same as a
/// built-in function of procost 1 (most of them, `int4div` and `int4in`
/// included), and `order_qual_clauses` sorts the qual list stably by
/// per-tuple cost: on such a tie the written order wins, and a site
/// written first vetoes the row before `10 / a > 1` divides by zero. As a
/// semi- or anti-join the site leaves the qual list, and the sibling runs
/// on every row. An OR evaluates its arms as written, so an arm after the
/// site was guarded by it too. So the siblings must be unable to fail at
/// all, not merely cheap: `created_at > now() - interval '1 day'` is
/// fine next to a site, `10 / a > 1` or `s::int > 0` is not.
///
/// A schema with a user cast function or a user function in a domain
/// CHECK (calls the parse tree doesn't show) refuses every sibling; so does
/// an operator name some extension shares with a built-in one.
///
/// `false` when the site isn't found in `clause`, or is nested in
/// anything but AND / OR / NOT.
pub(crate) fn siblings_cannot_error(
    ctx: &Ctx<'_>,
    clause: Option<&Node>,
    site_location: i32,
    scope: &FromScope<'_>,
) -> bool {
    let holds_site = |n: Option<&Node>| {
        n.is_some_and(|n| n.nodes().any(|(n, _)| n.location() == Some(site_location)))
    };
    if !holds_site(clause) {
        return false;
    }
    let hidden = hidden_user_calls(ctx.catalog);
    fn check(
        ctx: &Ctx<'_>,
        node: Option<&Node>,
        site_location: i32,
        scope: &FromScope<'_>,
        hidden: bool,
        holds_site: &dyn Fn(Option<&Node>) -> bool,
    ) -> bool {
        if node
            .as_ref()
            .is_some_and(|n| n.to_ref().location() == Some(site_location))
        {
            return true;
        }
        if holds_site(node) {
            return match node {
                Some(N::BoolExpr(b)) => b
                    .args
                    .iter()
                    .all(|a| check(ctx, a.as_ref(), site_location, scope, hidden, holds_site)),
                _ => false,
            };
        }
        !hidden && cheap(ctx, node) && cannot_error(ctx, node, scope)
    }
    check(ctx, clause, site_location, scope, hidden, &holds_site)
}

/// Whether evaluating `node` runs only built-in code and no sublink: see
/// [`siblings_cannot_error`]. Every same-named candidate counts, being unable to
/// tell which one PG resolves.
fn cheap(ctx: &Ctx<'_>, node: Option<&Node>) -> bool {
    let catalog = ctx.catalog;
    let builtin = |oid: u32| oid < FIRST_GENBKI_OBJECT_ID;
    let operator_builtin = |name: &str| {
        catalog
            .pg_operator
            .values()
            .filter(|o| o.oprname == name)
            .all(|o| builtin(o.oid.get()) && o.oprcode.is_none_or(|p| builtin(p.get())))
    };
    let Some(root) = node else {
        return true;
    };
    root.nodes().all(|(n, _)| match n {
        NodeRef::SubLink(_) => false,
        NodeRef::FuncCall(f) => name_parts(&f.funcname).is_some_and(|(schema, name)| {
            let candidates = catalog.find_functions(schema, name);
            !candidates.is_empty() && candidates.iter().all(|p| builtin(p.oid.get()))
        }),
        NodeRef::AExpr(e) => match e.kind {
            AExprKind::AexprBetween
            | AExprKind::AexprNotBetween
            | AExprKind::AexprBetweenSym
            | AExprKind::AexprNotBetweenSym => {
                [">=", "<=", "<", ">"].into_iter().all(operator_builtin)
            }
            _ => name_parts(&e.name).is_some_and(|(_, op)| operator_builtin(op)),
        },
        NodeRef::TypeCast(t) => t
            .type_name
            .as_ref()
            .and_then(|tn| {
                let (schema, name) = name_parts(&tn.names)?;
                catalog.resolve_type_by_name(schema, name)
            })
            .is_some_and(|target| builtin(target.oid.get())),
        _ => true,
    })
}

/// Whether the schema has a user function PG may call where the parse
/// tree shows none: a cast function, or a function a domain's CHECK calls.
fn hidden_user_calls(catalog: &PgCatalog) -> bool {
    const PG_PROC: u32 = 1255;
    const PG_CONSTRAINT: u32 = 2606;
    let user = |p: PgProcOid| p.get() >= FIRST_GENBKI_OBJECT_ID;
    catalog
        .pg_cast
        .values()
        .any(|c| c.castfunc.is_some_and(user))
        || catalog.iter_pg_depend().any(|d| {
            d.classid.get() == PG_CONSTRAINT
                && d.refclassid.get() == PG_PROC
                && user(PgProcOid::from_raw(d.refobjid.get()))
        })
}

/// Whether `node` may call a volatile function or read something
/// nondeterministic: a function or operator any same-named overload of
/// which is VOLATILE (unknown ones included), a cast to a type that isn't
/// built-in or through a volatile cast function, a view (its body is not
/// looked into) or foreign table, TABLESAMPLE, a locking clause. Errs
/// towards `true`.
pub(crate) fn has_volatile(ctx: &Ctx<'_>, node: Option<&Node>) -> bool {
    has_volatile_in(ctx, node.map(Node::to_ref))
}

/// [`has_volatile`] of a tree given as a [`NodeRef`].
pub(crate) fn has_volatile_in(ctx: &Ctx<'_>, node: Option<NodeRef<'_>>) -> bool {
    let catalog = ctx.catalog;
    let ctes = cte_names(ctx);
    let volatile_proc = |p: PgProcOid| {
        catalog
            .pg_proc
            .get(&p)
            .is_none_or(|p| p.provolatile == ProVolatile::Volatile)
    };
    let volatile_operator = |name: &str| {
        catalog
            .pg_operator
            .values()
            .any(|o| o.oprname == name && o.oprcode.is_none_or(volatile_proc))
    };
    if hidden_volatile_calls(catalog) {
        return true;
    }
    let Some(root) = node else {
        return false;
    };
    let volatile = |n: NodeRef<'_>| match n {
        NodeRef::FuncCall(f) => match name_parts(&f.funcname) {
            Some((schema, name)) => {
                let candidates = catalog.find_functions(schema, name);
                candidates.is_empty()
                    || candidates
                        .iter()
                        .any(|p| p.provolatile == ProVolatile::Volatile)
            }
            None => true,
        },
        NodeRef::AExpr(e) => {
            let names: Vec<&str> = match e.kind {
                AExprKind::AexprBetween
                | AExprKind::AexprNotBetween
                | AExprKind::AexprBetweenSym
                | AExprKind::AexprNotBetweenSym => vec![">=", "<=", "<", ">"],
                _ => match name_parts(&e.name) {
                    Some((_, op)) => vec![op],
                    None => return true,
                },
            };
            names.into_iter().any(volatile_operator)
        }
        NodeRef::SubLink(s) => match name_parts(&s.oper_name) {
            Some((_, op)) => volatile_operator(op),
            None => !s.oper_name.is_empty() || volatile_operator("="),
        },
        NodeRef::TypeCast(t) => {
            let Some(target) = t.type_name.as_ref().and_then(|tn| {
                let (schema, name) = name_parts(&tn.names)?;
                catalog.resolve_type_by_name(schema, name)
            }) else {
                return true;
            };
            target.oid.get() >= FIRST_NORMAL_OBJECT_ID
                || catalog
                    .pg_cast
                    .values()
                    .any(|c| c.casttarget == target.oid && c.castfunc.is_some_and(volatile_proc))
        }
        NodeRef::RangeVar(rv) => {
            if rv.schemaname.is_empty() && ctes.contains(&rv.relname) {
                return false;
            }
            let schema = (!rv.schemaname.is_empty()).then_some(rv.schemaname.as_str());
            catalog.resolve_table(schema, &rv.relname).is_none_or(|c| {
                c.relkind != RelKind::MaterializedView && !stored_tree(catalog, c.oid)
            })
        }
        NodeRef::RangeTableSample(_) | NodeRef::LockingClause(_) => true,
        _ => false,
    };
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if volatile(n) {
            return true;
        }
        stack.extend(n.children());
    }
    false
}
