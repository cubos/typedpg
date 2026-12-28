//! The `unbounded_write` rule: reports an `UPDATE` or `DELETE` without a
//! `WHERE` clause, which writes every row of its table — including one
//! inside a CTE — or with one that is always true (`WHERE 1 = 1`, `id = id`
//! on a column never NULL: what `constant_condition` proves of a condition).
//!
//! A `MERGE` whose `ON` is the literal `true` matches every row of its
//! target with each source row: when its `WHEN MATCHED` clauses surely
//! update or delete each row they get (see [`merge_write`]), it writes every
//! row like an `UPDATE` without `WHERE` (with a single source row — a
//! "settings" MERGE fed by a parameter — silently; with several, PG fails at
//! run time). `WHEN NOT MATCHED [BY SOURCE]` clauses are not read.
//!
//! A table that provably holds at most one row has no "every row" to write
//! by mistake: a settings table keyed by `id boolean PRIMARY KEY CHECK
//! (id)` is written without `WHERE` by design (see
//! [`typedpg_analyzer::relation_holds_at_most_one_row`]). Its writes are not
//! reported. Neither is a write to `ONLY` a partitioned table: its parent
//! has no storage, so the statement writes no row at all.

use typedpg_analyzer::RelationRef;
use typedpg_pg_query::NodeRef;
use typedpg_pg_query::ast::{AConstValue, CmdType, MergeMatchKind, MergeStmt, Node, RangeVar};

use super::constant_condition::{always_true, clause_span};
use super::{location, only_partitioned, relation_end, table_name};
use crate::{Ctx, RawFinding};

pub(super) fn findings(ctx: &Ctx<'_>) -> Vec<RawFinding> {
    let mut out = Vec::new();
    for (node, _) in ctx.tree.nodes() {
        match node {
            NodeRef::UpdateStmt(stmt) => {
                let relation = stmt.relation.as_deref();
                let joined = joined(&stmt.from_clause, " with a match in FROM");
                match stmt.where_clause.as_ref() {
                    None => write_finding(ctx, &UPDATE, relation, joined, &mut out),
                    Some(qual) => where_finding(ctx, &UPDATE, relation, joined, qual, &mut out),
                }
            }
            NodeRef::DeleteStmt(stmt) => {
                let relation = stmt.relation.as_deref();
                let joined = joined(&stmt.using_clause, " with a match in USING");
                match stmt.where_clause.as_ref() {
                    None => write_finding(ctx, &DELETE, relation, joined, &mut out),
                    Some(qual) => where_finding(ctx, &DELETE, relation, joined, qual, &mut out),
                }
            }
            NodeRef::MergeStmt(stmt) => {
                if let Some(write) = merge_write(stmt) {
                    write_finding(ctx, write, stmt.relation.as_deref(), "", &mut out);
                }
            }
            _ => {}
        }
    }
    out
}

/// Which rows a write that joins `tables` reaches: none when one of them is
/// empty.
fn joined(tables: &[Option<Node>], reached: &'static str) -> &'static str {
    if tables.is_empty() { "" } else { reached }
}

/// How a finding names the statement's write.
struct Write {
    keyword: &'static str,
    /// What the statement lacks, or has, that makes it write every row.
    unbounded: &'static str,
    verb: &'static str,
    /// The fix the help suggests.
    bound: &'static str,
}

const UPDATE: Write = Write {
    keyword: "UPDATE",
    unbounded: "without WHERE",
    verb: "changes",
    bound: "add a WHERE clause",
};

const DELETE: Write = Write {
    keyword: "DELETE",
    unbounded: "without WHERE",
    verb: "removes",
    bound: "add a WHERE clause",
};

/// The write of a `MERGE` whose `ON` is the literal `true` and whose
/// `WHEN MATCHED` clauses write every target row: PG runs, for each row,
/// the first clause whose condition holds, so every row is written when
/// the clauses end with an unconditional `UPDATE` or `DELETE` (a clause
/// after an unconditional one is refused) and no conditional clause before
/// it does nothing. `None` for any other `MERGE`.
fn merge_write(merge: &MergeStmt) -> Option<&'static Write> {
    const MERGE_UPDATE: Write = Write {
        keyword: "MERGE",
        unbounded: "ON true",
        verb: "changes",
        bound: "match on a key in ON",
    };
    const MERGE_DELETE: Write = Write {
        verb: "removes",
        ..MERGE_UPDATE
    };
    // A conditional DELETE before an unconditional UPDATE, or the reverse.
    const MERGE_BOTH: Write = Write {
        verb: "changes or removes",
        ..MERGE_UPDATE
    };
    let Some(Node::AConst(on)) = merge.join_condition.as_ref() else {
        return None;
    };
    if on.isnull || !matches!(&on.val, Some(AConstValue::Boolean(b)) if b.boolval) {
        return None;
    }
    let (mut updates, mut deletes) = (false, false);
    for clause in &merge.merge_when_clauses {
        let Some(Node::MergeWhenClause(clause)) = clause else {
            return None;
        };
        if clause.match_kind != MergeMatchKind::MergeWhenMatched {
            continue;
        }
        match clause.command_type {
            CmdType::CmdUpdate => updates = true,
            CmdType::CmdDelete => deletes = true,
            // A row this clause takes is left alone.
            _ => return None,
        }
        if clause.condition.is_none() {
            return Some(match (updates, deletes) {
                (true, true) => &MERGE_BOTH,
                (true, false) => &MERGE_UPDATE,
                _ => &MERGE_DELETE,
            });
        }
    }
    // Every clause has a condition: a row none of them takes is left alone.
    None
}

/// Whether an unbounded write of `relation` is reported: the table may hold
/// more than one row, and the statement reaches them.
pub(super) fn writes_every_row(ctx: &Ctx<'_>, relation: &RangeVar) -> bool {
    // The table as the analyzer resolved the statement's target (a `WITH`
    // query of the same name is no table).
    let singleton = matches!(
        ctx.view.relation_of(relation),
        Some(RelationRef::Relation(oid))
            if typedpg_analyzer::relation_holds_at_most_one_row(ctx.catalog, ctx.view, oid)
    );
    !singleton && !only_partitioned(ctx, relation)
}

/// The finding of `write`, an `UPDATE` or `DELETE` whose `WHERE` is `qual`:
/// one always true bounds nothing.
fn where_finding(
    ctx: &Ctx<'_>,
    write: &Write,
    relation: Option<&RangeVar>,
    joined: &str,
    qual: &Node,
    out: &mut Vec<RawFinding>,
) {
    let Some(relation) = relation else {
        return;
    };
    let Some(reason) = always_true(ctx, qual) else {
        return;
    };
    if !writes_every_row(ctx, relation) {
        return;
    }
    let Some((_, span)) = clause_span(ctx, qual, "WHERE") else {
        return;
    };
    let why = if reason.is_empty() {
        String::new()
    } else {
        format!("{reason}: ")
    };
    out.push(RawFinding {
        span,
        message: format!(
            "{why}{} with an always-true WHERE {} every row of {}{joined}",
            write.keyword,
            write.verb,
            table_name(relation)
        ),
        help: Some(
            "fix the condition; to write every row on purpose, allow it with \
             -- typedpg-lint: allow(unbounded_write)"
                .to_owned(),
        ),
        fix: Vec::new(),
    });
}

fn write_finding(
    ctx: &Ctx<'_>,
    write: &Write,
    relation: Option<&RangeVar>,
    joined: &str,
    out: &mut Vec<RawFinding>,
) {
    let keyword = write.keyword;
    let Some(relation) = relation else {
        return;
    };
    if !writes_every_row(ctx, relation) {
        return;
    }
    let Some(relation_start) = location(relation.location) else {
        return;
    };
    let start = ctx
        .tokens
        .iter()
        .filter(|token| token.end <= relation_start)
        .rfind(|token| ctx.sql[token.start..token.end].eq_ignore_ascii_case(keyword))
        .map_or(relation_start, |token| token.start);
    let end = relation_end(ctx, relation).unwrap_or(relation_start + relation.relname.len());
    let table = table_name(relation);
    out.push(RawFinding {
        span: start..end.max(start + keyword.len()),
        message: format!(
            "{keyword} {} {} every row of {table}{joined}",
            write.unbounded, write.verb
        ),
        help: Some(format!(
            "{}, or allow it with -- typedpg-lint: allow(unbounded_write)",
            write.bound
        )),
        fix: Vec::new(),
    });
}

#[cfg(test)]
mod tests {
    use typedpg_analyzer::PgCatalog;

    use crate::Rule;
    use crate::rules::test_support::lint_rule;

    const RULE: Rule = Rule::UnboundedWrite;

    /// A table its key and a CHECK fix to one row has no "every row" to
    /// write by mistake; one that may hold more is still reported.
    #[test]
    fn a_singleton_table_is_written_without_where() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE fleet_settings (id boolean PRIMARY KEY CHECK (id), max_nodes int);
             CREATE TABLE one (id int PRIMARY KEY CHECK (id = 1), v text);
             CREATE TABLE no_check (id boolean PRIMARY KEY, v text);
             CREATE TABLE nullable (id boolean UNIQUE CHECK (id), v text);
             CREATE TABLE parent (id boolean PRIMARY KEY CHECK (id), v text);
             CREATE TABLE child () INHERITS (parent);
             CREATE TABLE ruled (id boolean PRIMARY KEY CHECK (id), v text);
             CREATE TABLE log (v text);
             CREATE RULE r AS ON UPDATE TO ruled DO ALSO DELETE FROM log;",
        )
        .unwrap();
        for sql in [
            "UPDATE fleet_settings SET max_nodes = 3",
            "DELETE FROM fleet_settings",
            "UPDATE one SET v = 'x'",
            "WITH d AS (DELETE FROM one RETURNING v) SELECT v FROM d",
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
        for (sql, message) in [
            (
                "UPDATE no_check SET v = 'x'",
                "UPDATE without WHERE changes every row of no_check",
            ),
            (
                // A NULL key is a second row.
                "UPDATE nullable SET v = 'x'",
                "UPDATE without WHERE changes every row of nullable",
            ),
            (
                // A child holds rows the parent's key doesn't cover.
                "DELETE FROM parent",
                "DELETE without WHERE removes every row of parent",
            ),
            (
                "UPDATE ruled SET v = 'x'",
                "UPDATE without WHERE changes every row of ruled",
            ),
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(findings[0].message, message, "{sql}");
        }
    }

    /// A WHERE that is always true bounds nothing.
    #[test]
    fn an_always_true_where_is_none() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE users (id bigint PRIMARY KEY, name text, views int NOT NULL CHECK (views >= 0));
             CREATE TABLE settings (id boolean PRIMARY KEY CHECK (id), v text);",
        )
        .unwrap();
        for (sql, span, message) in [
            (
                "UPDATE users SET name = 'x' WHERE 1 = 1",
                "WHERE 1 = 1",
                "UPDATE with an always-true WHERE changes every row of users",
            ),
            (
                "DELETE FROM users WHERE (length('ab') = 2) RETURNING id",
                "WHERE (length('ab') = 2)",
                "DELETE with an always-true WHERE removes every row of users",
            ),
            (
                "DELETE FROM users WHERE id = id",
                "WHERE id = id",
                "`id` is compared with itself and is never NULL here: \
                 DELETE with an always-true WHERE removes every row of users",
            ),
            (
                "UPDATE users SET name = 'x' WHERE true AND views >= 0",
                "WHERE true AND views >= 0",
                "`views` is always at least 0 (CHECK constraint \"users_views_check\"): \
                 UPDATE with an always-true WHERE changes every row of users",
            ),
            (
                "DELETE FROM users USING settings WHERE 1 = 1",
                "WHERE 1 = 1",
                "DELETE with an always-true WHERE removes every row of users with a match in USING",
            ),
            (
                "UPDATE users SET name = 'x' FROM settings WHERE users.id = users.id",
                "WHERE users.id = users.id",
                "`users.id` is compared with itself and is never NULL here: \
                 UPDATE with an always-true WHERE changes every row of users with a match in FROM",
            ),
            (
                "WITH gone AS (DELETE FROM users WHERE true RETURNING id) SELECT count(*) FROM gone",
                "WHERE true",
                "DELETE with an always-true WHERE removes every row of users",
            ),
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(&sql[findings[0].span.clone()], span, "{sql}");
            assert_eq!(findings[0].message, message, "{sql}");
        }
        for sql in [
            "UPDATE users SET name = 'x' WHERE 1 = 2",
            // Not the rows whose name is NULL.
            "DELETE FROM users WHERE name = name",
            "DELETE FROM users WHERE id = $1 AND 1 = 1",
            "DELETE FROM users WHERE $1",
            "UPDATE settings SET v = 'x' WHERE true",
            "-- typedpg-lint: allow(unbounded_write)\nDELETE FROM users WHERE true",
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
    }

    /// A partitioned table is a singleton like its flat equivalent: its
    /// primary key is global and its CHECK holds in every partition. `ONLY`
    /// a partitioned table writes its parent, which has no rows.
    #[test]
    fn partitioned_tables_follow_their_flat_equivalents() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE fleet_settings (id boolean NOT NULL, max_nodes int, PRIMARY KEY (id), CHECK (id)) PARTITION BY LIST (id);
             CREATE TABLE fleet_settings_true PARTITION OF fleet_settings FOR VALUES IN (true);
             CREATE TABLE fleet_settings_false PARTITION OF fleet_settings FOR VALUES IN (false);
             CREATE TABLE flat_settings (id boolean NOT NULL, max_nodes int, PRIMARY KEY (id), CHECK (id));
             CREATE TABLE unchecked (id boolean NOT NULL, v text, PRIMARY KEY (id)) PARTITION BY LIST (id);
             CREATE TABLE unchecked_true PARTITION OF unchecked FOR VALUES IN (true);
             CREATE TABLE not_valid (id boolean NOT NULL, v text, PRIMARY KEY (id)) PARTITION BY LIST (id);
             CREATE TABLE not_valid_true PARTITION OF not_valid FOR VALUES IN (true);
             ALTER TABLE not_valid ADD CONSTRAINT pinned CHECK (id) NOT VALID;
             CREATE TABLE m (id int NOT NULL, v text, PRIMARY KEY (id)) PARTITION BY LIST (id);
             CREATE TABLE m1 PARTITION OF m FOR VALUES IN (1);
             CREATE TABLE m2 PARTITION OF m FOR VALUES IN (2);
             CREATE TABLE m3 PARTITION OF m FOR VALUES IN (3, 4);
             CREATE TABLE h (id int, v text);
             CREATE TABLE h1 () INHERITS (h);",
        )
        .unwrap();
        for sql in [
            "UPDATE fleet_settings SET max_nodes = 3",
            "DELETE FROM fleet_settings",
            "UPDATE flat_settings SET max_nodes = 3",
            "UPDATE ONLY m SET v = 'x'",
            "DELETE FROM ONLY m",
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
        for (sql, message) in [
            (
                "UPDATE unchecked SET v = 'x'",
                "UPDATE without WHERE changes every row of unchecked",
            ),
            (
                // A NOT VALID check doesn't hold of the rows already there.
                "UPDATE not_valid SET v = 'x'",
                "UPDATE without WHERE changes every row of not_valid",
            ),
            (
                "UPDATE m SET v = 'x'",
                "UPDATE without WHERE changes every row of m",
            ),
            (
                "DELETE FROM m",
                "DELETE without WHERE removes every row of m",
            ),
            (
                // A plain inheritance parent has rows of its own.
                "UPDATE ONLY h SET v = 'x'",
                "UPDATE without WHERE changes every row of h",
            ),
            (
                // A leaf partition with more than one possible key.
                "UPDATE ONLY m3 SET v = 'x'",
                "UPDATE without WHERE changes every row of m3",
            ),
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(findings[0].message, message, "{sql}");
        }
    }

    /// A `MERGE` whose `ON` is `true` and whose `WHEN MATCHED` clauses write
    /// every row they get writes every target row, like an `UPDATE` without
    /// `WHERE`; with the same exceptions.
    #[test]
    fn a_merge_on_true_writing_every_matched_row_is_reported() {
        let mut db = PgCatalog::new().unwrap();
        db.apply_sql(
            "CREATE TABLE users (id bigint PRIMARY KEY, name text);
             CREATE TABLE src (id bigint NOT NULL, v text);
             CREATE TABLE flat_settings (id boolean NOT NULL, max_nodes int, PRIMARY KEY (id), CHECK (id));
             CREATE TABLE fleet_settings (id boolean NOT NULL, max_nodes int, PRIMARY KEY (id), CHECK (id)) PARTITION BY LIST (id);
             CREATE TABLE fleet_settings_true PARTITION OF fleet_settings FOR VALUES IN (true);
             CREATE TABLE m (id int NOT NULL, v text, PRIMARY KEY (id)) PARTITION BY LIST (id);
             CREATE TABLE m1 PARTITION OF m FOR VALUES IN (1);",
        )
        .unwrap();
        const HELP: &str =
            "match on a key in ON, or allow it with -- typedpg-lint: allow(unbounded_write)";
        for (sql, message) in [
            (
                "MERGE INTO users USING src ON true WHEN MATCHED THEN UPDATE SET name = src.v",
                "MERGE ON true changes every row of users",
            ),
            (
                "MERGE INTO users USING src ON true WHEN MATCHED THEN DELETE",
                "MERGE ON true removes every row of users",
            ),
            (
                // The rows the conditional clause lets through reach the
                // unconditional one: every row is still written.
                "MERGE INTO users USING src ON true \
                 WHEN MATCHED AND src.v IS NULL THEN DELETE \
                 WHEN MATCHED THEN UPDATE SET name = src.v",
                "MERGE ON true changes or removes every row of users",
            ),
            (
                "MERGE INTO users USING src ON true \
                 WHEN MATCHED AND src.v IS NULL THEN UPDATE SET name = 'none' \
                 WHEN MATCHED THEN UPDATE SET name = src.v",
                "MERGE ON true changes every row of users",
            ),
            (
                // WHEN NOT MATCHED clauses, of either kind, don't count.
                "MERGE INTO users USING src ON TRUE \
                 WHEN MATCHED THEN UPDATE SET name = src.v \
                 WHEN NOT MATCHED THEN INSERT VALUES (src.id, src.v)",
                "MERGE ON true changes every row of users",
            ),
            (
                "MERGE INTO users USING src ON true \
                 WHEN MATCHED THEN DELETE \
                 WHEN NOT MATCHED BY SOURCE THEN DELETE",
                "MERGE ON true removes every row of users",
            ),
            (
                // The "settings" MERGE: one source row, from a parameter.
                "MERGE INTO users USING (SELECT $1::text AS v) s ON true \
                 WHEN MATCHED THEN UPDATE SET name = s.v",
                "MERGE ON true changes every row of users",
            ),
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert_eq!(findings.len(), 1, "{sql}: {findings:?}");
            assert_eq!(&sql[findings[0].span.clone()], "MERGE INTO users", "{sql}");
            assert_eq!(findings[0].message, message, "{sql}");
            assert_eq!(findings[0].help.as_deref(), Some(HELP), "{sql}");
        }
        for sql in [
            "MERGE INTO users USING src ON users.id = src.id WHEN MATCHED THEN UPDATE SET name = src.v",
            // Only the literal true: a condition always true is
            // constant_condition's.
            "MERGE INTO users USING src ON 1 = 1 WHEN MATCHED THEN UPDATE SET name = src.v",
            "MERGE INTO users USING src ON true WHEN MATCHED AND src.v IS NOT NULL THEN UPDATE SET name = src.v",
            "MERGE INTO users USING src ON true WHEN MATCHED THEN DO NOTHING",
            // A conditional DO NOTHING keeps the rows it takes.
            "MERGE INTO users USING src ON true \
             WHEN MATCHED AND src.v IS NULL THEN DO NOTHING \
             WHEN MATCHED THEN UPDATE SET name = src.v",
            "MERGE INTO users USING src ON true WHEN NOT MATCHED THEN INSERT VALUES (src.id, src.v)",
            // Out of scope: what it deletes depends on the source being empty.
            "MERGE INTO users USING src ON true WHEN NOT MATCHED BY SOURCE THEN DELETE",
            "MERGE INTO flat_settings USING src ON true WHEN MATCHED THEN UPDATE SET max_nodes = 3",
            "MERGE INTO fleet_settings USING src ON true WHEN MATCHED THEN UPDATE SET max_nodes = 3",
            "MERGE INTO ONLY m USING src ON true WHEN MATCHED THEN UPDATE SET v = src.v",
            "-- typedpg-lint: allow(unbounded_write)\n\
             MERGE INTO users USING src ON true WHEN MATCHED THEN DELETE",
        ] {
            let findings = lint_rule(&db, sql, RULE);
            assert!(findings.is_empty(), "{sql}: {findings:?}");
        }
        // The UPDATE without WHERE next to them still is.
        let findings = lint_rule(&db, "UPDATE users SET name = 'z'", RULE);
        assert_eq!(findings.len(), 1, "{findings:?}");
    }
}
