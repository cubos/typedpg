//! Reading SQL boolean expressions into clauses: literals over what they
//! are about, and the arms each expression is read as.

use std::collections::{BTreeSet, HashMap, HashSet};

use typedpg_pg_query::NodeBox;
use typedpg_pg_query::ast;

use crate::nonnull::{CmpOp, LitKind, Literal, StrictNode, Trust, TrustedNodes, ValPred};
use crate::oid::PgTypeOid;
use crate::pg_catalog::PgCatalog;

use super::lit::{Lit, Truth};

/// Names a column reference for the literals (see [`Cx::name_of`]).
pub(in crate::nonnull) type ColumnNamer<'a> = dyn Fn(&ast::ColumnRef) -> Option<String> + 'a;

/// An opaque atom of a stored expression, kept to be evaluated where the
/// columns it reads are known to hold a few values (see
/// [`super::solver::ClauseSet::ground_atoms`]): the leaf, what its calls
/// resolved to, and the name each column reference of it has in the
/// literals.
#[derive(Debug, Clone)]
pub(in crate::nonnull) struct Ground {
    pub(in crate::nonnull) node: ast::Node,
    pub(in crate::nonnull) trust: TrustedNodes,
    pub(in crate::nonnull) refs: Vec<(Vec<String>, String)>,
}

/// What reading a constraint needs to know of the relation's columns, and
/// what its operators and functions resolved to when it was created.
#[derive(Clone, Copy)]
pub(in crate::nonnull) struct Cx<'a> {
    pub(in crate::nonnull) is_composite: &'a dyn Fn(&str) -> bool,
    pub(in crate::nonnull) column_type: &'a dyn Fn(&str) -> Option<PgTypeOid>,
    /// How a column reference is named in the literals (see
    /// [`Cx::column_name`]): when present, a reading over several FROM
    /// entries names each column `alias\u{4}column` (see
    /// `crate::nonnull::joint_name`); absent, a column is its last field —
    /// a CHECK's own name, or a qual over a single entry.
    pub(in crate::nonnull) name_of: Option<&'a ColumnNamer<'a>>,
    /// Where the opaque atoms read are kept with what evaluating them takes
    /// (see [`Ground`]): a stored expression's reading only, whose calls
    /// `trust` says the routines of.
    pub(in crate::nonnull) grounds: Option<&'a std::cell::RefCell<HashMap<String, Ground>>>,
    pub(in crate::nonnull) snapshot: &'a PgCatalog,
    pub(in crate::nonnull) trust: &'a TrustedNodes,
    /// The expression subjects read so far, by name (see [`Subject`]).
    pub(in crate::nonnull) subjects: &'a std::cell::RefCell<HashMap<String, Subject>>,
    /// Reading the body of a `LANGUAGE sql` function a constraint calls:
    /// what its parameters (by name and as `$n`) stand for.
    pub(in crate::nonnull) env: Option<&'a HashMap<String, Subject>>,
    /// How many function bodies deep the reading is.
    pub(in crate::nonnull) depth: usize,
    /// The readings are exact about NULL: [`dnf`]'s positive reading is
    /// TRUE (not merely not FALSE) and its negative one FALSE (not merely
    /// not TRUE) — or, as ever, weaker ones allowing more rows. What
    /// needs the plain readings (a WHEN not taken is not TRUE) drops it
    /// ([`Cx::plain`]).
    pub(in crate::nonnull) exact: bool,
}

impl Cx<'_> {
    /// The same, reading not FALSE / not TRUE.
    fn plain(&self) -> Self {
        Cx {
            exact: false,
            ..*self
        }
    }

    /// The column `n` names, when it is a column reference: see
    /// [`Cx::name_of`] (the last field when there is no hook, as
    /// [`column_name`] reads it).
    fn column_name(&self, n: Option<&ast::Node>) -> Option<String> {
        let Some(ast::Node::ColumnRef(c)) = n else {
            return None;
        };
        match self.name_of {
            Some(name_of) => name_of(c),
            None => column_ref_name(c),
        }
    }
}

/// How many function bodies deep a constraint is read.
const MAX_INLINE_DEPTH: usize = 8;

/// What a literal of a constraint is about: a column, or an expression
/// over one whose value a JSON constraint speaks of — a key of a jsonb
/// value (`x -> 'k'`, as text `x ->> 'k'`) or the JSON type of one
/// (`jsonb_typeof(x)`), with the built-in operators and function — or a
/// call tree over the relation's columns (see [`ExprSubject`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Subject {
    Column(String),
    Field(Box<Subject>, String, bool),
    Typeof(Box<Subject>),
    Expr(ExprSubject),
}

// `ast::Node` carries no `Eq` / `Hash` (a few of its nodes hold floats);
// a subject is equal to itself and the name identifies it.
impl Eq for Subject {}

impl std::hash::Hash for Subject {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name().hash(state);
    }
}

/// An expression over the relation's columns a constraint compares with
/// constants: a tree of plain function calls, constants and columns (see
/// [`crate::nonnull::exprs::function_tree`]) whose every call resolved, when the
/// constraint was created, to an IMMUTABLE routine. The value is typed
/// `numeric` for the reading of its constants (see [`Subject::ty`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExprSubject {
    /// The expression as the constraint wrote it, its columns bare.
    node: ast::Node,
    /// The routine each call resolved to, in tree order (the same order
    /// as [`crate::nonnull::exprs::FunctionTree::calls`]).
    pub(in crate::nonnull) procs: Vec<crate::oid::PgProcOid>,
    /// Every call is strict (a NULL argument gives a NULL result), so an
    /// arm of a clause saying a column it reads is NULL has it NULL.
    pub(in crate::nonnull) strict: bool,
    /// The columns it reads.
    pub(in crate::nonnull) columns: HashSet<String>,
}

impl ExprSubject {
    fn node(&self, qualifier: Option<&str>) -> ast::Node {
        let mut node = self.node.clone();
        node.rewrite(&mut |_| true, &mut |n| {
            let ast::Node::ColumnRef(c) = n else {
                return;
            };
            let Some(name) = crate::expr::extract_string_fields(&c.fields)
                .last()
                .cloned()
            else {
                return;
            };
            let mut fields: Vec<Option<ast::Node>> = Vec::new();
            if let Some(q) = qualifier {
                fields.push(string_node(q));
            }
            fields.push(string_node(&name));
            c.fields = fields;
            c.location = -1;
        });
        node
    }

    fn renamed(&self, rename: &dyn Fn(&str) -> String) -> ExprSubject {
        let mut node = self.node.clone();
        node.rewrite(&mut |_| true, &mut |n| {
            let ast::Node::ColumnRef(c) = n else {
                return;
            };
            let Some(name) = crate::expr::extract_string_fields(&c.fields)
                .last()
                .cloned()
            else {
                return;
            };
            c.fields = vec![string_node(&rename(&name))];
            c.location = -1;
        });
        ExprSubject {
            node,
            procs: self.procs.clone(),
            strict: self.strict,
            columns: self.columns.iter().map(|c| rename(c)).collect(),
        }
    }
}

impl Subject {
    /// The name literals know it by: a column's own, or one no column has.
    pub(crate) fn name(&self) -> String {
        match self {
            Subject::Column(c) => c.clone(),
            // By the expression without its source locations and the
            // routines it resolved to: the same call tree written twice
            // in a constraint is one subject.
            Subject::Expr(e) => format!(
                "\u{2}Expr({}, {:?})",
                crate::nonnull::exprs::key(Some(&e.node)),
                e.procs
            ),
            other => format!("\u{2}{other:?}"),
        }
    }

    /// The type of its values.
    pub(in crate::nonnull) fn ty(
        &self,
        column_type: &dyn Fn(&str) -> Option<PgTypeOid>,
    ) -> Option<PgTypeOid> {
        use crate::pg_catalog::oid;
        match self {
            Subject::Column(c) => column_type(c),
            Subject::Field(_, _, false) => Some(oid::JSONB),
            Subject::Field(_, _, true) | Subject::Typeof(_) => Some(oid::TEXT),
            // The ordered space of `numeric` reads every integer and
            // numeric constant exactly, and never strengthens one as an
            // integer's.
            Subject::Expr(_) => Some(oid::NUMERIC),
        }
    }

    /// Whether it is, or is a key / JSON type of, a call tree (see
    /// [`ExprSubject`]).
    pub(in crate::nonnull) fn over_call_tree(&self) -> bool {
        match self {
            Subject::Expr(_) => true,
            Subject::Field(x, _, _) | Subject::Typeof(x) => x.over_call_tree(),
            Subject::Column(_) => false,
        }
    }

    /// The routines the expression's calls resolved to, in tree order (none
    /// for the other subjects).
    pub(in crate::nonnull) fn procs(&self) -> &[crate::oid::PgProcOid] {
        match self {
            Subject::Expr(e) => &e.procs,
            _ => &[],
        }
    }

    /// The same, over the column `rename` gives.
    pub(in crate::nonnull) fn renamed(&self, rename: &dyn Fn(&str) -> String) -> Subject {
        match self {
            Subject::Column(c) => Subject::Column(rename(c)),
            Subject::Field(x, k, t) => Subject::Field(Box::new(x.renamed(rename)), k.clone(), *t),
            Subject::Typeof(x) => Subject::Typeof(Box::new(x.renamed(rename))),
            Subject::Expr(e) => Subject::Expr(e.renamed(rename)),
        }
    }

    /// The expression as the parser makes it, its column qualified by
    /// `qualifier` (or bare): what a query reading it writes.
    pub(crate) fn node(&self, qualifier: Option<&str>) -> ast::Node {
        match self {
            Subject::Column(c) => ast::Node::ColumnRef(NodeBox::new(ast::ColumnRef {
                fields: qualifier
                    .into_iter()
                    .chain([c.as_str()])
                    .map(string_node)
                    .collect(),
                location: -1,
            })),
            Subject::Field(x, k, text) => ast::Node::AExpr(NodeBox::new(ast::AExpr {
                kind: ast::AExprKind::AexprOp,
                name: vec![string_node(if *text { "->>" } else { "->" })],
                lexpr: Some(x.node(qualifier)),
                rexpr: Some(ast::Node::AConst(NodeBox::new(ast::AConst {
                    isnull: false,
                    val: Some(ast::AConstValue::String(ast::String { sval: k.clone() })),
                    location: -1,
                }))),
                rexpr_list_start: -1,
                rexpr_list_end: -1,
                location: -1,
            })),
            Subject::Typeof(x) => ast::Node::FuncCall(NodeBox::new(ast::FuncCall {
                funcname: vec![string_node("jsonb_typeof")],
                args: vec![Some(x.node(qualifier))],
                funcformat: ast::CoercionForm::CoerceExplicitCall,
                location: -1,
                ..Default::default()
            })),
            Subject::Expr(e) => e.node(qualifier),
        }
    }
}

fn string_node(s: &str) -> Option<ast::Node> {
    Some(ast::Node::String(NodeBox::new(ast::String {
        sval: s.to_owned(),
    })))
}

impl Cx<'_> {
    /// What `n` is about, when a literal can be: a column, a parameter
    /// standing for one, or a key / JSON type of one — or a call tree over
    /// the relation's columns (see [`ExprSubject`]).
    fn subject_of(&self, n: Option<&ast::Node>) -> Option<Subject> {
        use crate::nonnull::{JsonbBuiltin as J, StrictNode as S};
        let n = n?;
        let subject = match n {
            ast::Node::ColumnRef(_) => {
                let c = self.column_name(Some(n))?;
                match self.env {
                    // A body's names are its parameters.
                    Some(env) => env.get(&c).cloned(),
                    None => ((self.column_type)(&c).is_some() && !(self.is_composite)(&c))
                        .then_some(Subject::Column(c)),
                }
            }
            ast::Node::ParamRef(p) => self.env?.get(&format!("${}", p.number)).cloned(),
            // A conversion of a jsonb value (of a domain over jsonb) to
            // jsonb changes nothing.
            ast::Node::TypeCast(tc) => {
                let inner = self.subject_of(tc.arg.as_ref())?;
                let target =
                    crate::ddl::util::resolve_type_name(tc.type_name.as_ref()?, self.snapshot)?;
                let jsonb = crate::pg_catalog::oid::JSONB;
                (target == jsonb
                    && inner
                        .ty(self.column_type)
                        .is_some_and(|t| self.snapshot.unwrap_domain(t) == jsonb))
                .then_some(inner)
            }
            ast::Node::AExpr(e) => {
                let op = crate::expr::extract_string_fields(&e.name).join(".");
                let text = match op.as_str() {
                    "->" if self.trust.trusts(e.location, S::Jsonb(J::Field)) => false,
                    "->>" if self.trust.trusts(e.location, S::Jsonb(J::FieldText)) => true,
                    _ => return None,
                };
                // Over a column (or a key of one) only: a call tree's
                // facts are its value's, matched with the routines it
                // resolved to (see [`ExprSubject`]).
                let x = self
                    .subject_of(e.lexpr.as_ref())
                    .filter(|x| !x.over_call_tree())?;
                let key = string_constant(e.rexpr.as_ref())?;
                Some(Subject::Field(Box::new(x), key, text))
            }
            ast::Node::FuncCall(f) if self.trust.trusts(f.location, S::Jsonb(J::Typeof)) => {
                let [arg] = f.args.as_slice() else {
                    return self.expr_subject(n);
                };
                self.subject_of(arg.as_ref())
                    .filter(|x| !x.over_call_tree())
                    .map(|x| Subject::Typeof(Box::new(x)))
            }
            _ => None,
        };
        subject.or_else(|| self.expr_subject(n))
    }

    /// The expression subject `n` is, when it is a call tree over the
    /// relation's columns whose every call resolved to an IMMUTABLE routine
    /// — and, inside a `LANGUAGE sql` body, never (its names are the
    /// body's parameters).
    fn expr_subject(&self, n: &ast::Node) -> Option<Subject> {
        if self.env.is_some() {
            return None;
        }
        let tree = crate::nonnull::exprs::function_tree(Some(n))?;
        for c in &tree.columns {
            if (self.column_type)(c).is_none() || (self.is_composite)(c) {
                return None;
            }
        }
        let mut procs = Vec::with_capacity(tree.calls.len());
        let mut strict = true;
        for f in &tree.calls {
            let proc = self.trust.call(f.location)?;
            let p = self.snapshot.pg_proc.get(&proc)?;
            // The constraint held when the row was written; the query runs
            // later, under other settings. A query that may set a STABLE
            // routine's GUCs sees another value, so only IMMUTABLE counts.
            if p.provolatile != crate::pg_catalog::ProVolatile::Immutable {
                return None;
            }
            // An aggregate or window function's value is not a function of
            // this row's columns alone (`max(x) < 0` is no `x < 0`).
            if p.prokind != crate::pg_catalog::ProKind::Function {
                return None;
            }
            // A parameter left to its DEFAULT runs that expression too,
            // and nothing says it is immutable.
            if f.args.len() != p.proargtypes.len() {
                return None;
            }
            // The routine's current strictness, and the argument
            // coercions' as the constraint resolved them: a NULL column
            // argument gives a NULL result only then.
            strict &= p.proisstrict
                && self
                    .trust
                    .trusts(f.location, crate::nonnull::StrictNode::Func);
            procs.push(proc);
        }
        let subject = Subject::Expr(ExprSubject {
            node: n.clone(),
            procs,
            strict,
            columns: tree.columns.into_iter().collect(),
        });
        // A name some column has would mix the two up in the literals'
        // maps.
        if (self.column_type)(&subject.name()).is_some() {
            return None;
        }
        // Its value can be computed once its columns hold known values.
        self.keep_ground(subject.name(), n);
        Some(subject)
    }

    /// Keep `n` — an opaque atom's leaf (keyed by the atom's key) or an
    /// expression subject (by its name) — to be evaluated (see [`Ground`]):
    /// a stored expression's reading only, over the relation's own columns.
    fn keep_ground(&self, key: String, n: &ast::Node) {
        let Some(grounds) = self.grounds else {
            return;
        };
        if self.env.is_some() || self.name_of.is_some() || grounds.borrow().contains_key(&key) {
            return;
        }
        let refs: Option<Vec<(Vec<String>, String)>> = ast::Node::nodes(n)
            .filter_map(|(node, _)| match node {
                typedpg_pg_query::NodeRef::ColumnRef(c) => Some(c),
                _ => None,
            })
            .map(|c| {
                let fields = crate::expr::extract_string_fields(&c.fields);
                (fields.len() == c.fields.len())
                    .then(|| column_ref_name(c).map(|name| (fields, name)))
                    .flatten()
            })
            .collect();
        if let Some(refs) = refs {
            grounds.borrow_mut().insert(
                key,
                Ground {
                    node: n.clone(),
                    trust: self.trust.clone(),
                    refs,
                },
            );
        }
    }

    /// Whether the subject named `name` is an expression (see
    /// [`ExprSubject`]).
    fn expr_name(&self, name: &str) -> bool {
        matches!(self.subjects.borrow().get(name), Some(Subject::Expr(_)))
    }

    /// The name of what `n` is about (see [`Cx::subject_of`]), registered.
    fn subject(&self, n: Option<&ast::Node>) -> Option<String> {
        let s = self.subject_of(n)?;
        let name = s.name();
        if !matches!(s, Subject::Column(_)) {
            self.subjects.borrow_mut().insert(name.clone(), s);
        }
        Some(name)
    }

    /// The type of the values of the subject named `name`.
    fn subject_type(&self, name: &str) -> Option<PgTypeOid> {
        match self.subjects.borrow().get(name) {
            Some(s) => s.ty(self.column_type),
            None => (self.column_type)(name),
        }
    }

    /// Whether every column `n` reads is one the reading can speak of: a
    /// column of the relation — and, reading a CHECK against another
    /// catalog (see [`crate::nonnull::checks::RelationChecks::check_implied_by`]), one both
    /// describe the same way.
    fn reads_known_columns(&self, n: &ast::Node) -> bool {
        ast::Node::nodes(n).all(|(node, _)| match node {
            typedpg_pg_query::NodeRef::ColumnRef(c) => match self.name_of {
                Some(name_of) => name_of(c).is_some_and(|name| (self.column_type)(&name).is_some()),
                None => column_ref_name(c).is_some_and(|name| (self.column_type)(&name).is_some()),
            },
            _ => true,
        })
    }
}

/// A string constant (`'k'`).
fn string_constant(n: Option<&ast::Node>) -> Option<String> {
    match n? {
        ast::Node::AConst(c) if !c.isnull => match c.val.as_ref()? {
            ast::AConstValue::String(s) => Some(s.sval.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// The arms past which an OR of DNF arms grows too large to keep.
pub(in crate::nonnull) const MAX_ARMS: usize = 16;

/// The top-level conjuncts of `n`.
pub(in crate::nonnull) fn conjuncts(n: Option<&ast::Node>) -> Vec<Option<&ast::Node>> {
    match n {
        Some(ast::Node::BoolExpr(b)) if b.boolop == ast::BoolExprType::AndExpr => {
            b.args.iter().flat_map(|a| conjuncts(a.as_ref())).collect()
        }
        _ => vec![n],
    }
}

/// `n` read not FALSE as a conjunction of clauses (each an OR of AND-arms,
/// see [`dnf`]): an AND is each of its arms; a CASE whose results but one
/// are constants is `(P AND R1 AND R2) OR Q` — the guard `P` of the one,
/// `Q` the other ways — so `(P OR Q) AND (R1 OR Q) AND (R2 OR Q)`; a call
/// of a `LANGUAGE sql` function, its body. What doesn't split is one
/// clause, as [`dnf`] reads it (none, past its size).
pub(in crate::nonnull) fn cnf(n: Option<&ast::Node>, cx: &Cx<'_>) -> Vec<Vec<Vec<Lit>>> {
    use ast::BoolExprType as B;
    match n {
        Some(ast::Node::BoolExpr(b)) if b.boolop == B::AndExpr => {
            b.args.iter().flat_map(|a| cnf(a.as_ref(), cx)).collect()
        }
        Some(ast::Node::CaseExpr(c)) if c.arg.is_none() => {
            case_cnf(c, cx).unwrap_or_else(|| dnf(n, true, cx).into_iter().collect())
        }
        Some(ast::Node::FuncCall(f)) => match inline_cnf(f, cx) {
            Some(clauses) => clauses,
            None => dnf(n, true, cx).into_iter().collect(),
        },
        _ => dnf(n, true, cx).into_iter().collect(),
    }
}

/// A searched CASE with one result that isn't a constant (see [`cnf`]).
fn case_cnf(c: &ast::CaseExpr, cx: &Cx<'_>) -> Option<Vec<Vec<Vec<Lit>>>> {
    let constant = |n: &ast::Node| matches!(n, ast::Node::AConst(_));
    let mut whens = Vec::new();
    for arg in &c.args {
        let Some(ast::Node::CaseWhen(w)) = arg.as_ref() else {
            return None;
        };
        whens.push((w.expr.as_ref()?, w.result.as_ref()?));
    }
    let default = c.defresult.as_ref();
    let open: Vec<usize> = whens
        .iter()
        .enumerate()
        .filter(|(_, (_, r))| !constant(r))
        .map(|(i, _)| i)
        .collect();
    let default_open = default.is_some_and(|d| !constant(d));
    // A WHEN taken is TRUE, whatever the reading of the CASE is.
    let taken_cx = Cx { exact: true, ..*cx };
    // `P`: the guard of the one non-constant result, `Q`: every other way.
    let (guard, rest, result) = match (open.as_slice(), default_open) {
        ([i], false) => {
            let mut none_before = vec![Vec::new()];
            let mut q: Vec<Vec<Lit>> = Vec::new();
            let mut p = None;
            for (j, &(w, r)) in whens.iter().enumerate() {
                let taken = product(&none_before, &dnf(Some(w), true, &taken_cx)?)?;
                if j == *i {
                    p = Some(taken);
                } else {
                    q = either(q, product(&taken, &dnf(Some(r), true, cx)?)?)?;
                }
                none_before = product(&none_before, &dnf(Some(w), false, &cx.plain())?)?;
            }
            let d = match default {
                Some(d) => dnf(Some(d), true, cx)?,
                // A missing ELSE is NULL: no way for the CASE to be not
                // FALSE (an exact reading, TRUE) through it.
                None if cx.exact => Vec::new(),
                None => vec![Vec::new()],
            };
            q = either(q, product(&none_before, &d)?)?;
            (p?, q, whens[*i].1)
        }
        ([], true) => {
            let mut none_before = vec![Vec::new()];
            let mut q: Vec<Vec<Lit>> = Vec::new();
            for &(w, r) in &whens {
                let taken = product(&none_before, &dnf(Some(w), true, &taken_cx)?)?;
                q = either(q, product(&taken, &dnf(Some(r), true, cx)?)?)?;
                none_before = product(&none_before, &dnf(Some(w), false, &cx.plain())?)?;
            }
            (none_before, q, default?)
        }
        _ => return None,
    };
    let mut out = vec![either(guard, rest.clone())?];
    for clause in cnf(Some(result), cx) {
        out.push(either(clause, rest.clone())?);
    }
    Some(out)
}

/// A call of a `LANGUAGE sql` function of one expression (the one the
/// constraint resolved to when created, see [`TrustedNodes::calls`]): its
/// body read over what the arguments are about, with what the body
/// resolves to, as clauses. A STRICT one is also NULL — neither FALSE nor
/// TRUE — for a NULL argument. `None` when the call isn't one, or past a
/// depth.
fn inline_cnf(f: &ast::FuncCall, cx: &Cx<'_>) -> Option<Vec<Vec<Vec<Lit>>>> {
    let snapshot = cx.snapshot;
    if cx.depth >= MAX_INLINE_DEPTH {
        return None;
    }
    let oid = cx.trust.call(f.location)?;
    if snapshot.procs_with_config.contains(&oid) {
        return None;
    }
    let proc = snapshot.pg_proc.get(&oid)?;
    let body = snapshot.inline_sql_bodies.get(&oid)?;
    let trust = crate::expr::inline::cached_body_trust(snapshot, oid)?;
    if f.args.len() != proc.proargtypes.len()
        || f.args
            .iter()
            .any(|a| matches!(a.as_ref(), Some(ast::Node::NamedArgExpr(_))))
    {
        return None;
    }
    let names: Vec<&String> = proc
        .proargnames
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            proc.proargmodes.get(*i).is_none_or(|m| {
                matches!(
                    m,
                    crate::pg_catalog::ArgMode::In
                        | crate::pg_catalog::ArgMode::InOut
                        | crate::pg_catalog::ArgMode::Variadic
                )
            })
        })
        .map(|(_, n)| n)
        .collect();
    let mut env = HashMap::new();
    let mut strict_nulls: Vec<Vec<Lit>> = Vec::new();
    for (i, arg) in f.args.iter().enumerate() {
        let s = cx.subject_of(arg.as_ref());
        if proc.proisstrict {
            strict_nulls.push(match &s {
                Some(s) => {
                    let name = s.name();
                    if !matches!(s, Subject::Column(_)) {
                        cx.subjects.borrow_mut().insert(name.clone(), s.clone());
                    }
                    vec![Lit::IsNull(name)]
                }
                None => vec![Lit::Other],
            });
        }
        let Some(s) = s else { continue };
        env.insert(format!("${}", i + 1), s.clone());
        if let Some(n) = names.get(i).filter(|n| !n.is_empty()) {
            env.insert((*n).clone(), s);
        }
    }
    let sub = Cx {
        is_composite: cx.is_composite,
        column_type: cx.column_type,
        name_of: None,
        grounds: None,
        snapshot,
        trust: &trust,
        subjects: cx.subjects,
        env: Some(&env),
        depth: cx.depth + 1,
        exact: cx.exact,
    };
    let mut clauses = cnf(body.as_ref(), &sub);
    if !strict_nulls.is_empty() {
        clauses = clauses
            .into_iter()
            .filter_map(|c| either(c, strict_nulls.clone()))
            .collect();
    }
    Some(clauses)
}

/// Whether `arm` can hold of no row: it says a subject both NULL and
/// non-NULL (`x IS NULL AND x IS NOT NULL`, an `AllNonNull` over a column
/// also said NULL, or a `SomeNonNull` whose every column is). Such an arm
/// covers no row, so dropping it changes no reading — and keeps a product
/// whose raw arm count passes [`MAX_ARMS`] mostly of arms like these (the
/// FALSE reading of an `OR` of three disjuncts conjoined) within it.
fn arm_impossible(arm: &[Lit]) -> bool {
    let is_null = |c: &String| arm.iter().any(|l| matches!(l, Lit::IsNull(x) if x == c));
    arm.iter().any(|l| match l {
        Lit::NotNull(c) => is_null(c),
        Lit::AllNonNull(cs) => cs.iter().any(is_null),
        Lit::SomeNonNull(cs) => cs.iter().all(is_null),
        _ => false,
    })
}

/// Whether `a` and `b` say the same literals, in whatever order (and
/// however often) the product that joined them put them: the same set
/// both ways, so `[x, x]` (`x`) is not taken for `[x, y]` (`x AND y`).
fn same_arm(a: &[Lit], b: &[Lit]) -> bool {
    a.iter().all(|l| b.contains(l)) && b.iter().all(|l| a.contains(l))
}

/// Push `arm` onto `out` unless no row satisfies it or an arm already
/// there says the same; `false` past [`MAX_ARMS`] arms kept.
fn keep_arm(out: &mut Vec<Vec<Lit>>, arm: Vec<Lit>) -> bool {
    if arm_impossible(&arm) || out.iter().any(|o| same_arm(o, &arm)) {
        return true;
    }
    out.push(arm);
    out.len() <= MAX_ARMS
}

/// Every arm of `a` joined with every arm of `b`; `None` past
/// [`MAX_ARMS`] arms that can hold of some row.
fn product(a: &[Vec<Lit>], b: &[Vec<Lit>]) -> Option<Vec<Vec<Lit>>> {
    let mut out = Vec::new();
    for x in a {
        for y in b {
            if !keep_arm(&mut out, x.iter().chain(y).cloned().collect()) {
                return None;
            }
        }
    }
    Some(out)
}

/// Both arm lists; `None` past [`MAX_ARMS`] arms that can hold of some
/// row.
fn either(a: Vec<Vec<Lit>>, b: Vec<Vec<Lit>>) -> Option<Vec<Vec<Lit>>> {
    let mut out = Vec::new();
    for arm in a.into_iter().chain(b) {
        if !keep_arm(&mut out, arm) {
            return None;
        }
    }
    Some(out)
}

/// One arm of one literal.
fn one(l: Lit) -> Vec<Vec<Lit>> {
    vec![vec![l]]
}

/// [`Lit::Atom`] for the boolean leaf `n` read `positive` — when it is
/// deterministic (see [`crate::nonnull::exprs::deterministic`]) and reads only
/// columns the reading can speak of. The key is the expression's text,
/// source locations dropped (see [`crate::nonnull::exprs::key`]), with the routines
/// its calls resolved to, prefixed with a character no column name has: two
/// constraints writing the same expression over the same routines share one
/// atom.
fn atom_lit(n: Option<&ast::Node>, positive: bool, cx: &Cx<'_>) -> Option<Lit> {
    let n = n?;
    let call = |f: &ast::FuncCall| cx.trust.call(f.location);
    if !crate::nonnull::exprs::deterministic(n, cx.snapshot, &call) || !cx.reads_known_columns(n) {
        return None;
    }
    // The routines its calls resolved to are part of what it is: the same
    // text over a routine re-created between two catalogs (or resolved to
    // another schema's) is another atom.
    let mut procs = Vec::new();
    for (node, _) in ast::Node::nodes(n) {
        if let typedpg_pg_query::NodeRef::FuncCall(f) = node {
            procs.push(cx.trust.call(f.location)?);
        }
    }
    let truth = match (cx.exact, positive) {
        (true, true) => Truth::True,
        (true, false) => Truth::False,
        (false, true) => Truth::NotFalse,
        (false, false) => Truth::NotTrue,
    };
    let key = format!(
        "\u{3}atom:{}:{procs:?}",
        crate::nonnull::exprs::key(Some(n))
    );
    // A stored expression's leaf over the relation's own columns may be
    // evaluated once they are known.
    cx.keep_ground(key.clone(), n);
    Some(Lit::Atom { key, truth })
}

/// The arms a reading of the boolean leaf `n` found, each also saying — when
/// an atom may be one ([`atom_lit`]) — what the reading says of its truth
/// value: an arm is a way for the leaf to be TRUE (not FALSE), so it cannot
/// hold without the leaf being so, and two constraints writing the leaf
/// then agree on it even where the reading half-reads it (`payload ? 'x'`
/// is TRUE for an array holding the key, which neither an object's field
/// nor its JSON type alone tells).
fn with_atom(
    n: Option<&ast::Node>,
    arms: Vec<Vec<Lit>>,
    positive: bool,
    cx: &Cx<'_>,
) -> Vec<Vec<Lit>> {
    let Some(atom) = atom_lit(n, positive, cx) else {
        return arms;
    };
    arms.into_iter()
        .map(|mut arm| {
            arm.push(atom.clone());
            arm
        })
        .collect()
}

/// [`atom_lit`], or else the one [`Lit::Other`] nothing is known of.
pub(super) fn opaque(n: Option<&ast::Node>, positive: bool, cx: &Cx<'_>) -> Vec<Vec<Lit>> {
    match atom_lit(n, positive, cx) {
        Some(atom) => one(atom),
        None => one(Lit::Other),
    }
}

/// `n` not FALSE (`positive`) or not TRUE, as an OR of AND-arms — or a
/// weaker one, allowing more rows; `None` past [`MAX_ARMS`]. No arm: never;
/// one empty arm: always.
pub(in crate::nonnull) fn dnf(
    n: Option<&ast::Node>,
    positive: bool,
    cx: &Cx<'_>,
) -> Option<Vec<Vec<Lit>>> {
    use ast::BoolExprType as B;
    match n {
        Some(ast::Node::BoolExpr(b)) => match b.boolop {
            // Not FALSE: every arm not FALSE. Not TRUE: some arm not TRUE.
            B::AndExpr | B::OrExpr => {
                let and = b.boolop == B::AndExpr;
                let mut arms: Vec<Vec<Lit>> = if and == positive {
                    vec![Vec::new()]
                } else {
                    Vec::new()
                };
                for a in &b.args {
                    let sub = dnf(a.as_ref(), positive, cx)?;
                    arms = if and == positive {
                        product(&arms, &sub)?
                    } else {
                        either(arms, sub)?
                    };
                }
                Some(arms)
            }
            B::NotExpr => match b.args.as_slice() {
                [inner] => dnf(inner.as_ref(), !positive, cx),
                _ => Some(one(Lit::Other)),
            },
        },
        Some(ast::Node::AConst(c)) => {
            use typedpg_pg_query::ast::AConstValue;
            match c.val.as_ref() {
                // NULL is neither FALSE nor TRUE.
                _ if c.isnull && cx.exact => Some(Vec::new()),
                _ if c.isnull => Some(vec![Vec::new()]),
                Some(AConstValue::Boolean(v)) if v.boolval == positive => Some(vec![Vec::new()]),
                Some(AConstValue::Boolean(_)) => Some(Vec::new()),
                _ => Some(one(Lit::Other)),
            }
        }
        Some(ast::Node::CaseExpr(c)) => case_dnf(c, positive, cx),
        Some(ast::Node::BooleanTest(t)) => {
            use ast::BoolTestType as T;
            let Some(arg) = t.arg.as_ref() else {
                return Some(one(Lit::Other));
            };
            // `P IS TRUE` FALSE is `P` not TRUE, exactly; TRUE is `P`
            // TRUE, which `P` not FALSE stands in for (an exact reading
            // keeps TRUE; `P IS NOT FALSE` TRUE is `P` not FALSE, which it
            // doesn't).
            let keeps = matches!(t.booltesttype, T::IsTrue | T::IsFalse) == positive;
            let cx = &if keeps { *cx } else { cx.plain() };
            match t.booltesttype {
                T::IsTrue | T::IsNotFalse => dnf(Some(arg), positive, cx),
                T::IsFalse | T::IsNotTrue => dnf(Some(arg), !positive, cx),
                _ => Some(one(Lit::Other)),
            }
        }
        Some(ast::Node::AExpr(e)) if boolean_equality(e, cx) => {
            let (Some(l), Some(r)) = (e.lexpr.as_ref(), e.rexpr.as_ref()) else {
                return Some(one(Lit::Other));
            };
            // `P = Q` is NULL when either side is, else TRUE when they
            // agree: not FALSE when both are not FALSE or both not TRUE
            // (a NULL side is both), not TRUE when one is not FALSE and the
            // other not TRUE.
            let (lt, lf) = (dnf(Some(l), true, cx)?, dnf(Some(l), false, cx)?);
            let (rt, rf) = (dnf(Some(r), true, cx)?, dnf(Some(r), false, cx)?);
            let agree = either(product(&lt, &rt)?, product(&lf, &rf)?)?;
            let differ = either(product(&lt, &rf)?, product(&lf, &rt)?)?;
            let eq = crate::expr::extract_string_fields(&e.name).join(".") == "=";
            Some(if eq == positive { agree } else { differ })
        }
        _ => Some(atom(n, positive, cx)),
    }
}

/// `P = Q` / `P <> Q` between two conditions (the built-in `bool` ones).
fn boolean_equality(e: &ast::AExpr, cx: &Cx<'_>) -> bool {
    let op = crate::expr::extract_string_fields(&e.name).join(".");
    e.kind == ast::AExprKind::AexprOp
        && (op == "=" || op == "<>")
        && cx.trust.trusts(e.location, StrictNode::BuiltinCompare)
        && e.lexpr.as_ref().is_some_and(|n| is_condition(n, cx))
        && e.rexpr.as_ref().is_some_and(|n| is_condition(n, cx))
}

/// A boolean-valued expression: a test, a comparison, a boolean column.
fn is_condition(n: &ast::Node, cx: &Cx<'_>) -> bool {
    use typedpg_pg_query::ast::AConstValue;
    match n {
        ast::Node::BoolExpr(_) | ast::Node::NullTest(_) | ast::Node::BooleanTest(_) => true,
        ast::Node::AConst(c) => matches!(c.val, Some(AConstValue::Boolean(_))),
        ast::Node::AExpr(e) => {
            use ast::AExprKind as K;
            match e.kind {
                K::AexprOp => {
                    let op = crate::expr::extract_string_fields(&e.name).join(".");
                    matches!(op.as_str(), "=" | "<>" | "<" | "<=" | ">" | ">=")
                }
                K::AexprIn
                | K::AexprOpAny
                | K::AexprOpAll
                | K::AexprDistinct
                | K::AexprNotDistinct
                | K::AexprBetween
                | K::AexprNotBetween => true,
                _ => false,
            }
        }
        ast::Node::ColumnRef(_) => cx
            .column_name(Some(n))
            .and_then(|c| (cx.column_type)(&c))
            .is_some_and(|t| cx.snapshot.unwrap_domain(t) == crate::pg_catalog::oid::BOOL),
        _ => false,
    }
}

/// A searched CASE (or a simple one over a column) with condition-valued
/// results: the first WHEN that is TRUE picks its result, the ELSE (an
/// omitted one is NULL) applies when none is. A WHEN being TRUE is read as
/// it being not FALSE (more rows).
fn case_dnf(c: &ast::CaseExpr, positive: bool, cx: &Cx<'_>) -> Option<Vec<Vec<Lit>>> {
    let test = c.arg.is_some().then(|| cx.subject(c.arg.as_ref()));
    let when_dnf = |when: &ast::CaseWhen, w: Option<&ast::Node>, pos: bool| {
        // A WHEN taken is TRUE (whatever reading the CASE is of); one not
        // taken is not TRUE.
        let cx = &if pos {
            Cx { exact: true, ..*cx }
        } else {
            cx.plain()
        };
        match &test {
            None => dnf(w, pos, cx),
            Some(None) => Some(one(Lit::Other)),
            // `test = value`, by the built-in `=` (resolved at the WHEN).
            Some(Some(_)) if !cx.trust.trusts(when.location, StrictNode::BuiltinCompare) => {
                Some(one(Lit::Other))
            }
            Some(Some(col)) => {
                // A call tree's value compares by the built-in `=`
                // [`StrictNode::StdCompare`] records alone.
                if cx.expr_name(col) && !cx.trust.trusts(when.location, StrictNode::StdCompare) {
                    return Some(one(Lit::Other));
                }
                let v = cx
                    .subject_type(col)
                    .and_then(|t| crate::nonnull::literal_for(w, t, cx.snapshot));
                Some(match v {
                    Some(v) => {
                        let p = ValPred::In(vec![v]);
                        // A WHEN taken is TRUE (an exact reading): the test
                        // is non-NULL.
                        let mut lits = Vec::new();
                        if cx.exact {
                            lits.push(Lit::NotNull(col.clone()));
                        }
                        lits.push(Lit::Val(col.clone(), if pos { p } else { p.negated() }));
                        vec![lits]
                    }
                    None => one(Lit::Other),
                })
            }
        }
    };
    let mut none_before: Vec<Vec<Lit>> = vec![Vec::new()];
    let mut out: Vec<Vec<Lit>> = Vec::new();
    for arg in &c.args {
        let Some(ast::Node::CaseWhen(w)) = arg.as_ref() else {
            return Some(one(Lit::Other));
        };
        if w.expr.is_none() || w.result.is_none() {
            return Some(one(Lit::Other));
        }
        let (cond, result) = (&w.expr, &w.result);
        let taken = product(&none_before, &when_dnf(w, cond.as_ref(), true)?)?;
        out = either(out, product(&taken, &dnf(result.as_ref(), positive, cx)?)?)?;
        none_before = product(&none_before, &when_dnf(w, cond.as_ref(), false)?)?;
    }
    let default = match c.defresult.as_ref() {
        Some(d) => dnf(Some(d), positive, cx)?,
        // A missing ELSE is NULL: not FALSE (not TRUE) either way, but
        // neither TRUE nor FALSE — an exact reading (see [`Cx::exact`])
        // admits no row for it.
        None if cx.exact => Vec::new(),
        None => vec![Vec::new()],
    };
    either(out, product(&none_before, &default)?)
}

/// A column a constraint names (bare, or qualified by its table).
pub(in crate::nonnull) fn column_name(n: Option<&ast::Node>) -> Option<String> {
    match n {
        Some(ast::Node::ColumnRef(c)) => column_ref_name(c),
        _ => None,
    }
}

/// [`column_name`] of a reference: its last field, unless it is a whole row.
fn column_ref_name(c: &ast::ColumnRef) -> Option<String> {
    if c.fields
        .iter()
        .any(|f| matches!(f.as_ref(), Some(ast::Node::AStar(_))))
    {
        return None;
    }
    crate::expr::extract_string_fields(&c.fields)
        .last()
        .cloned()
}

/// `x ? 'k'` / `x ?& ARRAY['k', …]` (the built-in `jsonb_exists[_all]`):
/// TRUE when `x` holds the keys — for an object, that `x -> 'k'` isn't
/// NULL; an array holding the string `'k'` is TRUE too. So not FALSE:
/// `x` is NULL, not an object, or has the keys; not TRUE (one key): `x`
/// is NULL, not an object, or hasn't it.
fn json_key_atom(
    e: &ast::AExpr,
    op: &str,
    l: Option<&ast::Node>,
    r: Option<&ast::Node>,
    positive: bool,
    cx: &Cx<'_>,
) -> Option<Vec<Vec<Lit>>> {
    use crate::nonnull::{JsonbBuiltin as J, StrictNode as S};
    let keys: Vec<String> = match op {
        "?" if cx.trust.trusts(e.location, S::Jsonb(J::Exists)) => vec![string_constant(r)?],
        "?&" if positive && cx.trust.trusts(e.location, S::Jsonb(J::ExistsAll)) => {
            string_array_constant(r)?
        }
        _ => return None,
    };
    let x = cx.subject_of(l)?;
    let register = |s: Subject| {
        let name = s.name();
        if !matches!(s, Subject::Column(_)) {
            cx.subjects.borrow_mut().insert(name.clone(), s);
        }
        name
    };
    let ty = register(Subject::Typeof(Box::new(x.clone())));
    let fields: Vec<String> = keys
        .into_iter()
        .map(|k| register(Subject::Field(Box::new(x.clone()), k, false)))
        .collect();
    let x = register(x);
    let not_object = Lit::Val(ty, ValPred::NotIn(vec![json_type("object")]));
    let has = if positive {
        fields.into_iter().map(Lit::NotNull).collect()
    } else {
        fields.into_iter().map(Lit::IsNull).collect()
    };
    Some(vec![vec![Lit::IsNull(x)], vec![not_object], has])
}

/// The name `jsonb_typeof` gives a JSON type, as a text literal.
fn json_type(t: &str) -> Literal {
    Literal {
        text: t.to_owned(),
        kind: LitKind::String,
    }
}

/// `ARRAY['a', 'b']` (maybe cast to `text[]`) of string constants.
fn string_array_constant(n: Option<&ast::Node>) -> Option<Vec<String>> {
    match n? {
        ast::Node::TypeCast(tc) => string_array_constant(tc.arg.as_ref()),
        ast::Node::AArrayExpr(a) => a
            .elements
            .iter()
            .map(|n| string_constant(n.as_ref()))
            .collect(),
        _ => None,
    }
}

/// A literal (or arms of literals) for `n`, not FALSE (`positive`) or not
/// TRUE.
fn atom(n: Option<&ast::Node>, positive: bool, cx: &Cx<'_>) -> Vec<Vec<Lit>> {
    let scalar = |a: Option<&ast::Node>| cx.subject(a);
    let lit = |n: Option<&ast::Node>, c: &str| {
        cx.subject_type(c)
            .and_then(|t| crate::nonnull::literal_for(n, t, cx.snapshot))
    };
    // The literals of comparison `p` of `c` with constants as read: it is
    // NULL for a NULL `c`, so an exact reading also says `c` is non-NULL —
    // but `c <> ALL ('{}')` is TRUE even then.
    let cmp = |c: String, p: ValPred| -> Vec<Lit> {
        if cx.exact && !matches!(&p, ValPred::NotIn(vs) if vs.is_empty()) {
            vec![Lit::NotNull(c.clone()), Lit::Val(c, p)]
        } else {
            vec![Lit::Val(c, p)]
        }
    };
    let val = |c: String, p: ValPred| vec![cmp(c, if positive { p } else { p.negated() })];
    let all_null = |cols: &BTreeSet<String>| -> Vec<Vec<Lit>> {
        if cols.iter().any(|c| (cx.is_composite)(c)) {
            return one(Lit::Other);
        }
        vec![cols.iter().map(|c| Lit::IsNull(c.clone())).collect()]
    };
    let other = opaque(n, positive, cx);
    match n {
        // A boolean column used as a condition: `done` is `done = true`.
        Some(ast::Node::ColumnRef(_)) => match cx.column_name(n) {
            Some(c) => val(c, ValPred::In(vec![Literal::boolean(true)])),
            None => other,
        },
        Some(ast::Node::NullTest(t)) => {
            if t.arg.is_none() {
                return other;
            }
            let arg = &t.arg;
            let is_null = match t.nulltesttype {
                ast::NullTestType::IsNull => true,
                ast::NullTestType::IsNotNull => false,
            };
            // `x IS NULL` is never NULL: not FALSE is TRUE, not TRUE FALSE.
            let null_wanted = is_null == positive;
            if let Some(c) = scalar(arg.as_ref()) {
                return one(if null_wanted {
                    Lit::IsNull(c)
                } else {
                    Lit::NotNull(c)
                });
            }
            // `coalesce(a, b) IS NOT NULL`: one of them is non-NULL.
            if let Some(ast::Node::CoalesceExpr(co)) = arg.as_ref() {
                let cols: Option<BTreeSet<String>> =
                    co.args.iter().map(|n| scalar(n.as_ref())).collect();
                if let Some(cols) = cols.filter(|c| !c.is_empty()) {
                    return if null_wanted {
                        all_null(&cols)
                    } else {
                        one(Lit::SomeNonNull(cols))
                    };
                }
            }
            other
        }
        Some(ast::Node::AExpr(e)) => {
            use ast::AExprKind as K;
            if let Some((args, lo, hi)) = crate::nonnull::null_count_bounds(e, cx.trust) {
                let cols: Option<BTreeSet<String>> =
                    args.iter().map(|a| cx.column_name(a.as_ref())).collect();
                let Some(cols) = cols.filter(|c| !c.is_empty()) else {
                    return other;
                };
                // A column the reading can speak of (see [`Cx::reads_known_columns`]).
                if !cols.iter().all(|c| (cx.column_type)(c).is_some()) {
                    return other;
                }
                let m = cols.len() as i64;
                if args.len() as i64 != m {
                    return other;
                }
                return match (positive, lo, hi) {
                    (true, lo, _) if lo >= m => one(Lit::AllNonNull(cols)),
                    (true, lo, _) if lo >= 1 => one(Lit::SomeNonNull(cols)),
                    (true, _, 0) => all_null(&cols),
                    // Fewer than `lo` (and no upper bound): one is NULL, or
                    // all are.
                    (false, lo, hi) if hi >= m && lo == m => cols
                        .iter()
                        .map(|c| {
                            if (cx.is_composite)(c) {
                                vec![Lit::Other]
                            } else {
                                vec![Lit::IsNull(c.clone())]
                            }
                        })
                        .collect(),
                    (false, 1, hi) if hi >= m => all_null(&cols),
                    _ => other,
                };
            }
            let op = crate::expr::extract_string_fields(&e.name).join(".");
            if e.lexpr.is_none() || e.rexpr.is_none() {
                return other;
            }
            let (l, r) = (&e.lexpr, &e.rexpr);
            if let Some(arms) = json_key_atom(e, &op, l.as_ref(), r.as_ref(), positive, cx) {
                return with_atom(n, arms, positive, cx);
            }
            // Every comparison read below, as the built-in one: a
            // user-defined `=` may hold for different values.
            if !cx.trust.trusts(e.location, StrictNode::BuiltinCompare) {
                return other;
            }
            match e.kind {
                K::AexprOp => {
                    let (c, v, flipped) = match (scalar(l.as_ref()), scalar(r.as_ref())) {
                        (Some(c), None) => match lit(r.as_ref(), &c) {
                            Some(v) => (c, v, false),
                            None => return other,
                        },
                        (None, Some(c)) => match lit(l.as_ref(), &c) {
                            Some(v) => (c, v, true),
                            None => return other,
                        },
                        _ => return other,
                    };
                    // A call tree's value compares as an integer or a
                    // number only under the built-in comparison
                    // [`StrictNode::StdCompare`] records; another operator
                    // of the name, or float operands, may compare it
                    // otherwise.
                    if cx.expr_name(&c) && !cx.trust.trusts(e.location, StrictNode::StdCompare) {
                        return other;
                    }
                    let p = match op.as_str() {
                        "=" => ValPred::In(vec![v]),
                        "<>" => ValPred::NotIn(vec![v]),
                        o => match CmpOp::parse(o) {
                            Some(cmp) => ValPred::Cmp(if flipped { cmp.flipped() } else { cmp }, v),
                            None => return other,
                        },
                    };
                    val(c, p)
                }
                // A NULL in the list makes `IN` NULL rather than FALSE:
                // such a list says nothing.
                K::AexprIn => {
                    let (Some(c), Some(ast::Node::List(list))) = (scalar(l.as_ref()), r.as_ref())
                    else {
                        return other;
                    };
                    // `IN` is a disjunction of equalities over the same
                    // value: a call tree's value is read by comparisons
                    // (`StdCompare`) alone.
                    if cx.expr_name(&c) {
                        return other;
                    }
                    let Some(t) = cx.subject_type(&c) else {
                        return other;
                    };
                    match (
                        crate::nonnull::constants(
                            list.items.iter().map(Option::as_ref),
                            t,
                            false,
                            cx.snapshot,
                        ),
                        op.as_str(),
                    ) {
                        (Some(vs), "=") => val(c, ValPred::In(vs)),
                        (Some(vs), "<>") => val(c, ValPred::NotIn(vs)),
                        _ => other,
                    }
                }
                kind @ (K::AexprOpAny | K::AexprOpAll) => {
                    let Some(c) = scalar(l.as_ref()) else {
                        return other;
                    };
                    // As `IN`: an array comparison is no plain comparison
                    // of the value.
                    if cx.expr_name(&c) {
                        return other;
                    }
                    let Some(t) = cx.subject_type(&c) else {
                        return other;
                    };
                    match (
                        kind,
                        op.as_str(),
                        crate::nonnull::array_constants(r.as_ref(), t, false, cx.snapshot),
                    ) {
                        (K::AexprOpAny, "=", Some(vs)) => val(c, ValPred::In(vs)),
                        (K::AexprOpAll, "<>", Some(vs)) => val(c, ValPred::NotIn(vs)),
                        _ => other,
                    }
                }
                // `c IS DISTINCT FROM v` (never NULL): `c` is NULL, or
                // non-NULL and not `v`.
                kind @ (K::AexprDistinct | K::AexprNotDistinct) => {
                    let (c, v) = match (scalar(l.as_ref()), scalar(r.as_ref())) {
                        (Some(c), None) => match lit(r.as_ref(), &c) {
                            Some(v) => (c, v),
                            None => return other,
                        },
                        (None, Some(c)) => match lit(l.as_ref(), &c) {
                            Some(v) => (c, v),
                            None => return other,
                        },
                        _ => return other,
                    };
                    // An `IS DISTINCT FROM` is no strict comparison of the
                    // value; only the readings above take a call tree.
                    if cx.expr_name(&c) {
                        return other;
                    }
                    let distinct = (kind == K::AexprDistinct) == positive;
                    if distinct {
                        vec![
                            vec![Lit::IsNull(c.clone())],
                            vec![
                                Lit::NotNull(c.clone()),
                                Lit::Val(c, ValPred::NotIn(vec![v])),
                            ],
                        ]
                    } else {
                        vec![vec![
                            Lit::NotNull(c.clone()),
                            Lit::Val(c, ValPred::In(vec![v])),
                        ]]
                    }
                }
                // `c BETWEEN a AND b` is `c >= a AND c <= b`;
                // `BETWEEN SYMMETRIC` either way around
                // (`transformAExprBetweenSym`).
                kind @ (K::AexprBetween
                | K::AexprNotBetween
                | K::AexprBetweenSym
                | K::AexprNotBetweenSym) => {
                    let (Some(c), Some(ast::Node::List(list))) = (scalar(l.as_ref()), r.as_ref())
                    else {
                        return other;
                    };
                    // As a written comparison: between integer or numeric
                    // operands, by the built-in operator.
                    if cx.expr_name(&c) && !cx.trust.trusts(e.location, StrictNode::StdCompare) {
                        return other;
                    }
                    let (Some(a), Some(b)) = (
                        list.items.first().and_then(|n| lit(n.as_ref(), &c)),
                        list.items.get(1).and_then(|n| lit(n.as_ref(), &c)),
                    ) else {
                        return other;
                    };
                    let between = matches!(kind, K::AexprBetween | K::AexprBetweenSym) == positive;
                    let arm = |c: &str, lo: &Literal, hi: &Literal| {
                        let mut arm = cmp(c.to_owned(), ValPred::Cmp(CmpOp::Ge, lo.clone()));
                        arm.extend(cmp(c.to_owned(), ValPred::Cmp(CmpOp::Le, hi.clone())));
                        arm
                    };
                    match (between, kind) {
                        (true, K::AexprBetween | K::AexprNotBetween) => vec![arm(&c, &a, &b)],
                        (false, K::AexprBetween | K::AexprNotBetween) => vec![
                            cmp(c.clone(), ValPred::Cmp(CmpOp::Lt, a)),
                            cmp(c, ValPred::Cmp(CmpOp::Gt, b)),
                        ],
                        // Either order: `(c >= a AND c <= b) OR (c >= b AND
                        // c <= a)`, and the AND of the two negations.
                        (true, _) => vec![arm(&c, &a, &b), arm(&c, &b, &a)],
                        (false, _) => {
                            let low = vec![
                                cmp(c.clone(), ValPred::Cmp(CmpOp::Lt, a.clone())),
                                cmp(c.clone(), ValPred::Cmp(CmpOp::Gt, b.clone())),
                            ];
                            let high = vec![
                                cmp(c.clone(), ValPred::Cmp(CmpOp::Lt, b)),
                                cmp(c, ValPred::Cmp(CmpOp::Gt, a)),
                            ];
                            match product(&low, &high) {
                                Some(arms) => arms,
                                None => other,
                            }
                        }
                    }
                }
                _ => other,
            }
        }
        _ => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A leaf that may give another value each time it is evaluated — a
    /// call of a volatile function — is no atom: `CHECK (random() < 0.5)`
    /// says nothing another constraint's text can be matched with.
    #[test]
    fn a_volatile_leaf_is_no_atom() {
        use crate::ddl::tables::check_inherit::StoredExpr;
        let mut catalog = PgCatalog::new().unwrap();
        catalog
            .apply_migration(
                "0001.sql",
                "CREATE TABLE t (
                    n integer,
                    CONSTRAINT t_v CHECK (random() < 0.5),
                    CONSTRAINT t_n CHECK (n > 0)
                );",
            )
            .unwrap();
        let relid = catalog
            .pg_class
            .values()
            .find(|c| c.relname == "t")
            .map(|c| c.oid)
            .expect("the table");
        let stored = |name: &str| {
            let con = catalog
                .pg_constraint
                .values()
                .find(|c| c.conname == name)
                .expect("the constraint");
            let def = catalog.check_defs.get(&con.oid).expect("resolved");
            let StoredExpr::Written(expr) = &def.expr else {
                panic!("a written expression");
            };
            (
                (**expr).clone().expect("an expression"),
                def.trusted.clone().expect("resolved"),
            )
        };
        let (volatile, volatile_trust) = stored("t_v");
        let (stable, stable_trust) = stored("t_n");
        let attrs = catalog.attributes_of(relid);
        let is_composite = |name: &str| {
            attrs
                .iter()
                .find(|a| a.attname == name)
                .is_none_or(|a| crate::coerce::is_complex(a.atttypid, &catalog))
        };
        let column_type = |name: &str| attrs.iter().find(|a| a.attname == name).map(|a| a.atttypid);
        let subjects = std::cell::RefCell::new(HashMap::new());
        let cx = Cx {
            is_composite: &is_composite,
            column_type: &column_type,
            name_of: None,
            grounds: None,
            snapshot: &catalog,
            trust: &volatile_trust,
            subjects: &subjects,
            env: None,
            depth: 0,
            exact: false,
        };
        assert_eq!(opaque(Some(&volatile), true, &cx), one(Lit::Other));
        let cx = Cx {
            trust: &stable_trust,
            ..cx
        };
        assert!(matches!(
            opaque(Some(&stable), true, &cx).as_slice(),
            [arm] if matches!(arm.as_slice(), [Lit::Atom { .. }])
        ));
    }

    /// An aggregate or window call's value is not a function of this row's
    /// columns alone: no expression subject is formed over one, whether the
    /// calls are those a CHECK constraint resolved to when it was created
    /// ([`crate::nonnull::TrustedNodes`]) or those a query's typing recorded
    /// ([`crate::nonnull::StrictLog`]) — `max(x) < 0` is no `x < 0`.
    #[test]
    fn an_aggregate_call_is_no_expression_subject() {
        let mut catalog = PgCatalog::new().unwrap();
        catalog
            .apply_migration("0001.sql", "CREATE TABLE t (n integer);")
            .unwrap();
        let relid = catalog
            .pg_class
            .values()
            .find(|c| c.relname == "t")
            .map(|c| c.oid)
            .expect("the table");
        let aggregate = catalog
            .pg_proc
            .values()
            .find(|p| {
                p.proname == "max"
                    && p.prokind == crate::pg_catalog::ProKind::Aggregate
                    && p.proargtypes.len() == 1
            })
            .expect("max")
            .oid;
        let attrs = catalog.attributes_of(relid);
        let is_composite = |name: &str| {
            attrs
                .iter()
                .find(|a| a.attname == name)
                .is_none_or(|a| crate::coerce::is_complex(a.atttypid, &catalog))
        };
        let column_type = |name: &str| attrs.iter().find(|a| a.attname == name).map(|a| a.atttypid);
        let call = ast::Node::FuncCall(NodeBox::new(ast::FuncCall {
            funcname: vec![string_node("max")],
            args: vec![Some(ast::Node::ColumnRef(NodeBox::new(ast::ColumnRef {
                fields: vec![string_node("n")],
                location: -1,
            })))],
            location: 7,
            ..Default::default()
        }));
        let checked = crate::nonnull::TrustedNodes {
            calls: HashMap::from([(7, aggregate)]),
            ..Default::default()
        };
        let log = crate::nonnull::StrictLog::default();
        log.note_call(7, aggregate);
        let queried = log.trusted();
        for trust in [&checked, &queried] {
            let subjects = std::cell::RefCell::new(HashMap::new());
            let cx = Cx {
                is_composite: &is_composite,
                column_type: &column_type,
                name_of: None,
                grounds: None,
                snapshot: &catalog,
                trust,
                subjects: &subjects,
                env: None,
                depth: 0,
                exact: false,
            };
            assert!(
                cx.expr_subject(&call).is_none(),
                "a subject over an aggregate"
            );
        }
    }
}

#[cfg(test)]
mod arm_tests {
    use super::*;

    #[test]
    fn arms_are_the_same_only_as_the_same_set_of_literals() {
        let x = Lit::IsNull("x".to_owned());
        let y = Lit::IsNull("y".to_owned());
        assert!(same_arm(&[x.clone(), y.clone()], &[y.clone(), x.clone()]));
        assert!(same_arm(&[x.clone(), x.clone()], std::slice::from_ref(&x)));
        assert!(!same_arm(&[x.clone(), x.clone()], &[x.clone(), y.clone()]));
        assert!(!same_arm(&[x.clone(), y.clone()], &[x.clone(), x.clone()]));
    }
}
