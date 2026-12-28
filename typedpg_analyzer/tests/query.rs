//! Query analysis test binary.
//!
//! Each submodule tests a specific SQL/Postgres feature by:
//! 1. Building a minimal `PgCatalog` with only the schema it needs
//! 2. Analyzing a query
//! 3. Asserting output columns, parameters, or a specific error variant
//!
//! Compare with the `ddl` binary, which tests schema-state changes (DDL
//! application and its resulting snapshot), not query analysis.

#[macro_use]
mod common;

// ── Feature files ────────────────────────────────────────────────────────────
#[path = "query/aggregates.rs"]
mod aggregates;
#[path = "query/array_element_nullability.rs"]
mod array_element_nullability;
#[path = "query/assignments.rs"]
mod assignments;
#[path = "query/call.rs"]
mod call;
#[path = "query/casts_and_coercion.rs"]
mod casts_and_coercion;
#[path = "query/check_json_facts.rs"]
mod check_json_facts;
#[path = "query/check_reasoning.rs"]
mod check_reasoning;
#[path = "query/constraint_narrowing.rs"]
mod constraint_narrowing;
#[path = "query/copy_in.rs"]
mod copy_in;
#[path = "query/core_soundness.rs"]
mod core_soundness;
#[path = "query/cte_rules.rs"]
mod cte_rules;
#[path = "query/ctes.rs"]
mod ctes;
#[path = "query/deep_queries.rs"]
mod deep_queries;
#[path = "query/dml.rs"]
mod dml;
#[path = "query/dml_clause_kinds.rs"]
mod dml_clause_kinds;
#[path = "query/dml_returning_narrowing.rs"]
mod dml_returning_narrowing;
#[path = "query/dml_soundness.rs"]
mod dml_soundness;
#[path = "query/equivalent_spellings.rs"]
mod equivalent_spellings;
#[path = "query/expression_facts.rs"]
mod expression_facts;
#[path = "query/expressions.rs"]
mod expressions;
#[path = "query/fact_soundness.rs"]
mod fact_soundness;
#[path = "query/foreign_tables.rs"]
mod foreign_tables;
#[path = "query/full_join_plans.rs"]
mod full_join_plans;
#[path = "query/function_aggregate_narrowing.rs"]
mod function_aggregate_narrowing;
#[path = "query/function_soundness.rs"]
mod function_soundness;
#[path = "query/insert_select_row.rs"]
mod insert_select_row;
#[path = "query/join_row_guarantees.rs"]
mod join_row_guarantees;
#[path = "query/join_rules.rs"]
mod join_rules;
#[path = "query/join_soundness.rs"]
mod join_soundness;
#[path = "query/joins.rs"]
mod joins;
#[path = "query/json_table.rs"]
mod json_table;
#[path = "query/literal_input.rs"]
mod literal_input;
#[path = "query/merge.rs"]
mod merge;
#[path = "query/named_args.rs"]
mod named_args;
#[path = "query/null_narrowing.rs"]
mod null_narrowing;
#[path = "query/nullability_soundness.rs"]
mod nullability_soundness;
#[path = "query/on_conflict_do_select.rs"]
mod on_conflict_do_select;
#[path = "query/params.rs"]
mod params;
#[cfg(feature = "pg_sanity")]
#[path = "query/partition_seeding.rs"]
mod partition_seeding;
#[path = "query/query_view.rs"]
mod query_view;
#[path = "query/records.rs"]
mod records;
#[path = "query/records_nested.rs"]
mod records_nested;
#[path = "query/refinements.rs"]
mod refinements;
#[path = "query/select.rs"]
mod select;
#[path = "query/select_rules.rs"]
mod select_rules;
#[path = "query/set_operations.rs"]
mod set_operations;
#[path = "query/set_returning_functions.rs"]
mod set_returning_functions;
#[path = "query/simplify_cannot_error.rs"]
mod simplify_cannot_error;
#[path = "query/simplify_count_exists.rs"]
mod simplify_count_exists;
#[path = "query/simplify_dedup.rs"]
mod simplify_dedup;
#[path = "query/simplify_fk_join.rs"]
mod simplify_fk_join;
#[path = "query/simplify_not_in.rs"]
mod simplify_not_in;
#[path = "query/special.rs"]
mod special;
#[path = "query/sql_function_inlining.rs"]
mod sql_function_inlining;
#[path = "query/sql_json.rs"]
mod sql_json;
#[path = "query/subqueries.rs"]
mod subqueries;
#[path = "query/typmod.rs"]
mod typmod;
#[path = "query/user_types.rs"]
mod user_types;
#[path = "query/utility_stmts.rs"]
mod utility_stmts;
#[path = "query/view_dml.rs"]
mod view_dml;
#[path = "query/where_clause.rs"]
mod where_clause;
#[path = "query/xml.rs"]
mod xml;

// ── Coverage gaps (empty; populate as features get covered) ──────────────────
#[path = "query/aggregate_filter.rs"]
mod aggregate_filter;
#[path = "query/arrays.rs"]
mod arrays;
#[path = "query/collation.rs"]
mod collation;
#[path = "query/conditions.rs"]
mod conditions;
#[path = "query/constant_queries.rs"]
mod constant_queries;
#[path = "query/full_text_search.rs"]
mod full_text_search;
#[path = "query/function_nullability.rs"]
mod function_nullability;
#[path = "query/function_resolution.rs"]
mod function_resolution;
#[path = "query/grouping_sets.rs"]
mod grouping_sets;
#[path = "query/json_operators.rs"]
mod json_operators;
#[path = "query/privileges.rs"]
mod privileges;
#[path = "query/recursive_ctes.rs"]
mod recursive_ctes;
#[path = "query/returning_old_new.rs"]
mod returning_old_new;
#[path = "query/virtual_generated.rs"]
mod virtual_generated;
#[path = "query/window_calls.rs"]
mod window_calls;
#[path = "query/window_functions.rs"]
mod window_functions;
