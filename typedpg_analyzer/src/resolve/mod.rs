//! Top-level query analysis: lex the SQL template, parse it, walk the AST,
//! and produce an [`AnalyzedQuery`] combining lexer positions with inferred
//! types.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use typedpg_pg_query::ast::{self, CmdType, JoinType, SetOperation};

use crate::error::AnalyzeError;
use crate::expr::{self, Ctx, TypeGoal};
use crate::functions;
use crate::grouping;
use crate::nullability::{self, NullabilityContext};
use crate::oid::PgTypeOid;
use crate::param::LexOutput;
use crate::param_collector::ParamCollector;
use crate::pg_catalog::{AttIdentity, ConType, PgCatalog, TypCategory, TypType, oid};
use crate::qualified_name::QualifiedName;
use crate::scope::{Scope, ScopeColumn};
use crate::types::Type;

/// Internal parameter representation produced by [`analyze_static`] before
/// being fused with lexer-side info (name, sql offsets) into [`AnalyzedParam`].
#[derive(Clone)]
pub(crate) struct ParamInfo {
    pub pg_type: Type,
    pub nullable: bool,
}

// ──────────────────────────────────────────────────────────────────────────────
// Public API
// ──────────────────────────────────────────────────────────────────────────────

/// A single output column of an analyzed query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzedColumn {
    pub name: String,
    pub pg_type: Type,
    pub nullable: bool,
    /// What every non-NULL value of the column is.
    pub refinement: crate::refine::Refinement,
    /// Of an array column, what every non-NULL element is (at any depth).
    pub elem_refinement: crate::refine::Refinement,
}

/// A named query parameter (`$name`) with lexer position plus inferred type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzedParam {
    /// Parameter name without the `$` prefix and `?`/`!` suffix.
    pub name: String,
    /// Byte offsets in [`AnalyzedQuery::sql`] immediately after each `$N`
    /// placeholder for this parameter. Used by code generators to insert
    /// type casts (e.g. `::jsonb`). A param referenced multiple times has
    /// multiple offsets.
    pub sql_offsets: Vec<usize>,
    pub pg_type: Type,
    pub nullable: bool,
}

/// A field inside a spread parameter (`$..name { field1, field2 }`), with
/// inferred type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzedSpreadField {
    pub name: String,
    pub pg_type: Type,
    pub nullable: bool,
}

/// A spread parameter (`$..name { ... }` or `$..name`) with its offset in
/// the rewritten SQL and the typed field list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzedSpread {
    pub name: String,
    /// Byte offset in [`AnalyzedQuery::sql`] where the expanded
    /// placeholders should be inserted.
    pub offset: usize,
    pub kind: SpreadKind,
    /// A [`SpreadKind::Rows`] spread's fields; a [`SpreadKind::List`]'s one
    /// element, named after the spread.
    pub fields: Vec<AnalyzedSpreadField>,
    /// A list spread's other form, one array parameter, where the analysis
    /// proved it the same query (see [`ArrayForm`]).
    pub array_form: Option<ArrayForm>,
}

/// `x IN $..list` written `(x = ANY($k::type[]))` (`NOT IN`: `<> ALL`): one
/// parameter for any number of elements, the same filter — PG itself
/// reads an IN list as `= ANY(ARRAY[…])`. The parentheses, from the IN's
/// left operand to the array, keep it the operand it was: IN binds tighter
/// than `=`, so `a = b IN …` must become `a = (b = ANY(…))`. Offered only
/// where analyzing that form gives the same columns and parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArrayForm {
    /// Where the IN's left operand starts, in [`AnalyzedQuery::sql`].
    pub open: usize,
    /// Where `IN` (or `NOT IN`) starts.
    pub keyword: usize,
    /// `NOT IN`: `<> ALL` rather than `= ANY`.
    pub negated: bool,
}

/// What a spread expands to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpreadKind {
    /// `VALUES $..rows { a, b }`: a row per item, `($1, $2), ($3, $4)`, its
    /// fields' values — in a [`ValuesList`], which says what the query is
    /// with no item.
    Rows,
    /// `x IN $..ids`: the parenthesized list of the items, `($1, $2)`. No
    /// item is `(SELECT NULL::<type> WHERE false)`, the empty list PG has no
    /// syntax for, so `x IN` it is false and `x NOT IN` it true.
    List,
}

/// A VALUES list with rows spreads in it, in [`AnalyzedQuery::sql`]. The
/// expansion writes `VALUES` and the items that have rows, joined by
/// `, `. With none — PG has no VALUES without a row — it writes
/// `SELECT * FROM (VALUES <a row of typed NULLs per spread>) AS
/// __typedpg_empty WHERE false`: no row, the columns typed as the list's
/// would be, valid wherever the list is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValuesList {
    /// Where `VALUES` starts.
    pub start: usize,
    /// Where the list ends: past its last row, or at its last spread.
    pub end: usize,
    pub items: Vec<ValuesItem>,
    /// Whether the list — one rows spread, nothing else — can be written
    /// `SELECT * FROM unnest($k::type1[], …) AS __typedpg_rows (column1,
    /// …)`, an array parameter per field whatever the number of rows: the
    /// analysis of that form gave the same columns and parameters (a field
    /// that is an array, which `unnest` would flatten, or a composite, which
    /// it would expand, doesn't).
    pub unnest: bool,
}

/// An item of a [`ValuesList`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ValuesItem {
    /// A row written in the SQL: `sql[start..end]`, parentheses included.
    Row { start: usize, end: usize },
    /// The rows of the spread at this index of [`AnalyzedQuery::spreads`].
    Spread(usize),
}

/// The full result of analyzing a SQL query template.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzedQuery {
    /// SQL rewritten with positional placeholders (`$1`, `$2`, …). Spread
    /// tokens are removed; the caller must expand them at each spread's
    /// [`AnalyzedSpread::offset`].
    pub sql: String,
    pub params: Vec<AnalyzedParam>,
    pub spreads: Vec<AnalyzedSpread>,
    /// The VALUES lists the rows spreads are in.
    pub values_lists: Vec<ValuesList>,
    pub columns: Vec<AnalyzedColumn>,
    /// True when the query is safe to embed as the body of a subquery
    /// (`SELECT * FROM (<query>) …`). False for top-level
    /// `INSERT`/`UPDATE`/`DELETE`/`MERGE`, for utility statements like
    /// `EXPLAIN`/`NOTIFY`/`LISTEN`/`UNLISTEN`, and for `WITH …
    /// (INSERT/UPDATE/DELETE/MERGE …) SELECT …` — PG only accepts a
    /// data-modifying CTE at the top level, not nested in a subquery.
    pub can_run_as_subquery: bool,
    /// The simplifications [`Self::sql`] went through, in order: the
    /// first one's `original_sql` is the query as written (post-lex).
    pub simplifications: Vec<crate::simplify::AppliedSimplification>,
}

/// Build a "sample" SQL for analysis when the query contains spreads.
///
/// Replaces each spread insertion point with a single row of positional
/// placeholders numbered after the last regular parameter, one per field —
/// a list spread (`$..ids`, no field list) with a single placeholder, `($k)`,
/// whose type the analysis infers from the `IN`'s left side.
///
/// Returned as a [`LexOutput`] over the sample SQL whose rewrites map its
/// offsets back to the original SQL — each spread's placeholder row maps
/// onto the `$..name` token — so diagnostics render against what the user
/// wrote.
pub(crate) fn build_spread_sample_sql(lex_output: &LexOutput) -> LexOutput {
    let sql = spread_sample_sql(lex_output);
    // The lexer records a zero-length rewrite for each spread, in the
    // spreads' order; the sample replaces it with the placeholder row.
    let mut rows = lex_output
        .spreads
        .iter()
        .map(|s| s.fields.as_ref().map_or(1, Vec::len));
    let mut shift = 0usize;
    let mut counter = lex_output.params.len();
    let mut rewrites = Vec::with_capacity(lex_output.rewrites.len());
    for rw in &lex_output.rewrites {
        let mut out = rw.clone();
        out.post_lex_at += shift;
        if rw.post_lex_len == 0
            && let Some(n) = rows.next()
        {
            // `(` + n placeholders `$k` joined by `, ` + `)`, as
            // `spread_sample_sql` writes them.
            let row_len = 2
                + (0..n)
                    .map(|i| {
                        counter += 1;
                        1 + counter.to_string().len() + if i > 0 { 2 } else { 0 }
                    })
                    .sum::<usize>();
            out.post_lex_len = row_len;
            shift += row_len;
        }
        rewrites.push(out);
    }
    debug_assert_eq!(lex_output.sql.len() + shift, sql.len());
    LexOutput {
        sql,
        params: lex_output.params.clone(),
        spreads: lex_output.spreads.clone(),
        rewrites,
    }
}

/// The text of [`build_spread_sample_sql`].
fn spread_sample_sql(lex_output: &LexOutput) -> String {
    sample_sql_with(lex_output, None)
}

/// [`spread_sample_sql`], with `replaced`'s spread written as its range of
/// the post-lex SQL replaced by its text — which uses the spread's
/// placeholders, numbered as in the sample.
fn sample_sql_with(
    lex_output: &LexOutput,
    replaced: Option<(usize, std::ops::Range<usize>, &str)>,
) -> String {
    let base_sql = &lex_output.sql;
    let mut result = String::with_capacity(base_sql.len() + 64);
    let mut last_offset = 0;
    let mut param_counter = lex_output.params.len();

    for (si, spread) in lex_output.spreads.iter().enumerate() {
        let placeholders = spread.fields.as_ref().map_or(1, Vec::len);
        if let Some((_, range, text)) = replaced.as_ref().filter(|r| r.0 == si) {
            result.push_str(&base_sql[last_offset..range.start]);
            result.push_str(text);
            param_counter += placeholders;
            last_offset = range.end;
            continue;
        }
        result.push_str(&base_sql[last_offset..spread.offset]);
        result.push('(');
        for i in 0..placeholders {
            if i > 0 {
                result.push_str(", ");
            }
            param_counter += 1;
            result.push('$');
            result.push_str(&param_counter.to_string());
        }
        result.push(')');
        last_offset = spread.offset;
    }

    result.push_str(&base_sql[last_offset..]);
    result
}

/// A query with spreads as analyzed: lexed, its sample (the spreads as one
/// placeholder row each), the sample's tree, and the parameters' explicit
/// nullability.
#[derive(Clone, Copy)]
pub(crate) struct Sample<'a> {
    pub lex_output: &'a LexOutput,
    pub sample_lex: &'a LexOutput,
    pub tree: &'a typedpg_pg_query::ast::ParseResult,
    pub nullability: &'a [Option<bool>],
}

/// Offer each spread's array form — a list spread's [`ArrayForm`], a
/// VALUES list's [`ValuesList::unnest`] — where analyzing the query with it
/// gives exactly the columns and parameters the sample's analysis did: the
/// array parameter typed as an array of the elements, everything else the
/// same. A form that doesn't parse, types otherwise or names columns
/// otherwise isn't offered.
pub(crate) fn prove_array_forms(
    snapshot: &PgCatalog,
    sample: &Sample<'_>,
    columns: &[AnalyzedColumn],
    params: &[ParamInfo],
    analyzed: &mut AnalyzedQuery,
) {
    use typedpg_pg_query::NodeRef;
    let Sample {
        lex_output,
        sample_lex,
        tree: sample,
        nullability,
    } = *sample;
    use typedpg_pg_query::ast::{AExprKind, Node};
    // Each spread's placeholder row in the sample, as (start, length).
    let rows: Vec<(usize, usize)> = sample_lex
        .rewrites
        .iter()
        .zip(&lex_output.rewrites)
        .filter(|(_, lexed)| lexed.post_lex_len == 0)
        .map(|(row, _)| (row.post_lex_at, row.post_lex_len))
        .collect();
    // A sample offset outside the rows, in the post-lex SQL.
    let post_lex = |at: usize| {
        at - rows
            .iter()
            .filter(|(start, len)| start + len <= at)
            .map(|(_, len)| len)
            .sum::<usize>()
    };
    let same =
        |sql: &str, placeholders: std::ops::Range<usize>| {
            let Ok((alt_columns, alt_params, _)) = analyze_static(snapshot, sql, nullability)
            else {
                return false;
            };
            let columns_same = alt_columns.len() == columns.len()
                && alt_columns.iter().zip(columns).all(|(a, b)| {
                    a.name == b.name && a.pg_type == b.pg_type && a.nullable == b.nullable
                });
            let params_same = alt_params.len() == params.len()
            && alt_params.iter().zip(params).enumerate().all(|(i, (a, b))| {
                if placeholders.contains(&i) {
                    matches!(&a.pg_type, Type::Array { element, .. } if **element == b.pg_type)
                } else {
                    a.pg_type == b.pg_type
                }
            });
            columns_same && params_same
        };
    let nodes: Vec<_> = sample.nodes().collect();
    let mut first = lex_output.params.len();
    for (si, spread) in lex_output.spreads.iter().enumerate() {
        let count = spread.fields.as_ref().map_or(1, Vec::len);
        let placeholders = first..first + count;
        first += count;
        let casts: Option<Vec<String>> = placeholders
            .clone()
            .map(|i| params[i].pg_type.cast_name())
            .collect();
        let Some(casts) = casts else { continue };
        let numbers = placeholders.clone().map(|i| i + 1);
        if spread.fields.is_none() {
            // The IN this list is the right side of.
            let k = i32::try_from(placeholders.start + 1).unwrap_or(i32::MAX);
            let Some(in_expr) = nodes.iter().find_map(|(n, _)| match n {
                NodeRef::AExpr(e) if e.kind == AExprKind::AexprIn => match e.rexpr.as_ref() {
                    Some(Node::List(l))
                        if matches!(
                            l.items.as_slice(),
                            [Some(typedpg_pg_query::ast::Node::ParamRef(p))]
                                if p.number == k
                        ) =>
                    {
                        Some(*e)
                    }
                    _ => None,
                },
                _ => None,
            }) else {
                continue;
            };
            let open = in_expr
                .lexpr
                .as_ref()
                .and_then(|l| l.nodes().filter_map(|(n, _)| n.location()).min());
            let (Some(open), Ok(keyword)) = (open, usize::try_from(in_expr.location)) else {
                continue;
            };
            let (open, keyword) = (
                post_lex(usize::try_from(open).unwrap_or(0)),
                post_lex(keyword),
            );
            let negated = super::expr::extract_string_fields(&in_expr.name)
                .first()
                .is_some_and(|op| op == "<>");
            // Another spread within the operand would be written inside it.
            let alone = lex_output
                .spreads
                .iter()
                .enumerate()
                .all(|(j, s)| j == si || !(open..=spread.offset).contains(&s.offset));
            if !(open <= keyword && keyword <= spread.offset && alone) {
                continue;
            }
            let text = format!(
                "({}{}(${}::{}[]))",
                &lex_output.sql[open..keyword],
                if negated { "<> ALL" } else { "= ANY" },
                placeholders.start + 1,
                casts[0]
            );
            let sql = sample_sql_with(lex_output, Some((si, open..spread.offset, &text)));
            if same(&sql, placeholders.clone()) {
                analyzed.spreads[si].array_form = Some(ArrayForm {
                    open,
                    keyword,
                    negated,
                });
            }
        } else if let Some(list) = analyzed
            .values_lists
            .iter_mut()
            .find(|l| l.items.as_slice() == [ValuesItem::Spread(si)])
        {
            let arrays: Vec<String> = numbers
                .zip(&casts)
                .map(|(n, cast)| format!("${n}::{cast}[]"))
                .collect();
            let names: Vec<String> = (1..=count).map(|c| format!("column{c}")).collect();
            let text = format!(
                "SELECT * FROM unnest({}) AS __typedpg_rows ({})",
                arrays.join(", "),
                names.join(", ")
            );
            let sql = sample_sql_with(lex_output, Some((si, list.start..list.end, &text)));
            list.unnest = same(&sql, placeholders);
        }
    }
}

/// Check that each spread is where its expansion is valid SQL, in the
/// parsed sample of [`build_spread_sample_sql`] (`None` when it doesn't
/// parse: the analysis reports that). A rows spread is a VALUES row — its
/// expansion is rows separated by commas, which only VALUES reads as such;
/// a list spread the whole right side of an `IN`. Both write their own
/// parentheses, which the tree doesn't show: `IN ($..ids)` parses like
/// `IN $..ids` in the sample, but expands to a row, `IN (($1, $2))` — so
/// the token before each must also be `IN`, or `VALUES` / `,` for rows.
pub(crate) fn check_spread_positions(
    sample: Option<&typedpg_pg_query::ast::ParseResult>,
    lex_output: &LexOutput,
    sample_lex: &LexOutput,
) -> Result<(), AnalyzeError> {
    use typedpg_pg_query::NodeRef;
    use typedpg_pg_query::ast::{AExprKind, Node};
    let Some(tree) = sample else {
        return Ok(());
    };
    let nodes: Vec<_> = tree.nodes().collect();
    // The placeholder numbers of a parenthesized list of bare `$k`s.
    let numbers = |items: &[Option<typedpg_pg_query::ast::Node>]| -> Option<Vec<i32>> {
        items
            .iter()
            .map(|i| match i.as_ref()? {
                Node::ParamRef(p) => Some(p.number),
                _ => None,
            })
            .collect()
    };
    // Each spread's placeholder row in the sample, which renders as the
    // `$..name` token: the lexer's rewrites, a zero-length one per spread,
    // are the sample's in the same order.
    let mut rows = sample_lex
        .rewrites
        .iter()
        .zip(&lex_output.rewrites)
        .filter(|(_, lexed)| lexed.post_lex_len == 0)
        .map(|(row, _)| {
            crate::error::SourceSpan::new(row.post_lex_at, row.post_lex_at + row.post_lex_len)
        });
    let mut first = i32::try_from(lex_output.params.len()).unwrap_or(i32::MAX) + 1;
    for spread in &lex_output.spreads {
        let span = rows.next();
        let count = spread.fields.as_ref().map_or(1, Vec::len);
        let expected: Vec<i32> = (first..).take(count).collect();
        first += i32::try_from(count).unwrap_or(i32::MAX);
        let before = token_before(&lex_output.sql, spread.offset);
        let placed = match &spread.fields {
            Some(_) => {
                (before.eq_ignore_ascii_case("values") || before == ",")
                    && nodes.iter().any(|(n, _)| match n {
                        NodeRef::SelectStmt(s) => {
                            s.values_lists.iter().any(|row| match row.as_ref() {
                                Some(Node::List(l)) => {
                                    numbers(&l.items).as_ref() == Some(&expected)
                                }
                                _ => false,
                            })
                        }
                        _ => false,
                    })
            }
            None => {
                before.eq_ignore_ascii_case("in")
                    && nodes.iter().any(|(n, _)| match n {
                        NodeRef::AExpr(e) if e.kind == AExprKind::AexprIn => {
                            match e.rexpr.as_ref() {
                                Some(Node::List(l)) => {
                                    numbers(&l.items).as_ref() == Some(&expected)
                                }
                                _ => false,
                            }
                        }
                        _ => false,
                    })
            }
        };
        if placed {
            continue;
        }
        let error = match &spread.fields {
            Some(_) => crate::error::RawError::invalid(
                format!(
                    "`$..{}` expands to rows of VALUES, so it goes where a VALUES row does: \
                     `VALUES $..{0} {{ ... }}`",
                    spread.name
                ),
                span,
                Some(format!(
                    "a list of values, as the right side of an IN, is a spread without fields: \
                     `x IN $..{}`",
                    spread.name
                )),
            )
            .with_primary_label("rows of VALUES"),
            None => crate::error::RawError::invalid(
                format!(
                    "`$..{0}` expands to a parenthesized list of values, so it goes right \
                     after IN: `x IN $..{0}`",
                    spread.name
                ),
                span,
                Some(format!(
                    "rows of VALUES name the item fields that fill them: `VALUES $..{} {{ a, b }}`",
                    spread.name
                )),
            )
            .with_primary_label("a parenthesized list"),
        };
        return Err(error.finalize_implicit());
    }
    Ok(())
}

/// The token of `sql` that ends before `offset`, past whitespace: a word,
/// or a single other character (`""` at the start).
fn token_before(sql: &str, offset: usize) -> &str {
    let head = sql[..offset].trim_end();
    let word = head
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .map_or(0, |i| i + 1);
    if word < head.len() {
        &head[word..]
    } else {
        head.char_indices()
            .next_back()
            .map_or("", |(i, _)| &head[i..])
    }
}

pub(crate) fn fuse(
    lex_output: LexOutput,
    columns: Vec<AnalyzedColumn>,
    info_params: Vec<ParamInfo>,
    can_run_as_subquery: bool,
) -> Result<AnalyzedQuery, AnalyzeError> {
    let LexOutput {
        sql,
        params: lex_params,
        spreads: lex_spreads,
        rewrites: _,
    } = lex_output;

    let num_regular = lex_params.len();

    // Regular params: zip lex params with the first N inferred params.
    let mut params = Vec::with_capacity(num_regular);
    for (p, pi) in lex_params
        .into_iter()
        .zip(info_params.iter().take(num_regular))
    {
        params.push(AnalyzedParam {
            name: p.name,
            sql_offsets: p.sql_offsets,
            pg_type: pi.pg_type.clone(),
            nullable: pi.nullable,
        });
    }

    // Spread fields: consume the remaining inferred params in order.
    let mut spread_param_cursor = num_regular;
    let mut spreads = Vec::with_capacity(lex_spreads.len());
    for spread in lex_spreads {
        let (kind, lex_fields) = match spread.fields {
            Some(fields) => (SpreadKind::Rows, fields),
            None => (SpreadKind::List, vec![spread.name.as_str().into()]),
        };
        let mut fields = Vec::with_capacity(lex_fields.len());
        for lf in lex_fields {
            let pi = &info_params[spread_param_cursor];
            fields.push(AnalyzedSpreadField {
                name: lf.name,
                pg_type: pi.pg_type.clone(),
                nullable: pi.nullable,
            });
            spread_param_cursor += 1;
        }
        spreads.push(AnalyzedSpread {
            name: spread.name,
            offset: spread.offset,
            kind,
            fields,
            array_form: None,
        });
    }

    let values_lists = values_lists(&sql, &spreads)?;
    Ok(AnalyzedQuery {
        sql,
        params,
        spreads,
        values_lists,
        columns,
        can_run_as_subquery,
        simplifications: Vec::new(),
    })
}

/// The VALUES lists of `sql` holding the rows `spreads`, read from PG's
/// own tokens (so a parenthesis or comma in a string or comment is not
/// one). A spread is where its offset falls between two tokens; each must
/// be in a list, which [`check_spread_positions`] made sure of.
fn values_lists(sql: &str, spreads: &[AnalyzedSpread]) -> Result<Vec<ValuesList>, AnalyzeError> {
    use typedpg_pg_query::ast::Token;
    if spreads.iter().all(|s| s.kind != SpreadKind::Rows) {
        return Ok(Vec::new());
    }
    let scanned = typedpg_pg_query::scan(sql)
        .map_err(|e| AnalyzeError::Internal(format!("scanning the spread query: {e}")))?;
    let tokens: Vec<(usize, usize, Token)> = scanned
        .tokens
        .iter()
        .map(|t| {
            let at = |n: i32| usize::try_from(n).unwrap_or(0);
            (at(t.start), at(t.end), t.token)
        })
        .collect();
    // The rows spread at `offset`, between the token ending at `from` and
    // the next.
    let spread_at = |from: usize, next: usize| {
        spreads
            .iter()
            .position(|s| s.kind == SpreadKind::Rows && s.offset >= from && s.offset <= next)
    };
    let mut lists = Vec::new();
    for (i, &(start, end, token)) in tokens.iter().enumerate() {
        if token != Token::Values {
            continue;
        }
        let mut items = Vec::new();
        let (mut at, mut prev_end) = (i + 1, end);
        let list_end = loop {
            let next_start = tokens.get(at).map_or(sql.len(), |t| t.0);
            let after = if let Some(si) = spread_at(prev_end, next_start) {
                items.push(ValuesItem::Spread(si));
                (spreads[si].offset, at)
            } else if tokens.get(at).is_some_and(|t| t.2 == Token::Ascii40) {
                // A row: to its matching `)`.
                let mut depth = 0usize;
                let mut close = at;
                for (j, t) in tokens.iter().enumerate().skip(at) {
                    match t.2 {
                        Token::Ascii40 => depth += 1,
                        Token::Ascii41 => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 {
                        close = j;
                        break;
                    }
                }
                items.push(ValuesItem::Row {
                    start: tokens[at].0,
                    end: tokens[close].1,
                });
                (tokens[close].1, close + 1)
            } else {
                // Not a list of rows (`DEFAULT VALUES`), or its end.
                break prev_end;
            };
            // Another item after a comma, or the list's end.
            match tokens.get(after.1) {
                Some(&(_, comma_end, Token::Ascii44)) => {
                    prev_end = comma_end;
                    at = after.1 + 1;
                }
                _ => break after.0,
            }
        };
        if items.iter().any(|it| matches!(it, ValuesItem::Spread(_))) {
            lists.push(ValuesList {
                start,
                end: list_end,
                items,
                unnest: false,
            });
        }
    }
    let placed = lists
        .iter()
        .flat_map(|l| &l.items)
        .filter(|it| matches!(it, ValuesItem::Spread(_)))
        .count();
    let rows = spreads
        .iter()
        .filter(|s| s.kind == SpreadKind::Rows)
        .count();
    if placed != rows {
        return Err(AnalyzeError::Internal(format!(
            "{placed} of the query's {rows} rows spreads are in a VALUES list: {sql}"
        )));
    }
    Ok(lists)
}

// ──────────────────────────────────────────────────────────────────────────────
// Internal static analyzer
// ──────────────────────────────────────────────────────────────────────────────

/// Parse `sql` with `typedpg_pg_query`, walk the AST, and produce the resolved output
/// columns, parameter type information, and the subquery-wrap eligibility
/// flag.
///
/// `param_nullability` seeds explicit `$foo?`/`$foo!` annotations indexed by
/// 1-based positional parameter index minus one.
/// Turn a `typedpg_pg_query` parse failure into the analyzer's error.
///
/// `typedpg_pg_query::Error::Parse`'s `Display` prepends `"Invalid statement: "` to the
/// server-side wording (`syntax error at or near "x"`). The error-message
/// contract requires our message to *start with* PG's verbatim text, so for the
/// `Parse` variant we take the inner message unwrapped — with its position,
/// for the caret — while other variants keep their full `Display`.
pub(crate) fn parse_failure(e: typedpg_pg_query::Error, sql: &str) -> crate::error::RawError {
    match e {
        typedpg_pg_query::Error::Parse {
            message,
            position,
            funcname,
        } => {
            let span =
                position.map(|p| crate::error::SourceSpan::syntax_error_at(sql, p, &message));
            crate::pgmsg::grammar_error(message, funcname.as_deref(), span)
        }
        other => crate::pgmsg::grammar_error(other.to_string(), None, None),
    }
}

pub(crate) fn analyze_static(
    snapshot: &PgCatalog,
    sql: &str,
    param_nullability: &[Option<bool>],
) -> Result<(Vec<AnalyzedColumn>, Vec<ParamInfo>, bool), AnalyzeError> {
    let parsed =
        typedpg_pg_query::parse(sql).map_err(|e| parse_failure(e, sql).finalize_implicit())?;

    let stmt = parsed
        .tree
        .stmts
        .first()
        .and_then(|s| s.stmt.as_ref())
        .ok_or_else(|| AnalyzeError::Parse("empty statement".into()))?;

    let can_run_as_subquery = can_run_as_subquery(stmt);
    let (raw_columns, raw_params) = analyze_executed(snapshot, stmt, || {
        analyze_raw_node(snapshot, stmt, param_nullability)
    })?;

    let columns = raw_columns
        .into_iter()
        .map(|mut rc| {
            // PG resolves any `unknown`-typed top-level output column (bare
            // string literal, NULL, untyped param that stayed unresolved) to
            // `text` before sending it to the client. `analyze_raw_node` is
            // also used for view-column analysis, which needs the raw OID,
            // so apply the coercion only here at the statement boundary.
            if rc.type_oid == oid::UNKNOWN {
                rc.type_oid = oid::TEXT;
            }
            build_column(rc, snapshot)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let params_info = raw_params
        .into_iter()
        .map(|(_, type_oid, nullable)| build_param_info(type_oid, nullable, snapshot))
        .collect::<Result<Vec<_>, _>>()?;

    Ok((columns, params_info, can_run_as_subquery))
}

/// Run `analyze`, the analysis of `stmt`, for a statement PG plans and
/// starts the executor for — an application query, and in a migration the
/// DML, `CREATE TABLE AS` / `CREATE MATERIALIZED VIEW` / `SELECT INTO`
/// with data, `REFRESH MATERIALIZED VIEW`, `EXECUTE`, `EXPLAIN`, `COPY
/// (query)`, `DECLARE CURSOR` — as opposed to one PG only stores (a view,
/// a rule, a function body, `PREPARE`, `WITH NO DATA`): the errors the
/// planner raises on every execution ([`expr::with_plan_time_checks`])
/// and the ones the executor's start raises ([`values_sort_exec_error`])
/// apply only here.
pub(crate) fn analyze_executed<R>(
    snapshot: &PgCatalog,
    stmt: &ast::Node,
    analyze: impl FnOnce() -> Result<R, AnalyzeError>,
) -> Result<R, AnalyzeError> {
    crate::grouping::clear_values_sort_calls();
    deferred::clear_recorded();
    let analyzed = expr::with_plan_time_checks(analyze)?;
    if let Some(e) = values_sort_exec_error(stmt, snapshot) {
        return Err(e);
    }
    Ok(analyzed)
}

/// The error every execution of `stmt` raises when the rows it reads
/// come from a VALUES list sorted by a set-returning call (`VALUES (1)
/// ORDER BY generate_series(1, 2)`): parse analysis accepts the call as a
/// resjunk sort key, but a VALUES query gets no ProjectSet, so the
/// executor initializing the expression fails (`ExecInitFunc`: 0A000
/// `set-valued function called in context that cannot accept a set`),
/// whatever the data. Likewise for an aggregate, `GROUPING(…)` or window
/// call of the VALUES' own level there (`VALUES (1) ORDER BY sum(1)`): no
/// Agg / WindowAgg node, so `ExecInitExprRec` fails with XX000 (see
/// [`crate::grouping::UnplannedCall`]). Only a VALUES certain to be
/// planned counts: the statement's own (an arm of its set operation, an INSERT's source, what
/// EXPLAIN plans) or a scalar / ARRAY subquery making up a whole entry of
/// its select list — which the planner turns into a subplan, initialized
/// with the plan even when no row ever reaches it. Elsewhere it is dropped
/// when the planner proves it unneeded (`WHERE false`, an unreferenced
/// CTE, `EXISTS`, `CASE WHEN false`), and the statement then runs fine;
/// one read where its plan is started — a FROM subquery, a sublink, a CTE —
/// is checked as it is analyzed ([`check_values_sort`]).
fn values_sort_exec_error(stmt: &ast::Node, snapshot: &PgCatalog) -> Option<AnalyzeError> {
    fn select(sel: &ast::SelectStmt, snapshot: &PgCatalog) -> Option<AnalyzeError> {
        if sel.op != SetOperation::SetopNone {
            return [&sel.larg, &sel.rarg]
                .into_iter()
                .find_map(|arm| select(arm.as_deref()?, snapshot));
        }
        if sel.values_lists.is_empty() {
            return sel.target_list.iter().find_map(|t| {
                let ast::Node::ResTarget(rt) = t.as_ref()? else {
                    return None;
                };
                let ast::Node::SubLink(sl) = rt.val.as_ref()? else {
                    return None;
                };
                if !matches!(
                    sl.sub_link_type,
                    ast::SubLinkType::ExprSublink | ast::SubLinkType::ArraySublink
                ) {
                    return None;
                }
                match sl.subselect.as_ref()? {
                    ast::Node::SelectStmt(sub) => select(sub, snapshot),
                    _ => None,
                }
            });
        }
        values_sort_error(sel, snapshot).map(|(e, _)| e)
    }
    match stmt {
        ast::Node::SelectStmt(sel) => select(sel, snapshot),
        ast::Node::InsertStmt(ins) => match ins.select_stmt.as_ref()? {
            ast::Node::SelectStmt(sel) => select(sel, snapshot),
            _ => None,
        },
        ast::Node::ExplainStmt(es) => values_sort_exec_error(es.query.as_ref()?, snapshot),
        _ => None,
    }
}

/// The error every execution of VALUES `sel` raises starting the executor
/// for it, when its ORDER BY has a set-returning call or a call of its
/// own level the plan has no node for (see [`values_sort_exec_error`]),
/// and the location of that call.
pub(crate) fn values_sort_error(
    sel: &ast::SelectStmt,
    snapshot: &PgCatalog,
) -> Option<(AnalyzeError, Option<i32>)> {
    if sel.op != SetOperation::SetopNone || sel.values_lists.is_empty() {
        return None;
    }
    let mut location = None;
    for n in &sel.sort_clause {
        visit_same_level(n.as_ref(), &mut |e| {
            if let Some(ast::Node::FuncCall(fc)) = e
                && location.is_none()
                && is_srf_call(fc, snapshot)
            {
                location = Some(fc.location);
            }
        });
    }
    if let Some(location) = location {
        return Some((
            crate::error::RawError::new(
                AnalyzeError::FeatureNotSupported(
                    "set-valued function called in context that cannot accept a set".into(),
                ),
                crate::error::SourceSpan::from_node_qname(location),
                None,
            )
            .finalize_implicit(),
            Some(location),
        ));
    }
    let (call, location) = crate::grouping::values_sort_call(sel)?;
    Some((
        crate::pgmsg::call_without_plan_node(
            call.message(),
            crate::error::SourceSpan::from_node_qname(location),
        )
        .finalize_implicit(),
        (location >= 0).then_some(location),
    ))
}

/// Raise, for VALUES `sel` read where the level reading it is planned
/// and run — a FROM subquery never null-extended, a sublink, an inlined
/// CTE — the error starting the executor for it raises (see
/// [`values_sort_error`]): unless the plan around it may be a dummy one,
/// whose nodes the executor never starts (a SubPlan's, `subplan`, it
/// starts all the same).
pub(crate) fn check_values_sort(
    sel: &ast::SelectStmt,
    snapshot: &PgCatalog,
    subplan: bool,
) -> Result<(), AnalyzeError> {
    if !expr::plan_time_checks() || (!subplan && expr::plan_fold::level_may_be_dummy()) {
        return Ok(());
    }
    match values_sort_error(sel, snapshot) {
        Some((e, location)) => expr::plan_time_result(location, Err(e)),
        None => Ok(()),
    }
}

/// True when `stmt` can appear as the body of a `SELECT * FROM (<stmt>) …`
/// subquery. False for top-level DML (`INSERT`/`UPDATE`/`DELETE`/`MERGE`),
/// utility statements (`EXPLAIN`/`NOTIFY`/`LISTEN`/`UNLISTEN`), and
/// `WITH … (DML …) SELECT …` — PG only allows a data-modifying CTE at the
/// top level, not nested inside a subquery (`E0A000`).
///
/// CTEs nested deeper than the top-level `WITH` don't need to be inspected:
/// PG already rejects `WITH (DML)` outside the top level, so any query that
/// reaches the analyzer has its DML-CTEs (if any) attached to the root node.
fn can_run_as_subquery(stmt: &ast::Node) -> bool {
    let ast::Node::SelectStmt(sel) = stmt else {
        return false;
    };
    if has_top_level_into(sel) {
        return false;
    }
    let Some(with) = &sel.with_clause else {
        return true;
    };
    !with.ctes.iter().any(|cte_node| {
        let Some(ast::Node::CommonTableExpr(cte)) = cte_node.as_ref() else {
            return false;
        };
        matches!(
            cte.ctequery.as_ref(),
            Some(
                ast::Node::InsertStmt(_)
                    | ast::Node::UpdateStmt(_)
                    | ast::Node::DeleteStmt(_)
                    | ast::Node::MergeStmt(_)
            )
        )
    })
}

/// A positional parameter slot: `(position, type_oid, nullable)`. Shared by
/// the analyzer internals that thread params through overload resolution
/// before they are merged with lexer-side info.
pub(crate) type RawParam = (i32, PgTypeOid, bool);

/// The expressions of a `RETURNING` clause (none when there is no clause).
pub(crate) fn returning_exprs(clause: Option<&ast::ReturningClause>) -> &[Option<ast::Node>] {
    clause.as_ref().map_or(&[], |c| c.exprs.as_slice())
}

/// Lower-level analyzer entry point: walks a pre-parsed AST node and returns
/// the raw columns (keyed by OID) and sorted param list without converting to
/// [`Type`]. Used by [`analyze_static`] (after parsing) and by the DDL view
/// handling, which only needs OIDs to rebuild catalog entries and reuses a
/// stored AST instead of parsing the view's text again.
pub(crate) fn analyze_raw_node(
    snapshot: &PgCatalog,
    stmt: &ast::Node,
    param_nullability: &[Option<bool>],
) -> Result<(Vec<RawColumn>, Vec<RawParam>), AnalyzeError> {
    let mut params = ParamCollector::default();

    // Seed explicit nullable annotations from lexer ($foo? / $foo! syntax).
    for (i, &nullable) in param_nullability.iter().enumerate() {
        if let Some(explicit) = nullable {
            params.set_nullable((i + 1) as i32, explicit);
        }
    }
    analyze_raw_node_with(snapshot, stmt, params)
}

/// [`analyze_raw_node`] for a statement whose `$1…$n` already have types —
/// a SQL function body, whose parameters are the function's arguments.
pub(crate) fn analyze_raw_node_with_param_types(
    snapshot: &PgCatalog,
    stmt: &ast::Node,
    param_types: &[crate::oid::PgTypeOid],
) -> Result<(Vec<RawColumn>, Vec<RawParam>), AnalyzeError> {
    let mut params = ParamCollector::default();
    for (i, &t) in param_types.iter().enumerate() {
        params.record((i + 1) as i32, t);
    }
    analyze_raw_node_with(snapshot, stmt, params)
}

/// Analyze `stmt` until its params' nullability is settled. A walk can
/// read a `$N` as non-NULL (`COALESCE(col, $1)` taking its nullability
/// from it) before a later site infers it nullable (the same `COALESCE`,
/// or `$1` assigned to a nullable column): the statement is then analyzed
/// again with those params nullable from the start, so no inference rests
/// on a value the caller may pass as NULL. Nullability only ever turns
/// on, so this ends after at most one pass per param.
fn analyze_raw_node_with(
    snapshot: &PgCatalog,
    stmt: &ast::Node,
    params: ParamCollector,
) -> Result<(Vec<RawColumn>, Vec<RawParam>), AnalyzeError> {
    // A statement analyzed within one that locks rows (a view it reads)
    // is re-checked along with it.
    let locks = crate::nonnull::row_locking() || statement_locks_rows(snapshot, stmt);
    let mut seeded = params;
    loop {
        let (analysis, stale) = crate::nonnull::with_row_locking(locks, || {
            analyze_raw_node_once(snapshot, stmt, seeded.clone())
        })?;
        if stale.is_empty() {
            return Ok(analysis);
        }
        for n in stale {
            seeded.infer_nullable(n, true);
        }
    }
}

/// Whether `stmt` has a `FOR UPDATE` / `FOR SHARE` clause anywhere.
pub(crate) fn locks_rows(stmt: &ast::Node) -> bool {
    let locks = |n: typedpg_pg_query::NodeRef<'_>| matches!(n, typedpg_pg_query::NodeRef::SelectStmt(s) if !s.locking_clause.is_empty());
    matches!(stmt, ast::Node::SelectStmt(s) if !s.locking_clause.is_empty())
        || stmt.nodes().any(|(n, ..)| locks(n))
}

/// Whether `stmt` locks rows: it has a locking clause, or reads a view
/// whose query does ([`crate::ddl::views::view_locks_rows`]). A name a
/// CTE takes counts as the view it would name otherwise (only ever too
/// cautious).
fn statement_locks_rows(snapshot: &PgCatalog, stmt: &ast::Node) -> bool {
    locks_rows(stmt)
        || stmt.nodes().any(|(n, ..)| match n {
            typedpg_pg_query::NodeRef::RangeVar(rv) => {
                let schema = (!rv.schemaname.is_empty()).then_some(rv.schemaname.as_str());
                snapshot
                    .resolve_table(schema, &rv.relname)
                    .is_some_and(|c| {
                        c.relkind == crate::pg_catalog::RelKind::View
                            && crate::ddl::views::view_locks_rows(snapshot, c.oid)
                    })
            }
            _ => false,
        })
}

/// transformOptionalSelectInto: a top-level `SELECT … INTO t` (the INTO on
/// the leftmost member of a set operation) is CREATE TABLE AS over the
/// query without it — `None` when there is no INTO. An INTO anywhere else
/// is an error (see `analyze_select_here`).
fn without_top_level_into(sel: &ast::SelectStmt) -> Option<ast::SelectStmt> {
    if !has_top_level_into(sel) {
        return None;
    }
    let mut stripped = sel.clone();
    let mut leftmost = &mut stripped;
    while leftmost.op != SetOperation::SetopNone {
        leftmost = leftmost.larg.as_deref_mut()?;
    }
    leftmost.into_clause = None;
    Some(stripped)
}

/// Whether the leftmost member of `sel` carries an INTO.
fn has_top_level_into(sel: &ast::SelectStmt) -> bool {
    let mut leftmost = sel;
    while leftmost.op != SetOperation::SetopNone {
        match leftmost.larg.as_deref() {
            Some(l) => leftmost = l,
            None => return false,
        }
    }
    leftmost.into_clause.is_some()
}

/// A statement's output columns and parameters.
type RawAnalysis = (Vec<RawColumn>, Vec<RawParam>);

/// One pass of [`analyze_raw_node_with`], also returning the params read
/// as non-NULL that ended up nullable.
fn analyze_raw_node_once(
    snapshot: &PgCatalog,
    stmt: &ast::Node,
    mut params: ParamCollector,
) -> Result<(RawAnalysis, Vec<i32>), AnalyzeError> {
    let select_into = match stmt {
        ast::Node::SelectStmt(sel) => without_top_level_into(sel),
        _ => None,
    };
    let (raw_columns, raw_params) = match stmt {
        // `SELECT … INTO t` is CREATE TABLE AS (transformOptionalSelectInto
        // turns it into a CreateTableAsStmt): it returns no rows.
        ast::Node::SelectStmt(_) if select_into.is_some() => {
            let sel = select_into.as_ref().expect("guarded by the match arm");
            let (_, p) = analyze_select(sel, snapshot, &mut params)?;
            expr::resolve_untyped_output_params(sel, snapshot, &mut params)?;
            failing_rows::check_null_domain_casts(sel, snapshot)?;
            if let Some(e) = dml::select_row::sure_select_error(sel, snapshot) {
                return Err(e);
            }
            (Vec::new(), p)
        }
        ast::Node::SelectStmt(sel) => {
            let r = analyze_select(sel, snapshot, &mut params)?;
            // The statement-level `resolveTargetListUnknowns`.
            expr::resolve_untyped_output_params(sel, snapshot, &mut params)?;
            failing_rows::check_null_domain_casts(sel, snapshot)?;
            if let Some(e) = dml::select_row::sure_select_error(sel, snapshot) {
                return Err(e);
            }
            r
        }
        ast::Node::InsertStmt(ins) => analyze_insert(ins, snapshot, &mut params)?,
        ast::Node::UpdateStmt(upd) => analyze_update(upd, snapshot, &mut params)?,
        ast::Node::DeleteStmt(del) => analyze_delete(del, snapshot, &mut params)?,
        ast::Node::MergeStmt(merge) => analyze_merge(merge, snapshot, &mut params)?,
        ast::Node::CallStmt(call) => analyze_call(call, snapshot, &mut params)?,
        // `EXPLAIN <query>` — recurse into the wrapped statement so its
        // parameters are harvested into the outer `ParamCollector`, then
        // replace the column list with PG's `QUERY PLAN` row description
        // (ExplainResultDesc: a single column, of the type FORMAT picks,
        // never NULL — even an empty plan emits at least one row).
        ast::Node::ExplainStmt(es) => {
            let inner = es
                .query
                .as_ref()
                .ok_or_else(|| AnalyzeError::Unsupported("EXPLAIN with no inner query".into()))?;
            // ExplainQuery: the options first. Without ANALYZE the
            // statement is planned and its executor started, never run, so
            // the errors only evaluating its rows raises are not reported.
            let options = crate::ddl::session::explain_options(&es.options)?;
            // Dispatch into the same per-stmt analyzers we use at the top
            // level so the params collector stays shared (calling
            // `analyze_raw_node` recursively would allocate a fresh
            // collector and the outer call would see zero params).
            let mut analyze_inner = || -> Result<(), AnalyzeError> {
                match inner {
                    // transformExplainStmt runs transformOptionalSelectInto too.
                    ast::Node::SelectStmt(sel) => {
                        let stripped = without_top_level_into(sel);
                        let sel = stripped.as_ref().unwrap_or(sel);
                        analyze_select(sel, snapshot, &mut params)?;
                        failing_rows::check_null_domain_casts(sel, snapshot)?;
                        if let Some(e) = dml::select_row::sure_select_error(sel, snapshot) {
                            return Err(e);
                        }
                    }
                    ast::Node::InsertStmt(ins) => {
                        analyze_insert(ins, snapshot, &mut params)?;
                    }
                    ast::Node::UpdateStmt(upd) => {
                        analyze_update(upd, snapshot, &mut params)?;
                    }
                    ast::Node::DeleteStmt(del) => {
                        analyze_delete(del, snapshot, &mut params)?;
                    }
                    ast::Node::MergeStmt(merge) => {
                        analyze_merge(merge, snapshot, &mut params)?;
                    }
                    _ => {
                        return Err(crate::error::RawError::unsupported(
                            format!(
                                "typedpg does not support EXPLAIN of {} yet",
                                crate::error::statement_name(inner)
                            ),
                            crate::error::statement_span(),
                            None,
                        )
                        .finalize_implicit());
                    }
                }
                Ok(())
            };
            if options.analyze {
                analyze_inner()?;
            } else {
                planned_only(analyze_inner)?;
            }
            (
                vec![RawColumn {
                    name: "QUERY PLAN".to_owned(),
                    type_oid: options.result_type,
                    nullable: false,
                    typmod: None,
                    collation: None,
                    no_collation: None,
                    planned: crate::expr::Planned::AsParsed,
                    planned_top: None,
                    scan_stays: false,
                    scan_var: None,
                    record_fields: None,
                    elem_nullable: None,
                    elem_refine: crate::refine::Refinement::NONE,
                    refine: crate::refine::Refinement::NONE,
                    origin: None,
                    unknown_value: false,
                }],
                None,
            )
        }
        // `NOTIFY channel [, 'payload']` and `LISTEN/UNLISTEN channel`
        // produce no result rows. PG's payload is a string literal in the
        // standard form (no expressions / parameters); for parameterized
        // notifications callers use `SELECT pg_notify($1, $2)` which goes
        // through the regular function-call path.
        ast::Node::NotifyStmt(_) | ast::Node::ListenStmt(_) | ast::Node::UnlistenStmt(_) => {
            (Vec::new(), None)
        }
        ast::Node::TruncateStmt(s) => {
            utility::analyze_truncate(s, snapshot)?;
            (Vec::new(), None)
        }
        ast::Node::LockStmt(s) => {
            utility::analyze_lock(s, snapshot)?;
            (Vec::new(), None)
        }
        ast::Node::VacuumStmt(s) if !s.is_vacuumcmd => {
            utility::analyze_vacuum(s, snapshot)?;
            (Vec::new(), None)
        }
        ast::Node::RefreshMatViewStmt(s) => {
            utility::analyze_refresh(s, snapshot)?;
            (Vec::new(), None)
        }
        ast::Node::VariableSetStmt(s) => {
            utility::analyze_set(s, snapshot)?;
            (Vec::new(), None)
        }
        _ => {
            return Err(crate::error::RawError::unsupported(
                format!(
                    "typedpg does not support {} statements in queries yet",
                    crate::error::statement_name(stmt)
                ),
                crate::error::statement_span(),
                Some(
                    "a query can be SELECT, VALUES, INSERT, UPDATE, DELETE, MERGE, CALL, \
                     EXPLAIN, NOTIFY, LISTEN, UNLISTEN, TRUNCATE, LOCK, ANALYZE, REFRESH \
                     MATERIALIZED VIEW, SET or RESET; schema changes belong in migrations"
                        .into(),
                ),
            )
            .finalize_implicit());
        }
    };

    let stale = params.stale_non_null_reads();
    let raw_params = match raw_params {
        Some(p) => p,
        None => params.into_sorted()?,
    };

    Ok(((raw_columns, raw_params), stale))
}

// ──────────────────────────────────────────────────────────────────────────────
// Helpers
// ──────────────────────────────────────────────────────────────────────────────

/// Infer an expression type, propagating only `TypeMismatch` errors.
///
/// Other errors (e.g. `UndefinedColumn` from correlated subqueries referencing
/// outer scope) are swallowed — they represent pre-existing analyzer
/// limitations, not user errors.
/// Returns true when `node` is a bare SQL `NULL` (`AConst` with `isnull` set
/// and no concrete `Val`). Typed NULLs like `NULL::int` become
/// `TypeCast { arg: AConst NULL, typename: int }` — we don't treat those as
/// unconditionally NULL because PG allows `SET col = NULL::t` to perform an
/// assignment the caller has explicitly typed.
fn is_sql_null_literal(node: Option<&ast::Node>) -> bool {
    matches!(
        node,
        Some(ast::Node::AConst(c)) if c.isnull
    )
}

/// `true` for the literal `DEFAULT` keyword used in INSERT VALUES /
/// UPDATE SET. Mirrors PG's `SetToDefault` AST node.
fn is_set_to_default(node: Option<&ast::Node>) -> bool {
    matches!(node, Some(ast::Node::SetToDefault(_)))
}

/// For the lint (see [`crate::QueryView::writes`]): record that the latest
/// data-modifying statement on `relid` writes `val`, typed `t` (`None`:
/// not inferred), into its column `column` — inside it when `indirected`.
fn note_written(
    relid: crate::oid::PgClassOid,
    column: &str,
    update: bool,
    indirected: bool,
    val: Option<&ast::Node>,
    t: Option<&expr::ExprType>,
) {
    use crate::condition::WrittenValue;
    if !crate::pg_catalog::collecting_column_ref_bindings() {
        return;
    }
    let value = match (val, t) {
        _ if indirected => WrittenValue::Inside,
        _ if is_set_to_default(val) => WrittenValue::Default,
        (Some(ast::Node::ParamRef(p)), _) => WrittenValue::Parameter(p.number),
        (_, Some(t)) => WrittenValue::Expression {
            type_oid: t.type_oid,
            typmod: t.typmod,
            nullable: t.nullable,
            refinement: Box::new(t.refine.clone()),
        },
        (_, None) => return,
    };
    crate::pg_catalog::note_written(relid, column, update, value);
}

/// The ON CONFLICT arbiter specification after parse analysis
/// (`transformOnConflictArbiter`), ready for the planner's inference.
pub(crate) struct Arbiter {
    /// Attnums of the plain-column inference elements (system columns
    /// included, as PG's Vars carry them).
    pub cols: std::collections::BTreeSet<i16>,
    /// The expression inference elements.
    pub exprs: Vec<Option<ast::Node>>,
    /// An element named the target row itself (`ON CONFLICT (t)`).
    pub whole_row: bool,
    /// The inference WHERE clause.
    pub where_clause: Option<ast::Node>,
    /// The elements that name a collation or operator class
    /// (`InferenceElem.infercollid` / `inferopclass`).
    pub qualified: Vec<ArbiterElem>,
}

/// An inference element with an explicit COLLATE or operator class.
#[derive(Clone, Debug)]
pub(crate) struct ArbiterElem {
    /// The column it names, or `None` for an expression.
    pub attnum: Option<i16>,
    /// The expression it names.
    pub expr: Option<ast::Node>,
    pub collation: Option<crate::oid::PgCollationOid>,
    pub opclass: Option<crate::oid::PgOpclassOid>,
}

/// infer_collation_opclass_match (plancat.c): some key column of `idx`
/// that is `elem`'s column or expression has its collation and an
/// operator class of the same family and input type as its operator
/// class. A key column whose class the analyzer couldn't resolve counts as
/// a match.
fn infer_collation_opclass_match(
    snapshot: &PgCatalog,
    elem: &ArbiterElem,
    idx: &crate::pg_catalog::PgIndex,
    idx_exprs: &[Option<&ast::Node>],
) -> bool {
    let class_of = |c: crate::oid::PgOpclassOid| crate::ddl::opclass::opclass_by_oid(snapshot, c);
    let infer = elem.opclass.and_then(class_of);
    let nkey = usize::try_from(idx.indnkeyatts)
        .unwrap_or(0)
        .min(idx.indkey.len());
    let mut nplain = 0;
    for natt in 0..nkey {
        let attno = idx.indkey[natt];
        if attno != 0 {
            nplain += 1;
        }
        if let Some(infer) = infer
            && let Some(class) = idx.indclass.get(natt).copied().flatten().and_then(class_of)
            && (infer.opcfamily != class.opcfamily
                || infer.opcfamilynamespace != class.opcfamilynamespace
                || infer.opcmethod != class.opcmethod
                || infer.opcintype != class.opcintype)
        {
            continue;
        }
        if elem.collation.is_some()
            && elem.collation != idx.indcollation.get(natt).copied().flatten()
        {
            continue;
        }
        match (elem.attnum, &elem.expr) {
            (Some(a), _) if a == attno => return true,
            (None, Some(_))
                if attno == 0
                    && idx_exprs.get(natt - nplain).is_some_and(|x| {
                        node_fingerprint(*x) == node_fingerprint(elem.expr.as_ref())
                    }) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// The planner's side of an `ON CONFLICT` target (`infer_arbiter_indexes`,
/// plancat.c — PG raises these when the statement is planned, so every
/// execution fails): a named constraint must be backed by an index that
/// can arbitrate the action, and a column / expression list must be
/// inferable to a valid unique index whose key columns and expressions
/// are the inference elements, and — when partial — whose predicate the
/// ON CONFLICT WHERE implies (`predicate_implied_by`, see [`predtest`]).
/// 42P10 otherwise.
///
/// Returns the arbiter indexes, with the table they are on (the base
/// relation of an updatable view), when told.
fn validate_on_conflict_target(
    on_conflict: &ast::OnConflictClause,
    arbiter: &Arbiter,
    snapshot: &PgCatalog,
    table_oid: crate::oid::PgClassOid,
    table_relname: &str,
) -> Result<Option<Arbiters>, AnalyzeError> {
    let Some(infer) = on_conflict.infer.as_deref() else {
        // `ON CONFLICT DO NOTHING` without a target matches any conflict.
        return Ok(None);
    };

    if arbiter.whole_row {
        return Err(AnalyzeError::FeatureNotSupported(
            "whole row unique index inference specifications are not supported".into(),
        ));
    }
    let as_arbiters = |found: Vec<crate::oid::PgClassOid>, table: crate::oid::PgClassOid| {
        (!found.is_empty()).then_some(Arbiters {
            table,
            indexes: found,
        })
    };

    // `ON CONFLICT ON CONSTRAINT <name>` (its existence was checked during
    // parse analysis).
    if !infer.conname.is_empty() {
        let Some(found) = snapshot
            .pg_constraint_values()
            .find(|c| c.conrelid == table_oid && c.conname == infer.conname)
        else {
            return Ok(None);
        };
        // The constraint must be backed by an index (PRIMARY KEY / UNIQUE /
        // EXCLUDE), not a CHECK, FOREIGN KEY or NOT NULL one.
        if !matches!(
            found.contype,
            ConType::PrimaryKey | ConType::Unique | ConType::Exclusion
        ) {
            return Err(AnalyzeError::WrongObjectType(
                "constraint in ON CONFLICT clause has no associated index".into(),
            ));
        }
        // An exclusion constraint's index — an EXCLUDE one, or PG 18's
        // WITHOUT OVERLAPS key — can't arbitrate an update or a select.
        let action = match on_conflict.action {
            ast::OnConflictAction::OnconflictUpdate => Some("ON CONFLICT DO UPDATE"),
            ast::OnConflictAction::OnconflictSelect => Some("ON CONFLICT DO SELECT"),
            _ => None,
        };
        if let Some(action) = action
            && (found.contype == ConType::Exclusion || found.conperiod)
        {
            return Err(AnalyzeError::WrongObjectType(format!(
                "{action} not supported with exclusion constraints"
            )));
        }
        // The constraint's index, named after it.
        let index = snapshot.pg_index.values().find(|idx| {
            idx.indrelid == table_oid
                && snapshot
                    .pg_class
                    .get(&idx.indexrelid)
                    .is_some_and(|c| c.relname == found.conname)
        });
        // infer_arbiter_indexes skips an invalid index — an ON ONLY
        // partitioned key whose partitions lack theirs: nothing matches.
        if let Some(i) = index
            && snapshot.invalid_indexes.contains(&i.indexrelid)
        {
            return Err(crate::pgmsg::no_on_conflict_arbiter(table_relname).finalize_implicit());
        }
        return Ok(as_arbiters(
            index.map(|i| i.indexrelid).into_iter().collect(),
            table_oid,
        ));
    }

    let mut target_cols = arbiter.cols.clone();
    let mut target_expr_nodes = arbiter.exprs.clone();
    let mut where_clause = arbiter.where_clause.clone();
    let mut qualified = arbiter.qualified.clone();

    // Through an automatically updatable view, the planner infers the
    // arbiter on the base relation (rewriteTargetView rewrites the
    // inference elements onto its columns). A view that isn't updatable
    // fails in the rewriter first.
    let mut table_oid = table_oid;
    while let Some(upd) = snapshot.view_updatability.get(&table_oid) {
        let Some(base) = upd.base else {
            return Ok(None);
        };
        let view_attrs = snapshot.attributes_of(table_oid);
        let base_attrs = snapshot.attributes_of(base);
        let base_attnum = |attnum: i16| -> Option<i16> {
            let pos = view_attrs.iter().position(|a| a.attnum == attnum)?;
            upd.columns.get(pos)?.as_ref().ok().copied()
        };
        let base_name = |name: &str| -> Option<String> {
            let attnum = view_attrs.iter().find(|a| a.attname == name)?.attnum;
            let b = base_attnum(attnum)?;
            base_attrs
                .iter()
                .find(|a| a.attnum == b)
                .map(|a| a.attname.clone())
        };
        // A view column that isn't a base column can't match any index key.
        target_cols = target_cols
            .iter()
            .map(|&a| base_attnum(a).unwrap_or(i16::MIN))
            .collect();
        for e in &mut target_expr_nodes {
            *e = e.as_ref().map(|n| rename_column_refs(n, &base_name));
        }
        if let Some(w) = &mut where_clause {
            *w = rename_column_refs(w, &base_name);
        }
        for q in &mut qualified {
            q.attnum = q.attnum.map(|a| base_attnum(a).unwrap_or(i16::MIN));
            if let Some(e) = &mut q.expr {
                *e = rename_column_refs(e, &base_name);
            }
        }
        table_oid = base;
    }
    let mut target_exprs: Vec<String> = target_expr_nodes
        .iter()
        .map(|n| node_fingerprint(n.as_ref()))
        .collect();
    target_exprs.sort();
    target_exprs.dedup();

    fn decode(ast: &crate::pg_catalog::SerializedAst) -> Option<&ast::Node> {
        ast.ast.as_ref()
    }

    let types = predtest::Types {
        snapshot,
        table: table_oid,
    };
    let matched: Vec<crate::oid::PgClassOid> = snapshot
        .pg_index
        .values()
        .filter(|idx| {
            // A WITHOUT OVERLAPS key is unique but really an exclusion
            // constraint: inference skips it, and invalid indexes too.
            if idx.indrelid != table_oid
                || !idx.indisunique
                || idx.indisexclusion
                || snapshot.invalid_indexes.contains(&idx.indexrelid)
            {
                return false;
            }
            let key = &idx.indkey[..usize::try_from(idx.indnkeyatts)
                .unwrap_or(0)
                .min(idx.indkey.len())];
            let cols: std::collections::BTreeSet<i16> =
                key.iter().copied().filter(|&a| a != 0).collect();
            // Compared as written: the index's expressions as ruleutils
            // prints them under the current search path.
            let rendered: Vec<Option<ast::Node>> = idx
                .indexprs
                .iter()
                .map(|e| crate::ddl::stored_exprs::render(snapshot, decode(e)))
                .collect();
            let idx_exprs: Vec<Option<&ast::Node>> = rendered.iter().map(Option::as_ref).collect();
            let mut exprs: Vec<String> = idx_exprs.iter().map(|n| node_fingerprint(*n)).collect();
            exprs.sort();
            exprs.dedup();
            // PG compares the transformed trees (infer_arbiter_indexes):
            // each inference expression must be one of the index's, and
            // the index have no other — `lower(c)` is the index's
            // `lower((c)::text)` over a varchar column.
            let cooked_match = || {
                let same = |a: Option<&ast::Node>, b: Option<&ast::Node>| {
                    crate::ddl::cooked::same_index_expr(snapshot, (table_oid, a), (table_oid, b))
                };
                target_expr_nodes
                    .iter()
                    .all(|t| idx_exprs.iter().any(|&e| same(e, t.as_ref())))
                    && idx_exprs
                        .iter()
                        .all(|&e| target_expr_nodes.iter().any(|t| same(e, t.as_ref())))
            };
            if cols != target_cols || (exprs != target_exprs && !cooked_match()) {
                return false;
            }
            if !qualified
                .iter()
                .all(|q| infer_collation_opclass_match(snapshot, q, idx, &idx_exprs))
            {
                return false;
            }
            let pred = idx
                .indpred
                .as_ref()
                .and_then(|p| crate::ddl::stored_exprs::render(snapshot, decode(p)));
            // As written, else as both print once transformed (a
            // predicate rebuilt by ALTER COLUMN TYPE shows its coercions).
            predtest::predicate_implied_by(pred.as_ref(), where_clause.as_ref(), &types)
                || pred.is_some()
                    && predtest::predicate_implied_by(
                        crate::ddl::cooked::deparse(snapshot, table_oid, pred.as_ref()).as_ref(),
                        crate::ddl::cooked::deparse(snapshot, table_oid, where_clause.as_ref())
                            .as_ref(),
                        &types,
                    )
        })
        .map(|idx| idx.indexrelid)
        .collect();
    let index_matches = !matched.is_empty();
    // Constraint-backed keys, for catalogs whose constraints carry no
    // pg_index row (and so no collations or operator classes to match) —
    // never one whose index is invalid, which the filter above dropped.
    let constraint_matches = target_exprs.is_empty()
        && qualified.is_empty()
        && snapshot.pg_constraint_values().any(|c| {
            c.conrelid == table_oid
                && matches!(c.contype, ConType::PrimaryKey | ConType::Unique)
                && !c.conperiod
                && !snapshot.constraint_index_invalid(c)
                && c.conkey
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>()
                    == target_cols
        });
    if !index_matches && !constraint_matches {
        return Err(crate::pgmsg::no_on_conflict_arbiter(table_relname).finalize_implicit());
    }
    Ok(as_arbiters(matched, table_oid))
}

/// The arbiter indexes `infer_arbiter_indexes` found for an ON CONFLICT
/// target, on `table`.
pub(crate) struct Arbiters {
    pub table: crate::oid::PgClassOid,
    pub indexes: Vec<crate::oid::PgClassOid>,
}

/// `node` with every column reference's column name mapped through
/// `rename` (names it doesn't map keep theirs) — rewriteTargetView's
/// re-pointing of view columns at the base relation's.
fn rename_column_refs(node: &ast::Node, rename: &dyn Fn(&str) -> Option<String>) -> ast::Node {
    let mut tree = ast::ParseResult {
        version: 0,
        stmts: vec![ast::RawStmt {
            stmt: Some(node.clone()),
            stmt_location: 0,
            stmt_len: 0,
        }],
    };
    tree.for_each_node_mut(|n, _| {
        if let typedpg_pg_query::NodeMut::ColumnRef(cr) = n
            && let Some(last) = cr.fields.last_mut()
            && let Some(ast::Node::String(s)) = last.as_mut()
            && let Some(new) = rename(&s.sval)
        {
            s.sval = new;
        }
    });
    tree.stmts
        .pop()
        .and_then(|s| s.stmt)
        .expect("the tree keeps its one statement")
}

/// How the statement being analyzed is run, for the errors only its
/// execution raises.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Execution {
    /// It runs, under the session's `search_path`.
    Runs,
    /// It runs under the `search_path` RestrictSearchPath sets
    /// (`pg_catalog, pg_temp`): a materialized view's query, filled at
    /// CREATE MATERIALIZED VIEW or REFRESH. Names were resolved before, so
    /// only the messages execution raises render names differently.
    RunsRestricted,
    /// It is planned and its executor started, but no row is evaluated:
    /// plain EXPLAIN (see [`planned_only`]).
    Planned,
    /// It is parsed and analyzed but not run (see [`without_execution`]).
    NotRun,
    /// An expression this session transforms and plans as it is stored,
    /// without evaluating it (see [`planned_as_stored`]).
    Folded,
}

thread_local! {
    static EXECUTION: std::cell::Cell<Execution> = const { std::cell::Cell::new(Execution::Runs) };
}

/// Restores the execution mode a [`with_execution`] replaced, even when
/// the analysis unwinds.
struct ExecutionGuard(Execution);

impl Drop for ExecutionGuard {
    fn drop(&mut self) {
        EXECUTION.with(|c| c.set(self.0));
    }
}

fn with_execution<R>(mode: Execution, f: impl FnOnce() -> R) -> R {
    let _guard = ExecutionGuard(EXECUTION.with(|c| c.replace(mode)));
    f()
}

/// Run `f` analyzing a statement PG parses and analyzes but doesn't run —
/// a rule's action (transformRuleStmt), a SQL function's body
/// (fmgr_sql_validator), a view's query (DefineView), a prepared
/// statement (PrepareQuery), a CREATE TABLE AS / materialized view
/// `WITH NO DATA`: the errors only its execution raises, however certain
/// (a NULL stored into a NOT NULL column or domain, a NULL cast to a NOT
/// NULL domain, sub-arrays that can't agree, a result relation the
/// executor can't change), are not reported.
pub(crate) fn without_execution<R>(f: impl FnOnce() -> R) -> R {
    with_execution(Execution::NotRun, f)
}

/// Run `f` analyzing an expression PG transforms and plans in the session
/// that stores it — an index's, a partition key's, a generated column's
/// (`expression_planner` before the mutability check) — and doesn't
/// evaluate: as [`without_execution`] for the errors only execution raises,
/// but what the planner folds is folded under this session's settings.
pub(crate) fn planned_as_stored<R>(f: impl FnOnce() -> R) -> R {
    with_execution(Execution::Folded, f)
}

/// Whether what is being analyzed is only stored, for another session to
/// plan and run (see [`without_execution`]).
pub(crate) fn only_stored() -> bool {
    EXECUTION.with(std::cell::Cell::get) == Execution::NotRun
}

/// Run `f` analyzing a materialized view's query that is run to fill it:
/// RefreshMatViewByOid and ExecCreateTableAs restrict `search_path` to
/// `pg_catalog, pg_temp` while it runs, so the names its execution errors
/// print are qualified unless visible there.
pub(crate) fn with_restricted_execution<R>(f: impl FnOnce() -> R) -> R {
    with_execution(Execution::RunsRestricted, f)
}

/// Run `f` analyzing a statement PG plans and starts the executor for,
/// but doesn't run: EXPLAIN without ANALYZE (ExplainOnePlan calls
/// ExecutorStart, never ExecutorRun). The errors ExecutorStart raises (a
/// result relation the executor can't change, CheckValidResultRel) are
/// reported; the ones only evaluating a row raises (a NULL stored into a
/// NOT NULL column or domain, a NULL cast to a NOT NULL domain,
/// sub-arrays that can't agree — unless the planner folds them, which
/// isn't followed) are not. Inside a statement that isn't run, nothing is.
pub(crate) fn planned_only<R>(f: impl FnOnce() -> R) -> R {
    let mode = match EXECUTION.with(std::cell::Cell::get) {
        mode @ (Execution::NotRun | Execution::Folded) => mode,
        _ => Execution::Planned,
    };
    let _planned = (mode == Execution::Planned).then(crate::privileges::note_planned_statement);
    with_execution(mode, f)
}

/// Whether the statement being analyzed runs (see [`without_execution`],
/// [`planned_only`]).
pub(crate) fn executes() -> bool {
    matches!(
        EXECUTION.with(std::cell::Cell::get),
        Execution::Runs | Execution::RunsRestricted
    )
}

/// Whether the executor is started for the statement being analyzed, even
/// if no row is evaluated (see [`planned_only`]).
pub(crate) fn executor_starts() -> bool {
    !matches!(
        EXECUTION.with(std::cell::Cell::get),
        Execution::NotRun | Execution::Folded
    )
}

/// Whether the statement being analyzed runs under the restricted
/// `search_path` (see [`with_restricted_execution`]).
pub(crate) fn execution_search_path_restricted() -> bool {
    EXECUTION.with(std::cell::Cell::get) == Execution::RunsRestricted
}

/// If assigning a literal `NULL` to `tc` would violate a NOT-NULL guarantee
/// (either column-level `attnotnull`, or a domain in the type chain whose
/// `typnotnull` is set), return the matching `AnalyzeError`. `op` selects
/// the wording — `"insert"` mirrors PG's INSERT-time message, `"assign"`
/// covers UPDATE / MERGE UPDATE.
///
/// Both branches start with PG's exact runtime wording so the `pg_sanity`
/// execute-fallback prefix check passes; the analyzer's stricter form
/// (table+column qualified) follows in parentheses for the macro caller.
///
/// A domain rejecting NULL (NOT NULL, or a CHECK a NULL fails) fails as
/// the row is built; the column's own NOT NULL only in ExecConstraints,
/// after the BEFORE ROW triggers — one of which, firing for the row as
/// `firing` describes it, may replace the NULL, so the column's is not
/// reported then.
fn null_assignment_error(
    tc: &crate::pg_catalog::PgAttribute,
    snapshot: &PgCatalog,
    table_relname: &str,
    op: &'static str,
    firing: written_row::Firing<'_>,
) -> Option<AnalyzeError> {
    if !executes() {
        return None;
    }
    let event = if op == "insert" {
        DmlEvent::Insert
    } else {
        DmlEvent::Update
    };
    // A DO INSTEAD rule (conditional or not) may replace the statement:
    // the row is then never built nor stored.
    if dml::returning_rewritten(snapshot, tc.attrelid, &[event]) {
        return None;
    }
    // Coerced to the column's type as the row is built: a NOT NULL domain
    // (or one with a CHECK a NULL fails) rejects it.
    if let Some(msg) = snapshot.domain_null_violation_at_execution(tc.atttypid) {
        return Some(AnalyzeError::Invalid(msg));
    }
    // A view's columns carry no NOT NULL of their own (their inferred
    // non-nullability is not a constraint); the base relation's is checked
    // when the rewriter reaches it.
    let on_view = snapshot
        .pg_class
        .get(&tc.attrelid)
        .is_some_and(|c| c.relkind == crate::pg_catalog::RelKind::View);
    if tc.attnotnull
        && !on_view
        && !written_row::before_row_trigger_fires(snapshot, tc.attrelid, event, firing)
    {
        let verb = match op {
            "insert" => "insert NULL into",
            _ => "assign NULL to",
        };
        let qualified = QualifiedName::new(table_relname, &tc.attname);
        return Some(AnalyzeError::Invalid(format!(
            "null value in column \"{}\" of relation \"{table_relname}\" \
             violates not-null constraint \
             (cannot {verb} NOT NULL column `{qualified}`)",
            tc.attname,
        )));
    }
    None
}

// ──────────────────────────────────────────────────────────────────────────────
// Raw output types (before Rust type mapping)
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub(crate) struct RawColumn {
    pub name: String,
    pub type_oid: PgTypeOid,
    pub nullable: bool,
    /// Optional `pg_attribute.atttypmod`-shaped modifier (`varchar(n)` length,
    /// `numeric(p,s)`, pgvector dimension, …). `None` matches PG's `-1`.
    pub typmod: Option<i32>,
    /// Effective `pg_collation.oid` derived for the column / expression.
    /// Threaded straight from the inner [`ExprType::collation`] so the
    /// final `Type` can render the non-default name.
    pub collation: Option<crate::oid::PgCollationOid>,
    /// The column is of a collatable type but has no collation (PG's
    /// `exprCollation` is `InvalidOid`): a UNION ALL column whose arms
    /// carry different implicit collations, an expression over two of them,
    /// a subquery's column that has none. A table or view can't store such
    /// a column (`CheckAttributeType`).
    pub no_collation: Option<crate::expr::NoCollation>,
    /// What planning makes of the column's collation (see
    /// [`crate::expr::Planned`]).
    pub planned: crate::expr::Planned,
    /// The column's collation in the plan of the statement this level is
    /// the top of, where that differs from [`Self::planned`] (`None`: it
    /// doesn't): setrefs removes a trivial SubqueryScan — a target list of
    /// nothing but the Vars of the one subquery the level reads, in order
    /// (`trivial_subqueryscan`) — and the subquery's plan, with its own
    /// target list's collations, is the statement's.
    pub planned_top: Option<crate::expr::Planned>,
    /// [`Self::planned_top`] is the parsed collation of a Var of a
    /// SubqueryScan this level certainly keeps (see `set_planned_top`):
    /// true only with this level as the statement's top. Pulled up into a
    /// level reading it, the Var is that level's, and whether its scan
    /// stays is decided by that level's flattened target list (which may
    /// drop or reorder this level's other outputs).
    pub scan_stays: bool,
    /// The output is a Var of the SubqueryScan over a subquery planned on
    /// its own, read through this level's one FROM entry with no qual of
    /// the level's above it: pulled up into a level reading it, that
    /// level's flattened target list is the scan's (see `set_planned_top`).
    pub scan_var: Option<crate::scope::ScanVar>,
    /// Named-field structure when this column holds a record. Sourced from
    /// SRF out_args, ROW constructors, or propagated through subqueries.
    /// Used both to surface `Type::AnonymousRecord` in the final output and
    /// to feed downstream `(x).field` resolution via the scope.
    pub record_fields: Option<crate::expr::RecordShape>,
    /// For an array column, whether its elements can be NULL, where known
    /// (see [`crate::types::Type::Array`]).
    pub elem_nullable: Option<bool>,
    /// What every non-NULL value is (see [`crate::refine`]).
    pub refine: crate::refine::Refinement,
    /// For an array column, what every non-NULL element is.
    pub elem_refine: crate::refine::Refinement,
    /// The base-table column the value is passed through from, if any.
    pub origin: Option<crate::scope::Origin>,
    /// An `unknown` output that is no literal nor parameter
    /// ([`crate::expr::ExprType::unknown_value`]): resolving it as `text`
    /// fails, see [`select::resolve_unknown_values`].
    pub unknown_value: bool,
}

impl RawColumn {
    /// The collation state of an EXPR or ARRAY sublink whose subquery's
    /// column this is: assign_collations_walker (T_Query) takes the
    /// column's collation at strength IMPLICIT, even when it is
    /// `InvalidOid` ([`crate::expr::NoCollation::Implicit`]).
    pub(crate) fn sublink_collation(&self) -> crate::expr::DerivedCollation {
        crate::expr::DerivedCollation {
            collation: self.collation,
            explicit: false,
            missing: self
                .no_collation
                .map(|_| crate::expr::NoCollation::Implicit),
        }
    }
}

/// Return type for analyze_* functions: columns + optional pre-sorted params.
type AnalyzeResult = Result<(Vec<RawColumn>, Option<Vec<(i32, PgTypeOid, bool)>>), AnalyzeError>;

mod assign;
mod call;
pub(crate) use call::call_target;
mod copy_in;
mod cte;
pub(crate) mod deferred;
mod dml;
pub(crate) use dml::assignment_violation;
mod failing_rows;
mod from;
mod full_join;
mod merge;
mod predtest;
mod returning;
pub(crate) mod rewrite;
pub(crate) mod row_guarantees;
mod select;
mod set_ops;
mod target_list;
mod type_resolution;
mod utility;
pub(crate) mod walk;
mod written_row;

// Re-export submodule items at the `resolve` path so intra-crate callers
// (e.g. `crate::resolve::analyze_correlated_select`) and the dispatcher in
// this module resolve them transparently. Function names are unique across
// the former monolith, so these globs never collide.
pub(crate) use assign::*;
pub(crate) use call::*;
pub use copy_in::AnalyzedCopyIn;
pub(crate) use cte::*;
pub(crate) use deferred::{Plan, Split, analyze_exists, plan_of, planned_errors, substituted};
pub(crate) use dml::*;
pub(crate) use from::*;
pub(crate) use merge::*;
pub(crate) use predtest::unqualify as predtest_unqualify;
pub(crate) use returning::*;
pub(crate) use rewrite::*;
pub(crate) use row_guarantees::*;
pub(crate) use select::*;
pub(crate) use set_ops::*;
pub use target_list::certain_colname;
pub(crate) use target_list::*;
pub(crate) use type_resolution::*;
pub(crate) use walk::*;
pub(crate) use written_row::*;
