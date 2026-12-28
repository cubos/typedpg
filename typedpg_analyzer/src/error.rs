//! Error types for the SQL analyzer.
//!
//! Variant names mirror PostgreSQL error categories (SQLSTATE class 42):
//! `UndefinedTable` = 42P01, `UndefinedColumn` = 42703, `UndefinedFunction` /
//! `UndefinedOperator` = 42883, and so on. [`AnalyzeError::sqlstate`] is the
//! canonical variant → code mapping; the `pg_sanity` oracle cross-checks it
//! against the code the live server attaches, which keeps the taxonomy
//! honest about what each variant actually represents.

use thiserror::Error;

use crate::lexer::LexError;

/// Errors that can occur during static SQL analysis.
#[derive(Debug, Error)]
pub enum AnalyzeError {
    /// The SQL could not be lexed (unclosed string, comment, etc.). The
    /// payload already includes the PG-verbatim wording (`unclosed string
    /// literal at byte N` etc.).
    #[error("{0}")]
    Lex(String),

    /// The SQL could not be parsed.
    #[error("{0}")]
    Parse(String),

    /// A table or view referenced in the query was not found in the schema
    /// snapshot. Equivalent to PG `undefined_table` (SQLSTATE 42P01).
    #[error("{0}")]
    UndefinedTable(String),

    /// A column referenced in the query was not found in scope. Equivalent to
    /// PG `undefined_column` (SQLSTATE 42703).
    #[error("{0}")]
    UndefinedColumn(String),

    /// Several columns in scope match an unqualified reference. Equivalent
    /// to PG `ambiguous_column` (SQLSTATE 42702).
    #[error("{0}")]
    AmbiguousColumn(String),

    /// Several FROM entries of one query level match a qualifier (`table
    /// reference "t" is ambiguous`). Equivalent to PG `ambiguous_alias`
    /// (SQLSTATE 42P09).
    #[error("{0}")]
    AmbiguousAlias(String),

    /// Several function or operator overloads survived every resolution
    /// tiebreak (`operator is not unique`, `function … is not unique`).
    /// Equivalent to PG `ambiguous_function` (SQLSTATE 42725).
    #[error("{0}")]
    AmbiguousFunction(String),

    /// A schema object other than a relation/column/function/type is
    /// missing — a named window, the array type of a type, etc. Equivalent
    /// to PG `undefined_object` (SQLSTATE 42704).
    #[error("{0}")]
    UndefinedObject(String),

    /// A schema qualifier names no existing schema (`nosuchschema.f(1)`).
    /// Equivalent to PG `invalid_schema_name` (SQLSTATE 3F000).
    #[error("{0}")]
    UndefinedSchema(String),

    /// A construct PostgreSQL parses but deliberately doesn't implement
    /// (`DISTINCT is not implemented for window functions`, named
    /// arguments to an aggregate). Equivalent to PG `feature_not_supported`
    /// (SQLSTATE 0A000) — unlike [`Self::Unsupported`], which is the
    /// *analyzer* lacking support.
    #[error("{0}")]
    FeatureNotSupported(String),

    /// Two different explicit `COLLATE` collations meet in one expression.
    /// Equivalent to PG `collation_mismatch` (SQLSTATE 42P21).
    #[error("{0}")]
    CollationMismatch(String),

    /// An object of the wrong kind was used: a procedure called in an
    /// expression, `OVER` on a plain function, a window function without
    /// `OVER`. Equivalent to PG `wrong_object_type` (SQLSTATE 42809).
    #[error("{0}")]
    WrongObjectType(String),

    /// A GROUP BY / ORDER BY ordinal out of range, the SELECT DISTINCT
    /// ORDER BY rule, or a FROM column-alias list longer than the relation.
    /// Equivalent to PG `invalid_column_reference` (SQLSTATE 42P10).
    #[error("{0}")]
    InvalidColumnReference(String),

    /// A FROM-clause alias used more than once. Equivalent to PG
    /// `duplicate_alias` (SQLSTATE 42712).
    #[error("{0}")]
    DuplicateAlias(String),

    /// Construct-level type reconciliation failed: the `… types X and Y
    /// cannot be matched` family (CASE/COALESCE/UNION/ARRAY/JOIN USING),
    /// recursive-CTE column types, clause arguments of the wrong type
    /// (`argument of WHERE must be type boolean`). Equivalent to PG
    /// `datatype_mismatch` (SQLSTATE 42804).
    #[error("{0}")]
    DatatypeMismatch(String),

    /// A value that PG's coercion machinery can't convert to the type a
    /// construct settled on (`ARRAY could not convert type A to B`,
    /// `cannot cast behavior expression of type A to B`). Equivalent to PG
    /// `cannot_coerce` (SQLSTATE 42846).
    #[error("{0}")]
    CannotCoerce(String),

    /// Aggregate placement / grouping rules: aggregates not allowed in a
    /// clause, ungrouped column references, nested aggregates. Equivalent
    /// to PG `grouping_error` (SQLSTATE 42803).
    #[error("{0}")]
    GroupingError(String),

    /// Window-function placement rules (`window functions are not allowed
    /// in WHERE`). Equivalent to PG `windowing_error` (SQLSTATE 42P20).
    #[error("{0}")]
    WindowingError(String),

    /// A non-DEFAULT value written to a generated or `GENERATED ALWAYS`
    /// identity column. Equivalent to PG `generated_always` (SQLSTATE
    /// 428C9).
    #[error("{0}")]
    GeneratedAlways(String),

    /// The statement needs something the object doesn't have (a view that
    /// isn't automatically updatable). Equivalent to PG
    /// `object_not_in_prerequisite_state` (SQLSTATE 55000).
    #[error("{0}")]
    ObjectNotInPrerequisiteState(String),

    /// A definition that can't be used as it stands (rules that fire each
    /// other forever). Equivalent to PG `invalid_object_definition`
    /// (SQLSTATE 42P17).
    #[error("{0}")]
    InvalidObjectDefinition(String),

    /// Something even a superuser may not do (modify a system catalog
    /// without `allow_system_table_mods`). Equivalent to PG
    /// `insufficient_privilege` (SQLSTATE 42501).
    #[error("{0}")]
    InsufficientPrivilege(String),

    /// Semantic-analysis errors PostgreSQL classifies as `syntax_error`
    /// (SQLSTATE 42601) even though they aren't grammar failures: VALUES
    /// list arity, set-operation column counts.
    #[error("{0}")]
    SyntaxError(String),

    /// A malformed escape in a string constant (`E'\U0061'`). Equivalent to
    /// PG `invalid_escape_sequence` (SQLSTATE 22025).
    #[error("{0}")]
    InvalidEscapeSequence(String),

    /// A column name defined twice where names must be unique (a column
    /// definition list, an INSERT target list). Equivalent to PG
    /// `duplicate_column` (SQLSTATE 42701).
    #[error("{0}")]
    DuplicateColumn(String),

    /// A recursive CTE that violates PG's structural rules for recursion
    /// (`recursive reference to query "r" must not appear within an outer
    /// join`, …). Equivalent to PG `invalid_recursion` (SQLSTATE 42P19).
    #[error("{0}")]
    InvalidRecursion(String),

    /// A query PostgreSQL itself fails to prepare with `internal_error`
    /// (SQLSTATE XX000) — not a rule it documents, but the analyzer must
    /// still reject what the server rejects (e.g. implicitly coercing an
    /// `unknown`-typed field of an anonymous record).
    #[error("{0}")]
    PgInternalError(String),

    /// A type referenced in the query is not in the catalog. Equivalent to
    /// PG `undefined_object` (SQLSTATE 42704) when the lookup was by name,
    /// or surfaces an internal OID mismatch when the lookup was by OID.
    /// The payload carries the PG-verbatim wording (`type "x" does not
    /// exist`) plus any extra context appended by the caller.
    #[error("{0}")]
    UndefinedType(String),

    /// A function does not exist for the given argument types. Equivalent to
    /// PG `undefined_function` (SQLSTATE 42883). In PG the same SQLSTATE covers
    /// missing operators; here we keep operators in their own variant for
    /// clarity.
    #[error("{0}")]
    UndefinedFunction(String),

    /// An operator does not exist for the given operand types. Shares PG
    /// SQLSTATE 42883 with `UndefinedFunction`.
    #[error("{0}")]
    UndefinedOperator(String),

    /// The type of an expression could not be determined — a bare parameter
    /// no use of the query could type (`SELECT $1 IS NULL`, `ROW($1)`,
    /// `concat(name, $1)`). Equivalent to PG `indeterminate_datatype`
    /// (SQLSTATE 42P18). PG reports the *same wording* with a different
    /// code when the parameter's uses deduced conflicting types — see
    /// [`Self::AmbiguousParameter`]; both verified on PG 18.
    #[error("{0}")]
    IndeterminateType(String),

    /// A parameter with one use that locks it as untypable *and* another
    /// that deduces a concrete type — the deductions conflict
    /// (`SELECT $1 IS NULL, $1 = 1`). Same `could not determine data type
    /// of parameter $N` wording as [`Self::IndeterminateType`], but PG
    /// attaches `ambiguous_parameter` (SQLSTATE 42P08) on this path.
    #[error("{0}")]
    AmbiguousParameter(String),

    /// A type mismatch: an expression's type cannot be coerced to the expected
    /// type. Equivalent to PG `datatype_mismatch` (SQLSTATE 42804) or
    /// `cannot_coerce` (42846) depending on context.
    ///
    /// `context` carries the PG-verbatim message (and, after rendering, the
    /// full multi-line diagnostic); `actual`/`expected` are kept around so
    /// the proc macro can still introspect what was being coerced.
    #[error("{context}")]
    TypeMismatch {
        actual: String,
        expected: String,
        context: String,
    },

    /// The analyzer encountered an AST node or SQL feature it does not yet support.
    #[error("{0}")]
    Unsupported(String),

    /// The query violates PostgreSQL's placement rules for a construct
    /// (aggregate in WHERE, window function in WHERE, nested aggregates,
    /// INSERT/SELECT arity mismatch, etc.). Maps to a mix of PG SQLSTATEs —
    /// primarily `grouping_error` (42803) and `syntax_error` (42601) — that we
    /// don't yet split further.
    ///
    /// Display emits the payload verbatim (no `"invalid SQL: "` prefix) so
    /// the `pglite_sanity` mirror can match it against PG's wording.
    #[error("{0}")]
    Invalid(String),

    /// An untyped string literal's *content* is not valid input for the
    /// concrete type the context coerces it to (`'x'::int`,
    /// `WHERE int_col = 'x'`, …). PG runs the type's input function on such
    /// constants at parse-analysis time; this mirrors `invalid_text_
    /// representation` (22P02) and friends with PG's verbatim wording.
    ///
    /// Kept as its own variant (rather than folded into [`Self::Invalid`])
    /// because inference sites that *speculatively* re-walk an expression
    /// under a type goal — operator/CASE/COALESCE back-fills, whose other
    /// failures are deliberately swallowed — must still propagate this one.
    #[error("{0}")]
    InvalidLiteral(String),

    /// The parser reported a JOIN kind the analyzer does not recognize.
    /// Returned instead of silently falling back to INNER JOIN semantics,
    /// which would produce incorrect nullability.
    #[error("unsupported join type: {0}")]
    UnsupportedJoinType(i32),

    /// An analyzer invariant was violated — typically because a placeholder
    /// survived lexing but was not walked during type inference (e.g. it sat
    /// inside an AST node the analyzer does not yet traverse). Surfaced as an
    /// error instead of a panic so callers can report the offending SQL
    /// without crashing the macro host process.
    #[error("internal analyzer error: {0}")]
    Internal(String),

    /// JSON serialization/deserialization error.
    #[error("serde error: {0}")]
    Serde(#[from] serde_json::Error),

    /// IO error (reading/writing snapshot files).
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// SQLSTATE 2201W (`invalid_row_count_in_limit_clause`).
    #[error("{0}")]
    InvalidRowCountInLimitClause(String),

    /// SQLSTATE 54011 (`too_many_columns`).
    #[error("{0}")]
    TooManyColumns(String),

    /// SQLSTATE 54001 (`statement_too_complex`).
    #[error("{0}")]
    StatementTooComplex(String),

    /// SQLSTATE 54023 (`too_many_arguments`).
    #[error("{0}")]
    TooManyArguments(String),

    /// SQLSTATE 23514 (`check_violation`).
    #[error("{0}")]
    CheckViolation(String),
    /// SQLSTATE 44000 (`with_check_option_violation`).
    #[error("{0}")]
    WithCheckOptionViolation(String),
    /// SQLSTATE 22003 (`numeric_value_out_of_range`): a constant the
    /// planner folds overflows its type (`smallint out of range`,
    /// `numeric field overflow`).
    #[error("{0}")]
    NumericValueOutOfRange(String),

    /// SQLSTATE 22012 (`division_by_zero`).
    #[error("{0}")]
    DivisionByZero(String),

    /// Any other error a built-in function raises over constants, with its
    /// SQLSTATE (`22008`, `2201F`, …).
    #[error("{message}")]
    Evaluation { sqlstate: String, message: String },
}

/// A copy of the error: the planner's errors a subquery's output or a rule
/// action defers are raised wherever they are planned, maybe more than once.
impl Clone for AnalyzeError {
    fn clone(&self) -> Self {
        use AnalyzeError::*;
        match self {
            Lex(m) => Lex(m.clone()),
            Parse(m) => Parse(m.clone()),
            UndefinedTable(m) => UndefinedTable(m.clone()),
            UndefinedColumn(m) => UndefinedColumn(m.clone()),
            AmbiguousColumn(m) => AmbiguousColumn(m.clone()),
            AmbiguousAlias(m) => AmbiguousAlias(m.clone()),
            AmbiguousFunction(m) => AmbiguousFunction(m.clone()),
            UndefinedObject(m) => UndefinedObject(m.clone()),
            UndefinedSchema(m) => UndefinedSchema(m.clone()),
            FeatureNotSupported(m) => FeatureNotSupported(m.clone()),
            CollationMismatch(m) => CollationMismatch(m.clone()),
            WrongObjectType(m) => WrongObjectType(m.clone()),
            InvalidColumnReference(m) => InvalidColumnReference(m.clone()),
            DuplicateAlias(m) => DuplicateAlias(m.clone()),
            DatatypeMismatch(m) => DatatypeMismatch(m.clone()),
            CannotCoerce(m) => CannotCoerce(m.clone()),
            GroupingError(m) => GroupingError(m.clone()),
            WindowingError(m) => WindowingError(m.clone()),
            GeneratedAlways(m) => GeneratedAlways(m.clone()),
            ObjectNotInPrerequisiteState(m) => ObjectNotInPrerequisiteState(m.clone()),
            InvalidObjectDefinition(m) => InvalidObjectDefinition(m.clone()),
            InsufficientPrivilege(m) => InsufficientPrivilege(m.clone()),
            SyntaxError(m) => SyntaxError(m.clone()),
            InvalidEscapeSequence(m) => InvalidEscapeSequence(m.clone()),
            DuplicateColumn(m) => DuplicateColumn(m.clone()),
            InvalidRecursion(m) => InvalidRecursion(m.clone()),
            PgInternalError(m) => PgInternalError(m.clone()),
            UndefinedType(m) => UndefinedType(m.clone()),
            UndefinedFunction(m) => UndefinedFunction(m.clone()),
            UndefinedOperator(m) => UndefinedOperator(m.clone()),
            IndeterminateType(m) => IndeterminateType(m.clone()),
            AmbiguousParameter(m) => AmbiguousParameter(m.clone()),
            Unsupported(m) => Unsupported(m.clone()),
            Invalid(m) => Invalid(m.clone()),
            InvalidLiteral(m) => InvalidLiteral(m.clone()),
            Internal(m) => Internal(m.clone()),
            InvalidRowCountInLimitClause(m) => InvalidRowCountInLimitClause(m.clone()),
            TooManyColumns(m) => TooManyColumns(m.clone()),
            StatementTooComplex(m) => StatementTooComplex(m.clone()),
            TooManyArguments(m) => TooManyArguments(m.clone()),
            NumericValueOutOfRange(m) => NumericValueOutOfRange(m.clone()),
            CheckViolation(m) => CheckViolation(m.clone()),
            WithCheckOptionViolation(m) => WithCheckOptionViolation(m.clone()),
            DivisionByZero(m) => DivisionByZero(m.clone()),
            Evaluation { sqlstate, message } => Evaluation {
                sqlstate: sqlstate.clone(),
                message: message.clone(),
            },
            TypeMismatch {
                actual,
                expected,
                context,
            } => TypeMismatch {
                actual: actual.clone(),
                expected: expected.clone(),
                context: context.clone(),
            },
            UnsupportedJoinType(k) => UnsupportedJoinType(*k),
            Serde(e) => Serde(<serde_json::Error as serde::de::Error>::custom(e)),
            Io(e) => Io(std::io::Error::new(e.kind(), e.to_string())),
        }
    }
}

impl AnalyzeError {
    /// The SQLSTATE PostgreSQL attaches to the error class this variant
    /// represents — a pure variant → code mapping, with no inspection of
    /// the message payload.
    ///
    /// Returns `None` for variants that span several PG codes
    /// ([`Self::Invalid`], [`Self::InvalidLiteral`] — 22P02/22003/0A000
    /// depending on the input function, [`Self::TypeMismatch`] —
    /// 42804/42846 depending on context) and for purely internal failures.
    /// The `pg_sanity` oracle compares this against the live server's
    /// `DbError::code()` whenever it is `Some`.
    ///
    /// Only that oracle and the `pgmsg` unit tests consult it, so a plain
    /// build legitimately has no caller.
    #[cfg_attr(not(any(test, feature = "pg_sanity")), allow(dead_code))]
    pub(crate) fn sqlstate(&self) -> Option<&str> {
        use AnalyzeError::*;
        match self {
            Lex(_) | Parse(_) | SyntaxError(_) => Some("42601"),
            InvalidEscapeSequence(_) => Some("22025"),
            UndefinedTable(_) => Some("42P01"),
            UndefinedColumn(_) => Some("42703"),
            AmbiguousColumn(_) => Some("42702"),
            AmbiguousAlias(_) => Some("42P09"),
            UndefinedType(_) | UndefinedObject(_) => Some("42704"),
            UndefinedSchema(_) => Some("3F000"),
            FeatureNotSupported(_) => Some("0A000"),
            DuplicateColumn(_) => Some("42701"),
            InvalidRecursion(_) => Some("42P19"),
            PgInternalError(_) => Some("XX000"),
            CollationMismatch(_) => Some("42P21"),
            UndefinedFunction(_) | UndefinedOperator(_) => Some("42883"),
            AmbiguousFunction(_) => Some("42725"),
            WrongObjectType(_) => Some("42809"),
            IndeterminateType(_) => Some("42P18"),
            AmbiguousParameter(_) => Some("42P08"),
            InvalidColumnReference(_) => Some("42P10"),
            DuplicateAlias(_) => Some("42712"),
            DatatypeMismatch(_) => Some("42804"),
            CannotCoerce(_) => Some("42846"),
            GroupingError(_) => Some("42803"),
            WindowingError(_) => Some("42P20"),
            GeneratedAlways(_) => Some("428C9"),
            ObjectNotInPrerequisiteState(_) => Some("55000"),
            InvalidObjectDefinition(_) => Some("42P17"),
            InsufficientPrivilege(_) => Some("42501"),
            InvalidRowCountInLimitClause(_) => Some("2201W"),
            TooManyColumns(_) => Some("54011"),
            StatementTooComplex(_) => Some("54001"),
            TooManyArguments(_) => Some("54023"),
            CheckViolation(_) => Some("23514"),
            WithCheckOptionViolation(_) => Some("44000"),
            NumericValueOutOfRange(_) => Some("22003"),
            DivisionByZero(_) => Some("22012"),
            Evaluation { sqlstate, .. } => Some(sqlstate),
            TypeMismatch { .. }
            | Invalid(_)
            | InvalidLiteral(_)
            | Unsupported(_)
            | UnsupportedJoinType(_)
            | Internal(_)
            | Serde(_)
            | Io(_) => None,
        }
    }
}

impl From<LexError> for AnalyzeError {
    fn from(err: LexError) -> Self {
        AnalyzeError::Lex(err.to_string())
    }
}

// ─── Internal error type with span information ─────────────────────────────
//
// `AnalyzeError` (public) carries the final rendered string per variant —
// what `Display` produces and what users (and `pg_sanity`) see. During
// analysis we use `RawError` instead, which keeps the structured location
// info (`primary_span`, `labels`, `hint`) alongside the original message.
//
// The public boundary in `PgCatalog::analyze` is the single place that
// resolves a `RawError` into a fully-rendered `AnalyzeError`, given the
// original SQL and the lexer's offset map.

/// A byte range in the **post-lex** SQL. Translated to the original SQL via
/// [`crate::param::LexOutput::original_span`] when rendering diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceSpan {
    pub start: usize,
    pub end: usize,
}

/// Bundle of references threaded through analyzer functions on the migrated
/// hot path so that `RawError`s built mid-analysis can be rendered into the
/// final multi-line `AnalyzeError` without reaching back up to the barrier.
///
/// `sql_original` is the SQL exactly as the user wrote it (what shows up in
/// the snippet); `lex_output` maps post-lex byte offsets (what
/// `typedpg_pg_query`/AST `location` fields refer to) back to the original.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DiagContext<'a> {
    pub sql_original: &'a str,
    pub lex_output: &'a crate::param::LexOutput,
    /// Capture mode (see [`DiagContextGuard::capture`]): errors keep their
    /// plain message and their diagnostic is recorded for the caller.
    pub capture: bool,
}

impl<'a> DiagContext<'a> {
    /// Render the given raw error into an `AnalyzeError` using this context.
    fn render(&self, raw: RawError) -> AnalyzeError {
        raw.into_analyze(self.sql_original, self.lex_output)
    }
}

// ─── Thread-local diagnostic context ───────────────────────────────────────
//
// The public boundary in `PgCatalog::analyze` installs a `DiagContext` via
// `DiagContextGuard::install` before running the static analyzer. Sites
// deep in the analyzer that want to render a rich diagnostic call
// `RawError::finalize_implicit()`, which reads the context from TLS.
//
// The guard is RAII: dropping it clears the slot. Reentrant installs stack
// (saved/restored on drop). Threading explicit context through the dozens
// of analyzer functions would touch far more code for the same effect;
// pinning the lifetimes via raw pointers + a guard keeps the API surface
// small and the cost paid only at the boundary.

use std::cell::RefCell;

struct DiagSlot {
    /// `None` for a barrier: the analysis below it works on another text.
    ptrs: Option<(*const str, *const crate::param::LexOutput)>,
    capture: bool,
}

thread_local! {
    static DIAG_TLS: RefCell<Vec<DiagSlot>> = const { RefCell::new(Vec::new()) };
    /// The diagnostic of the last error finalized under a capture-mode
    /// context.
    static CAPTURED: RefCell<Option<CapturedDiagnostic>> = const { RefCell::new(None) };
    /// The last error rendered without a location: its diagnostic and the
    /// text it rendered to, so [`with_fallback_span`] can recognize it and
    /// render it again with one.
    static LAST_UNLOCATED: RefCell<Option<(String, CapturedDiagnostic)>> =
        const { RefCell::new(None) };
}

/// Give `err` the location `span()` when it has none.
///
/// Errors are rendered where they are raised, and many sites can't tell
/// where in the SQL they are (a catalog rule checked deep in resolution).
/// An outer caller that knows which expression it was analyzing — PG's
/// errors mostly point at one — wraps the result: an error that came out
/// with no location (one finalized without a span, or a variant built
/// directly) is rendered again pointing at the expression; one that has a
/// location is left alone, so the innermost caller's span wins.
pub(crate) fn with_fallback_span(
    err: AnalyzeError,
    span: impl FnOnce() -> Option<SourceSpan>,
) -> AnalyzeError {
    with_diag_ctx(|ctx| {
        let Some(ctx) = ctx else {
            return err;
        };
        let rendered = err.to_string();
        if ctx.capture {
            // Locate the captured diagnostic, if it is this error's and
            // has no location yet; an error built directly gets one.
            CAPTURED.with(|slot| {
                let mut slot = slot.borrow_mut();
                match slot.as_mut() {
                    Some(c) if c.pg_message == rendered => {
                        if c.primary.is_none() {
                            c.primary = span().map(|s| DiagnosticLabel::new(s, ""));
                        }
                    }
                    _ => {
                        *slot = Some(CapturedDiagnostic {
                            pg_message: rendered,
                            primary: span().map(|s| DiagnosticLabel::new(s, "")),
                            secondaries: Vec::new(),
                            hint: None,
                            notes: Vec::new(),
                        });
                    }
                }
            });
            return err;
        }
        let stored = LAST_UNLOCATED.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|(text, _)| *text == rendered)
                .map(|(_, diag)| diag.clone())
        });
        let diag = match stored {
            Some(diag) => diag,
            // Built directly, never rendered: a bare message.
            None if !rendered.contains('\n') => CapturedDiagnostic {
                pg_message: rendered,
                primary: None,
                secondaries: Vec::new(),
                hint: None,
                notes: Vec::new(),
            },
            None => return err,
        };
        let Some(span) = span() else {
            return err;
        };
        let raw = RawError {
            kind: replace_message(err, diag.pg_message.clone()),
            primary: Some(DiagnosticLabel::new(span, "")),
            secondaries: diag.secondaries,
            hint: diag.hint,
            notes: diag.notes,
        };
        ctx.render(raw)
    })
}

/// What an error finalized in capture mode had besides its message: its
/// labels (spans in the coordinates of the capturing context's SQL), hint
/// and notes.
#[derive(Debug, Clone)]
pub(crate) struct CapturedDiagnostic {
    /// The PG-verbatim message the error carries.
    pub pg_message: String,
    pub primary: Option<DiagnosticLabel>,
    pub secondaries: Vec<DiagnosticLabel>,
    pub hint: Option<String>,
    pub notes: Vec<String>,
}

/// Run an attempt whose errors the caller may discard: when `f` gives up
/// (`None`), the diagnostics recorded by any error it finalized are
/// dropped, so the error the caller reports instead keeps its own.
pub(crate) fn speculative<R>(f: impl FnOnce() -> Option<R>) -> Option<R> {
    let captured = CAPTURED.with(|c| c.borrow().clone());
    let unlocated = LAST_UNLOCATED.with(|c| c.borrow().clone());
    let out = f();
    if out.is_none() {
        CAPTURED.with(|c| *c.borrow_mut() = captured);
        LAST_UNLOCATED.with(|c| *c.borrow_mut() = unlocated);
    }
    out
}

/// Take the diagnostic recorded by the last error finalized in capture
/// mode, clearing it.
pub(crate) fn take_captured() -> Option<CapturedDiagnostic> {
    CAPTURED.with(|c| c.borrow_mut().take())
}

/// RAII guard that installs a [`DiagContext`] into thread-local storage and
/// pops it on drop. The guard borrows `sql` and `lex_output` for its
/// lifetime; the analyzer's `?` chains must complete before the guard is
/// dropped (which they do, because `analyze_static` runs synchronously).
pub(crate) struct DiagContextGuard<'a> {
    _marker: std::marker::PhantomData<(&'a str, &'a crate::param::LexOutput)>,
}

impl<'a> DiagContextGuard<'a> {
    pub(crate) fn install(sql: &'a str, lex_output: &'a crate::param::LexOutput) -> Self {
        Self::push(DiagSlot {
            ptrs: Some((sql as *const str, lex_output as *const _)),
            capture: false,
        })
    }

    /// Install a context in capture mode: errors finalized under it keep
    /// their plain PG message (as with no context), and their spans, hint
    /// and notes are recorded for [`take_captured`] instead of rendered.
    /// The DDL interpreter uses it to locate an error in a migration file
    /// without changing the messages its statements produce.
    pub(crate) fn capture(sql: &'a str, lex_output: &'a crate::param::LexOutput) -> Self {
        Self::push(DiagSlot {
            ptrs: Some((sql as *const str, lex_output as *const _)),
            capture: true,
        })
    }

    /// Hide the installed context from the analysis run under this guard:
    /// it works on a tree parsed from some other text (a function body
    /// given as a string, an extension script), whose locations the
    /// context's SQL can't resolve.
    pub(crate) fn barrier() -> Self {
        Self::push(DiagSlot {
            ptrs: None,
            capture: false,
        })
    }

    fn push(slot: DiagSlot) -> Self {
        DIAG_TLS.with(|tls| tls.borrow_mut().push(slot));
        Self {
            _marker: std::marker::PhantomData,
        }
    }
}

impl Drop for DiagContextGuard<'_> {
    fn drop(&mut self) {
        DIAG_TLS.with(|tls| {
            tls.borrow_mut().pop();
        });
    }
}

/// Whether the analysis runs under a [`DiagContextGuard::barrier`]: it
/// works on a tree parsed from another text than the installed context's.
pub(crate) fn in_other_text() -> bool {
    DIAG_TLS.with(|tls| tls.borrow().last().is_some_and(|slot| slot.ptrs.is_none()))
}

/// Run `f` with the topmost `DiagContext` from TLS, or `None` if none is
/// installed. The borrow guarantees the pointers in TLS are still valid.
fn with_diag_ctx<R>(f: impl FnOnce(Option<DiagContext>) -> R) -> R {
    DIAG_TLS.with(|tls| {
        let slots = tls.borrow();
        match slots.last() {
            Some(DiagSlot {
                ptrs: Some((sql_ptr, lex_ptr)),
                capture,
            }) => {
                // SAFETY: the pointers are valid for the lifetime of the
                // `DiagContextGuard` that installed them; the guard is on a
                // stack frame strictly outer to this call (the analyzer is
                // synchronous), so the borrow here is sound.
                let ctx = unsafe {
                    DiagContext {
                        sql_original: &**sql_ptr,
                        lex_output: &**lex_ptr,
                        capture: *capture,
                    }
                };
                f(Some(ctx))
            }
            _ => f(None),
        }
    })
}

impl SourceSpan {
    pub(crate) fn new(start: usize, end: usize) -> Self {
        debug_assert!(end >= start, "SourceSpan: end < start");
        Self { start, end }
    }

    /// Build a span starting at `start` and covering a qualified name
    /// (`schema.relation`, with optional double-quoted identifiers).
    ///
    /// `sql` is the post-lex SQL (the same coordinate space `RangeVar.location`
    /// uses). Returns `None` if `start` is past end-of-input or doesn't begin
    /// with an identifier character.
    fn at_qualified_name(sql: &str, start: usize) -> Option<Self> {
        let end = scan_qualified_name(sql.as_bytes(), start)?;
        Some(Self::new(start, end))
    }

    /// Build a span at `start` covering a single SQL identifier (no schema
    /// qualifier — unlike [`Self::at_qualified_name`]). Used when the AST
    /// node's `location` points at a bare token.
    #[allow(dead_code)] // infra reserved for variants not yet migrated
    pub(crate) fn at_token(sql: &str, start: usize) -> Option<Self> {
        let end = scan_identifier(sql.as_bytes(), start)?;
        Some(Self::new(start, end))
    }

    /// Build a span of exactly `len` bytes starting at `start`. Useful when
    /// the offending token has a known length (e.g. an operator symbol).
    pub(crate) fn at_length(start: usize, len: usize) -> Self {
        Self::new(start, start + len)
    }

    /// Build a span at the offset of a 1-character anchor — used as a
    /// last-resort fallback when the analyzer only has a `location` and
    /// can't determine the real token boundary.
    pub(crate) fn one_char_at(start: usize) -> Self {
        Self::new(start, start + 1)
    }

    /// The span of a grammar error PG positioned at byte `position` of
    /// `sql`: the token its message quotes (`syntax error at or near
    /// "WHERE"`) when the text there spells it, one character otherwise
    /// (`at end of input` points just past the last one).
    pub(crate) fn syntax_error_at(sql: &str, position: usize, message: &str) -> Self {
        let near = message
            .split_once(" at or near \"")
            .and_then(|(_, rest)| rest.strip_suffix('"'))
            .filter(|token| !token.is_empty());
        match near {
            Some(token) if sql.get(position..).is_some_and(|s| s.starts_with(token)) => {
                Self::at_length(position, token.len())
            }
            _ => Self::one_char_at(position),
        }
    }

    /// Convert a `typedpg_pg_query` AST `location` (i32; -1 means absent) into a
    /// caret-only span. Returns `None` when the location is unset.
    pub(crate) fn from_location(location: i32) -> Option<Self> {
        if location < 0 {
            None
        } else {
            Some(Self::one_char_at(location as usize))
        }
    }

    /// Build a span at `location` covering the qualified identifier that
    /// starts there, by reading the post-lex SQL from the thread-local
    /// `DiagContext`. Returns `None` if the location is unset or no
    /// diagnostic context is installed.
    ///
    /// Used as the canonical way to turn an AST node's `location` into a
    /// caret span of the right width — every site that builds an error
    /// from an AST node should funnel through here so callers stay
    /// short and the spans stay consistent.
    pub(crate) fn from_node_qname(location: i32) -> Option<Self> {
        if location < 0 {
            return None;
        }
        with_diag_ctx(|ctx| {
            ctx.and_then(|c| Self::at_qualified_name(&c.lex_output.sql, location as usize))
        })
    }

    /// Like [`Self::from_node_qname`], but accepts numeric literals and
    /// quoted strings in addition to identifiers. Used for expression-level
    /// markers (TypeMismatch, IndeterminateType, …) where the AST node may
    /// be an `AConst` (`42`, `'hi'`, `true`), not necessarily an identifier.
    pub(crate) fn from_node_token(location: i32) -> Option<Self> {
        if location < 0 {
            return None;
        }
        with_diag_ctx(|ctx| {
            ctx.and_then(|c| {
                let bytes = c.lex_output.sql.as_bytes();
                let start = location as usize;
                let end = scan_value_token(bytes, start)?;
                Some(Self::new(start, end))
            })
        })
    }
}

/// The kind of a parse-tree node, as the parser names it (`RangeTableFunc`,
/// `XmlSerialize`): for "typedpg does not support … yet" messages, which
/// must not dump the node.
pub(crate) fn node_kind(node: &typedpg_pg_query::ast::Node) -> String {
    // The `Debug` rendering starts with the variant's name.
    let debug = format!("{node:?}");
    debug
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// A statement's name for messages: its command tag (`CREATE
/// TABLESPACE`), or its node kind when the tag table has none.
pub(crate) fn statement_name(stmt: &typedpg_pg_query::ast::Node) -> String {
    match crate::ddl::cmdtag::command_tag(stmt) {
        "???" => node_kind(stmt),
        tag => tag.to_owned(),
    }
}

/// The span of a statement's first token, for errors about the whole
/// statement.
pub(crate) fn statement_span() -> Option<SourceSpan> {
    with_diag_ctx(|ctx| {
        let sql = &ctx?.lex_output.sql;
        let start = sql.len() - sql.trim_start().len();
        SourceSpan::at_token(sql, start)
    })
}

/// How the user wrote positional parameter `$num`: `` `$email` `` for a
/// named parameter, `` `email` of `$..rows` `` for a spread field. `None`
/// when no `sql!` template is being analyzed or the parameter was written
/// positionally.
pub(crate) fn param_written_as(num: i32) -> Option<String> {
    let index = usize::try_from(num).ok()?.checked_sub(1)?;
    with_diag_ctx(|ctx| {
        let lex = ctx?.lex_output;
        if let Some(p) = lex.params.get(index) {
            return (!p.name.starts_with(|c: char| c.is_ascii_digit()))
                .then(|| format!("`${}`", p.name));
        }
        let mut rest = index - lex.params.len();
        for spread in &lex.spreads {
            let Some(fields) = spread.fields.as_deref() else {
                // A list spread: one placeholder, its element.
                if rest == 0 {
                    return Some(format!("`$..{}`", spread.name));
                }
                rest -= 1;
                continue;
            };
            if let Some(f) = fields.get(rest) {
                return Some(format!("`{}` of `$..{}`", f.name, spread.name));
            }
            rest -= fields.len();
        }
        None
    })
}

/// The span of the first occurrence of positional parameter `$num` in the
/// SQL being analyzed — the placeholder the lexer wrote for a named one,
/// which renders as the user's `$name` (or the spread it expands).
pub(crate) fn param_span(num: i32) -> Option<SourceSpan> {
    let token = format!("${num}");
    with_diag_ctx(|ctx| {
        let sql = &ctx?.lex_output.sql;
        let bytes = sql.as_bytes();
        let mut from = 0;
        while let Some(found) = sql[from..].find(&token) {
            let at = from + found;
            let end = at + token.len();
            if !bytes.get(end).is_some_and(u8::is_ascii_digit) {
                return Some(SourceSpan::new(at, end));
            }
            from = end;
        }
        None
    })
}

/// `message` (PG's, naming `$num`) with how the user wrote the parameter
/// appended: `could not determine data type of parameter $2 (`$email`)`.
pub(crate) fn naming_param(message: String, num: i32) -> String {
    match param_written_as(num) {
        Some(written) => format!("{message} ({written})"),
        None => message,
    }
}

/// Extract the `location` byte offset (post-lex SQL) from any AST node
/// variant that carries one. Returns `None` for nodes without location
/// info (e.g. `BoolExpr` — `typedpg_pg_query` doesn't track its position).
pub(crate) fn node_location(node: Option<&typedpg_pg_query::ast::Node>) -> Option<i32> {
    use typedpg_pg_query::ast::Node;
    let inner = node?;
    let loc = match inner {
        Node::ColumnRef(n) => n.location,
        Node::AConst(n) => n.location,
        Node::AExpr(n) => n.location,
        Node::FuncCall(n) => n.location,
        Node::TypeCast(n) => n.location,
        Node::ParamRef(n) => n.location,
        Node::AArrayExpr(n) => n.location,
        Node::ResTarget(n) => n.location,
        Node::RangeVar(n) => n.location,
        Node::CaseExpr(n) => n.location,
        Node::SubLink(n) => n.location,
        Node::TypeName(n) => n.location,
        Node::NamedArgExpr(n) => n.location,
        _ => return None,
    };
    if loc < 0 { None } else { Some(loc) }
}

/// The span PG's `exprLocation` would put an error about expression
/// `node` at: its leftmost token — for `'x'::text` the literal, not the
/// `::` the cast's own location points at; for `a + b`, `a`. A `ResTarget`
/// stands for its value. `None` when no part of it has a location.
pub(crate) fn expr_span(node: Option<&typedpg_pg_query::ast::Node>) -> Option<SourceSpan> {
    use typedpg_pg_query::ast::Node;
    let leftmost = match node? {
        Node::TypeCast(tc) => expr_span(tc.arg.as_ref()),
        Node::AExpr(e) => expr_span(e.lexpr.as_ref()),
        Node::ResTarget(rt) => expr_span(rt.val.as_ref()),
        _ => None,
    };
    leftmost.or_else(|| {
        let loc = node_location(node)?;
        SourceSpan::from_node_token(loc).or_else(|| SourceSpan::from_location(loc))
    })
}

/// Scan whatever token starts at `start` — qualified identifier, numeric
/// literal, single-quoted string, or boolean/keyword identifier. Returns
/// the exclusive end byte offset, or `None` if `start` doesn't begin a
/// recognizable token.
///
/// Used by [`SourceSpan::from_node_token`] to size carets on expression
/// nodes where the underlying token type isn't known statically (e.g.
/// `AConst`, which carries `42`, `'hi'`, or `true` indistinguishably from
/// the analyzer's point of view).
fn scan_value_token(bytes: &[u8], start: usize) -> Option<usize> {
    if start >= bytes.len() {
        return None;
    }
    let b = bytes[start];
    // A positional parameter: `$` and its number.
    if b == b'$' && bytes.get(start + 1).is_some_and(u8::is_ascii_digit) {
        let digits = bytes[start + 1..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        return Some(start + 1 + digits);
    }
    // Single-quoted string literal, with `''` escape.
    if b == b'\'' {
        let mut i = start + 1;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                } else {
                    return Some(i + 1);
                }
            } else {
                i += 1;
            }
        }
        // Unterminated — fall back to end-of-input.
        return Some(bytes.len());
    }
    // Numeric literal — optionally signed, decimal point, scientific notation.
    let is_sign_with_digit =
        (b == b'-' || b == b'+') && start + 1 < bytes.len() && bytes[start + 1].is_ascii_digit();
    if b.is_ascii_digit() || is_sign_with_digit {
        let mut i = start + 1;
        while i < bytes.len() {
            let c = bytes[i];
            if c.is_ascii_digit() || c == b'.' || c == b'_' {
                i += 1;
            } else if c == b'e' || c == b'E' {
                i += 1;
                // Optional sign after exponent.
                if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                    i += 1;
                }
            } else {
                break;
            }
        }
        return Some(i);
    }
    // Identifier (possibly qualified).
    scan_qualified_name(bytes, start)
}

/// Scan a (possibly schema-qualified) identifier starting at `start`.
/// Returns the exclusive end byte offset.
fn scan_qualified_name(bytes: &[u8], start: usize) -> Option<usize> {
    let after_first = scan_identifier(bytes, start)?;
    // Optional `.<identifier>` after the first identifier.
    if after_first < bytes.len()
        && bytes[after_first] == b'.'
        && let Some(after_second) = scan_identifier(bytes, after_first + 1)
    {
        return Some(after_second);
    }
    Some(after_first)
}

/// Scan a single SQL identifier (quoted or unquoted) starting at `start`.
fn scan_identifier(bytes: &[u8], start: usize) -> Option<usize> {
    if start >= bytes.len() {
        return None;
    }
    if bytes[start] == b'"' {
        // Quoted: read until matching `"`, accepting `""` as escape.
        let mut i = start + 1;
        while i < bytes.len() {
            if bytes[i] == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                } else {
                    return Some(i + 1);
                }
            } else {
                i += 1;
            }
        }
        // Unterminated quoted identifier — fall back to whole tail.
        Some(bytes.len())
    } else if is_ident_start(bytes[start]) {
        let mut i = start + 1;
        while i < bytes.len() && is_ident_cont(bytes[i]) {
            i += 1;
        }
        Some(i)
    } else {
        None
    }
}

/// PG's identifier characters (`scan.l`'s `ident_start` / `ident_cont`): a
/// letter — ASCII or any high-bit one — or an underscore, plus a digit and
/// a `$` for the continuation.
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// A span attached to an error, with an optional short label rendered next
/// to its caret. Used both for the primary location of an error and for
/// secondary spans that point at related sites (e.g. the two sides of a
/// type mismatch).
///
/// The `message` may be empty: a caret with no label still gives the
/// renderer enough info to underline the token.
#[derive(Debug, Clone)]
pub(crate) struct DiagnosticLabel {
    pub span: SourceSpan,
    pub message: String,
}

impl DiagnosticLabel {
    pub(crate) fn new(span: SourceSpan, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
        }
    }
}

/// Internal counterpart of [`AnalyzeError`] carrying structured location info.
///
/// Funções privadas do analyzer retornam `Result<_, RawError>` (no caminho
/// migrado). Cada site constrói o `kind` (com a mensagem PG-verbatim na
/// string da variante), opcionalmente anexa um `primary` apontando a
/// localização do erro, `secondaries` para contexto adicional, e `hint`.
/// A barreira pública chama [`RawError::into_analyze`] para renderizar a
/// string final.
#[derive(Debug)]
pub(crate) struct RawError {
    pub kind: AnalyzeError,
    /// The primary location of the error. Its `message` is the short label
    /// drawn beneath the caret (e.g. `relation does not exist`); may be empty.
    pub primary: Option<DiagnosticLabel>,
    /// Additional locations relevant to the diagnostic (e.g. the other side
    /// of a type mismatch).
    pub secondaries: Vec<DiagnosticLabel>,
    /// One-line hint rendered as `help: ...`.
    pub hint: Option<String>,
    /// Further context rendered as `note: ...` after the hint — e.g. the
    /// overloads a call could have meant. May span several lines.
    pub notes: Vec<String>,
}

impl RawError {
    /// Build a `RawError` from any existing `AnalyzeError`-convertible source,
    /// with no span information attached. Used by `?` for `LexError`,
    /// `std::io::Error`, `serde_json::Error`, and direct constructions of
    /// variants we have not migrated yet.
    fn passthrough(e: AnalyzeError) -> Self {
        Self {
            kind: e,
            primary: None,
            secondaries: Vec::new(),
            notes: Vec::new(),
            hint: None,
        }
    }

    /// Build a raw error around an already-constructed [`AnalyzeError`] —
    /// used by the `pgmsg` constructors, which pick the variant carrying
    /// the right SQLSTATE for each wording. The caret label starts empty;
    /// chain [`Self::with_primary_label`] to set one.
    pub(crate) fn new(kind: AnalyzeError, span: Option<SourceSpan>, hint: Option<String>) -> Self {
        let primary = span.map(|s| DiagnosticLabel::new(s, ""));
        Self {
            kind,
            primary,
            secondaries: Vec::new(),
            notes: Vec::new(),
            hint,
        }
    }

    /// Construct an `UndefinedTable` raw error with optional span and hint.
    /// `qualified` is the relation name as the user wrote it
    /// (`schema.name` when qualified, bare `name` otherwise) — PG's error
    /// message keeps the schema prefix, so we must too for the prefix check.
    pub(crate) fn undefined_table(
        qualified: &str,
        span: Option<SourceSpan>,
        hint: Option<String>,
    ) -> Self {
        let primary = span.map(|s| DiagnosticLabel::new(s, "relation does not exist"));
        Self {
            kind: AnalyzeError::UndefinedTable(format!("relation \"{qualified}\" does not exist")),
            primary,
            secondaries: Vec::new(),
            notes: Vec::new(),
            hint,
        }
    }

    // ── Constructors for the other AnalyzeError variants ───────────────────
    //
    // All follow the same pattern: the PG-verbatim message (which the
    // `pg_sanity` prefix check sees) lives in the variant's payload string,
    // and `primary` carries the caret label rendered beneath the snippet.
    // Hints are optional and free-form, rendered as `= help: ...` below the
    // snippet.

    /// Build an `UndefinedColumn` raw error. `message` is the PG-verbatim
    /// first line (e.g. `column "x" does not exist` or
    /// `column "x" of relation "t" does not exist`).
    pub(crate) fn undefined_column(
        message: String,
        span: Option<SourceSpan>,
        hint: Option<String>,
    ) -> Self {
        let primary = span.map(|s| DiagnosticLabel::new(s, "column does not exist"));
        Self {
            kind: AnalyzeError::UndefinedColumn(message),
            primary,
            secondaries: Vec::new(),
            notes: Vec::new(),
            hint,
        }
    }

    /// Build an `UndefinedFunction` raw error. `message` is the PG-verbatim
    /// first line (e.g. `function foo(text) does not exist`).
    pub(crate) fn undefined_function(
        message: String,
        span: Option<SourceSpan>,
        hint: Option<String>,
    ) -> Self {
        let primary = span.map(|s| DiagnosticLabel::new(s, "function does not exist"));
        Self {
            kind: AnalyzeError::UndefinedFunction(message),
            primary,
            secondaries: Vec::new(),
            notes: Vec::new(),
            hint,
        }
    }

    /// Build an `UndefinedOperator` raw error.
    pub(crate) fn undefined_operator(
        message: String,
        span: Option<SourceSpan>,
        hint: Option<String>,
    ) -> Self {
        let primary = span.map(|s| DiagnosticLabel::new(s, "operator does not exist"));
        Self {
            kind: AnalyzeError::UndefinedOperator(message),
            primary,
            secondaries: Vec::new(),
            notes: Vec::new(),
            hint,
        }
    }

    /// Build a `TypeMismatch` raw error. Two labels point at both sides
    /// of the mismatch: `primary` on the offending expression, `secondary`
    /// on whatever sets the expectation (column being assigned, expression
    /// on the other side of a comparison, etc.).
    #[allow(clippy::too_many_arguments)] // builder for a structured diagnostic
    pub(crate) fn type_mismatch(
        actual: String,
        expected: String,
        actual_pg: &str,
        expected_pg: &str,
        context: String,
        primary_span: Option<SourceSpan>,
        secondary: Option<DiagnosticLabel>,
        hint: Option<String>,
    ) -> Self {
        let primary = primary_span
            .map(|s| DiagnosticLabel::new(s, format!("expected {expected_pg}, found {actual_pg}")));
        let secondaries = secondary.into_iter().collect();
        Self {
            kind: AnalyzeError::TypeMismatch {
                actual,
                expected,
                context,
            },
            primary,
            secondaries,
            notes: Vec::new(),
            hint,
        }
    }

    /// Build an `Invalid` raw error (placement rules, arity mismatches,
    /// constraint references that don't exist, etc.).
    pub(crate) fn invalid(message: String, span: Option<SourceSpan>, hint: Option<String>) -> Self {
        let primary = span.map(|s| DiagnosticLabel::new(s, ""));
        Self {
            kind: AnalyzeError::Invalid(message),
            primary,
            secondaries: Vec::new(),
            notes: Vec::new(),
            hint,
        }
    }

    /// Build an `InvalidLiteral` raw error (a string literal whose content
    /// fails the target type's input function at parse time).
    pub(crate) fn invalid_literal(message: String, span: Option<SourceSpan>) -> Self {
        let primary = span.map(|s| DiagnosticLabel::new(s, "this literal"));
        Self {
            kind: AnalyzeError::InvalidLiteral(message),
            primary,
            secondaries: Vec::new(),
            notes: Vec::new(),
            hint: None,
        }
    }

    /// Build an `Unsupported` raw error.
    pub(crate) fn unsupported(
        message: String,
        span: Option<SourceSpan>,
        hint: Option<String>,
    ) -> Self {
        let primary = span.map(|s| DiagnosticLabel::new(s, "unsupported construct"));
        Self {
            kind: AnalyzeError::Unsupported(message),
            primary,
            secondaries: Vec::new(),
            notes: Vec::new(),
            hint,
        }
    }

    /// Build a `Lex` raw error. The lexer's own errors already carry a
    /// `position`; this wraps the text + position into a label.
    pub(crate) fn lex(message: String, span: Option<SourceSpan>) -> Self {
        let primary = span.map(|s| DiagnosticLabel::new(s, ""));
        Self {
            kind: AnalyzeError::Lex(message),
            primary,
            secondaries: Vec::new(),
            notes: Vec::new(),
            hint: None,
        }
    }

    /// Set the text rendered next to the primary caret (`╰─ <message>`).
    /// No-op when the error has no primary span (e.g. no source location was
    /// available). Builder-style.
    pub(crate) fn with_primary_label(mut self, message: impl Into<String>) -> Self {
        if let Some(p) = self.primary.as_mut() {
            p.message = message.into();
        }
        self
    }

    /// Append a `note: ...` line. Builder-style.
    pub(crate) fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    /// Attach a secondary label to the error. Returns `self` builder-style.
    #[allow(dead_code)] // infra reserved for diagnostics that need multiple labels
    pub(crate) fn with_secondary(mut self, label: DiagnosticLabel) -> Self {
        self.secondaries.push(label);
        self
    }

    /// The PG-verbatim first line of the diagnostic. Always identical to what
    /// PostgreSQL would emit for the same error.
    pub(crate) fn pg_message(&self) -> String {
        self.kind.to_string()
    }

    /// Render using an optional context. When `ctx` is `None`, no snippet or
    /// hint is rendered and the variant is returned as-is.
    fn finalize(self, ctx: Option<DiagContext>) -> AnalyzeError {
        match ctx {
            Some(c) if c.capture => {
                let captured = CapturedDiagnostic {
                    pg_message: self.pg_message(),
                    primary: self.primary,
                    secondaries: self.secondaries,
                    hint: self.hint,
                    notes: self.notes,
                };
                CAPTURED.with(|slot| *slot.borrow_mut() = Some(captured));
                self.kind
            }
            Some(c) if self.primary.is_none() && self.secondaries.is_empty() => {
                // Rendered without a location: remember it, for an outer
                // caller to locate (`with_fallback_span`).
                let diag = CapturedDiagnostic {
                    pg_message: self.pg_message(),
                    primary: None,
                    secondaries: Vec::new(),
                    hint: self.hint.clone(),
                    notes: self.notes.clone(),
                };
                let rendered = c.render(self);
                LAST_UNLOCATED.with(|slot| *slot.borrow_mut() = Some((rendered.to_string(), diag)));
                rendered
            }
            Some(c) => c.render(self),
            None => self.kind,
        }
    }

    /// Render using the `DiagContext` installed in thread-local storage by
    /// the public boundary, or fall back to the raw variant when no context
    /// is installed (e.g. analysis triggered from DDL view handling).
    pub(crate) fn finalize_implicit(self) -> AnalyzeError {
        with_diag_ctx(|ctx| self.finalize(ctx))
    }

    /// Render the diagnostic and convert into the public [`AnalyzeError`].
    ///
    /// `sql_original` is the SQL exactly as the user wrote it; `lex_output`
    /// provides the post-lex → original offset translation.
    fn into_analyze(
        self,
        sql_original: &str,
        lex_output: &crate::param::LexOutput,
    ) -> AnalyzeError {
        let has_context = self.primary.is_some()
            || !self.secondaries.is_empty()
            || self.hint.is_some()
            || !self.notes.is_empty();

        if !has_context {
            return self.kind;
        }

        let pg_message = self.kind.to_string();
        let rendered = crate::diagnostic::render(&pg_message, &self, sql_original, lex_output);
        replace_message(self.kind, rendered)
    }
}

/// Replace the message inside a string-shaped variant with `rendered`,
/// preserving the variant. For struct-shaped variants (not yet migrated to
/// carry span info) the original is returned unchanged.
fn replace_message(e: AnalyzeError, rendered: String) -> AnalyzeError {
    match e {
        AnalyzeError::Lex(_) => AnalyzeError::Lex(rendered),
        AnalyzeError::Parse(_) => AnalyzeError::Parse(rendered),
        AnalyzeError::UndefinedTable(_) => AnalyzeError::UndefinedTable(rendered),
        AnalyzeError::UndefinedColumn(_) => AnalyzeError::UndefinedColumn(rendered),
        AnalyzeError::UndefinedFunction(_) => AnalyzeError::UndefinedFunction(rendered),
        AnalyzeError::UndefinedOperator(_) => AnalyzeError::UndefinedOperator(rendered),
        AnalyzeError::IndeterminateType(_) => AnalyzeError::IndeterminateType(rendered),
        AnalyzeError::AmbiguousParameter(_) => AnalyzeError::AmbiguousParameter(rendered),
        AnalyzeError::Unsupported(_) => AnalyzeError::Unsupported(rendered),
        AnalyzeError::Invalid(_) => AnalyzeError::Invalid(rendered),
        AnalyzeError::InvalidLiteral(_) => AnalyzeError::InvalidLiteral(rendered),
        AnalyzeError::UndefinedType(_) => AnalyzeError::UndefinedType(rendered),
        AnalyzeError::AmbiguousColumn(_) => AnalyzeError::AmbiguousColumn(rendered),
        AnalyzeError::AmbiguousAlias(_) => AnalyzeError::AmbiguousAlias(rendered),
        AnalyzeError::AmbiguousFunction(_) => AnalyzeError::AmbiguousFunction(rendered),
        AnalyzeError::UndefinedObject(_) => AnalyzeError::UndefinedObject(rendered),
        AnalyzeError::WrongObjectType(_) => AnalyzeError::WrongObjectType(rendered),
        AnalyzeError::InvalidColumnReference(_) => AnalyzeError::InvalidColumnReference(rendered),
        AnalyzeError::DuplicateAlias(_) => AnalyzeError::DuplicateAlias(rendered),
        AnalyzeError::DatatypeMismatch(_) => AnalyzeError::DatatypeMismatch(rendered),
        AnalyzeError::CannotCoerce(_) => AnalyzeError::CannotCoerce(rendered),
        AnalyzeError::GroupingError(_) => AnalyzeError::GroupingError(rendered),
        AnalyzeError::WindowingError(_) => AnalyzeError::WindowingError(rendered),
        AnalyzeError::GeneratedAlways(_) => AnalyzeError::GeneratedAlways(rendered),
        AnalyzeError::ObjectNotInPrerequisiteState(_) => {
            AnalyzeError::ObjectNotInPrerequisiteState(rendered)
        }
        AnalyzeError::InvalidObjectDefinition(_) => AnalyzeError::InvalidObjectDefinition(rendered),
        AnalyzeError::InsufficientPrivilege(_) => AnalyzeError::InsufficientPrivilege(rendered),
        AnalyzeError::SyntaxError(_) => AnalyzeError::SyntaxError(rendered),
        AnalyzeError::InvalidEscapeSequence(_) => AnalyzeError::InvalidEscapeSequence(rendered),
        AnalyzeError::UndefinedSchema(_) => AnalyzeError::UndefinedSchema(rendered),
        AnalyzeError::FeatureNotSupported(_) => AnalyzeError::FeatureNotSupported(rendered),
        AnalyzeError::DuplicateColumn(_) => AnalyzeError::DuplicateColumn(rendered),
        AnalyzeError::InvalidRecursion(_) => AnalyzeError::InvalidRecursion(rendered),
        AnalyzeError::PgInternalError(_) => AnalyzeError::PgInternalError(rendered),
        AnalyzeError::InvalidRowCountInLimitClause(_) => {
            AnalyzeError::InvalidRowCountInLimitClause(rendered)
        }
        AnalyzeError::TooManyColumns(_) => AnalyzeError::TooManyColumns(rendered),
        AnalyzeError::StatementTooComplex(_) => AnalyzeError::StatementTooComplex(rendered),
        AnalyzeError::TooManyArguments(_) => AnalyzeError::TooManyArguments(rendered),
        AnalyzeError::CheckViolation(_) => AnalyzeError::CheckViolation(rendered),
        AnalyzeError::WithCheckOptionViolation(_) => {
            AnalyzeError::WithCheckOptionViolation(rendered)
        }
        AnalyzeError::NumericValueOutOfRange(_) => AnalyzeError::NumericValueOutOfRange(rendered),
        AnalyzeError::DivisionByZero(_) => AnalyzeError::DivisionByZero(rendered),
        AnalyzeError::TypeMismatch {
            actual, expected, ..
        } => AnalyzeError::TypeMismatch {
            actual,
            expected,
            context: rendered,
        },
        other => other,
    }
}

impl<E> From<E> for RawError
where
    E: Into<AnalyzeError>,
{
    fn from(e: E) -> Self {
        Self::passthrough(e.into())
    }
}

impl std::fmt::Display for RawError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Internal Display — used by `format!("{e}")` in nested error
        // wrapping. Renders the PG-verbatim first line only; the multi-line
        // diagnostic is produced by `into_analyze` at the public boundary.
        write!(f, "{}", self.pg_message())
    }
}

impl std::error::Error for RawError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_stmt(sql: &str) -> typedpg_pg_query::ast::Node {
        typedpg_pg_query::parse(sql).unwrap().tree.stmts[0]
            .stmt
            .clone()
            .unwrap()
    }

    #[test]
    fn statements_and_nodes_are_named_not_dumped() {
        assert_eq!(
            statement_name(&first_stmt("CREATE TABLESPACE t LOCATION '/x'")),
            "CREATE TABLESPACE"
        );
        assert_eq!(
            statement_name(&first_stmt("CREATE DATABASE d")),
            "CREATE DATABASE"
        );
        assert_eq!(node_kind(&first_stmt("SELECT 1")), "SelectStmt");
    }

    #[test]
    fn fallback_span_locates_an_unlocated_error_keeping_its_hint() {
        let sql = "SELECT f(x)";
        let lex = crate::param::LexOutput::identity(sql);
        let _guard = DiagContextGuard::install(sql, &lex);
        let err = RawError::new(
            AnalyzeError::GroupingError("boom".into()),
            None,
            Some("try this".into()),
        )
        .finalize_implicit();
        assert_eq!(err.to_string(), "boom\n  help: try this\n");
        let located = with_fallback_span(err, || Some(SourceSpan::new(9, 10)));
        assert!(matches!(located, AnalyzeError::GroupingError(_)));
        assert_eq!(
            located.to_string(),
            "boom\n  ╭────\n1 │ SELECT f(x)\n  ·          ─\n  ╰────\n  help: try this\n"
        );
        // A located error keeps its location.
        let again = with_fallback_span(located, || Some(SourceSpan::new(7, 8)));
        assert!(again.to_string().contains("·          ─"), "{again}");
        // A variant built directly gets one too.
        let direct = with_fallback_span(AnalyzeError::Unsupported("nope".into()), || {
            Some(SourceSpan::new(7, 8))
        });
        assert_eq!(
            direct.to_string(),
            "nope\n  ╭────\n1 │ SELECT f(x)\n  ·        ─\n  ╰────\n"
        );
    }
}
