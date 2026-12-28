//! `eval_const_expressions` (clauses.c) over a cooked tree: the parts whose
//! value is known are computed, the rest is left standing.
//!
//! What PostgreSQL would fold and this doesn't know the value of stays as
//! it is, and compares different from anything PostgreSQL folds it to —
//! never the reverse: two trees equal here are equal once PG folds them.
//! (`canonicalize_qual`, which an index's predicate goes through too, isn't
//! modeled.)

use std::cmp::Ordering;

use typedpg_pg_query::ast;
use typedpg_pg_query::eval as pg;

use super::allowed;
use super::array::{self, Array};
use super::collation::Collation;
use super::{Failure, Outcome, Session};
use crate::coerce::{CoercionContext, CoercionPath, coercion_pathway};
use crate::ddl::cooked::{CallForm, Cooked, Kind, Ty, bool_ty, coerced, constant};
use crate::oid::{PgOperatorOid, PgProcOid, PgTypeOid};
use crate::pg_catalog::{PgCatalog, TypType, oid};

/// `BooleanEqualOperator` / `BooleanNotEqualOperator` (`bool = bool`,
/// `bool <> bool`).
const BOOLEAN_EQUAL: u32 = 91;
const BOOLEAN_NOT_EQUAL: u32 = 85;

pub(crate) struct Folder<'a> {
    interp: &'a PgCatalog,
    session: Session,
    /// An error leaves its node unfolded instead of failing the whole.
    lenient: bool,
    /// Constants are folded before anything runs, so nothing that varies by
    /// row keeps an error in what follows it from happening. Executing, it
    /// does. And only an execution runs a stable function, which the session's
    /// settings may change the result of.
    plans: bool,
}

/// A folded expression and the collation state it gives what is above it.
struct Folded {
    node: Cooked,
    collation: Collation,
}

type Result<T> = std::result::Result<T, Failure>;

/// A constant's value (`None`: NULL), below any COLLATE.
fn constant_of(c: &Cooked) -> Option<(PgTypeOid, Option<&str>)> {
    match &c.kind {
        Kind::Const(t, v) => Some((*t, v.as_deref())),
        Kind::Collate(_, arg) => constant_of(arg),
        _ => None,
    }
}

fn is_null(c: &Cooked) -> bool {
    matches!(constant_of(c), Some((_, None)))
}

/// A non-NULL boolean constant's value.
pub(crate) fn as_bool(c: &Cooked) -> Option<bool> {
    match constant_of(c)? {
        (oid::BOOL, Some("t")) => Some(true),
        (oid::BOOL, Some("f")) => Some(false),
        _ => None,
    }
}

/// makeBoolConst.
fn bool_const(value: Option<bool>) -> Cooked {
    constant(
        oid::BOOL,
        value.map(|b| if b { "t" } else { "f" }.to_owned()),
    )
}

impl<'a> Folder<'a> {
    /// The planner's folding of an expression it plans.
    pub(crate) fn planning(interp: &'a PgCatalog) -> Folder<'a> {
        Folder {
            interp,
            session: Session::planning(interp),
            lenient: false,
            plans: true,
        }
    }

    /// The execution of an expression over values it is known to read.
    pub(crate) fn executing(interp: &'a PgCatalog) -> Folder<'a> {
        Folder {
            plans: false,
            ..Folder::planning(interp)
        }
    }

    /// What is folded runs in `session`.
    pub(crate) fn in_session(self, session: Session) -> Folder<'a> {
        Folder { session, ..self }
    }

    /// `c` folded, a part that fails left as it is.
    pub(crate) fn leniently(interp: &'a PgCatalog, c: &Cooked) -> Cooked {
        let folder = Folder {
            lenient: true,
            ..Folder::planning(interp)
        };
        folder.fold(c).map_or_else(|_| c.clone(), |f| f.node)
    }

    /// What `c` folds to.
    pub(crate) fn outcome(&self, c: &Cooked) -> Outcome {
        match self.fold(c) {
            Err(e) => Outcome::Error(e),
            Ok(f) => match constant_of(&f.node) {
                Some((_, None)) => Outcome::Null,
                Some((t, Some(v)))
                    if allowed::readable(t, v)
                        || super::enum_place(self.interp, t, v).is_some() =>
                {
                    Outcome::Value(t, v.to_owned())
                }
                _ => Outcome::Unknown,
            },
        }
    }

    /// Whether the condition `c` certainly isn't TRUE (it is FALSE or NULL,
    /// whatever what isn't known in it is).
    pub(crate) fn rejects(&self, c: &Cooked) -> bool {
        self.fold(c).is_ok_and(|f| never(&f.node, true))
    }

    fn fold(&self, c: &Cooked) -> Result<Folded> {
        crate::stack::step(|| self.fold_here(c))
    }

    /// `c` folded where the planner may not reach it: something before it
    /// may fold to what drops it, so its error isn't certain.
    fn fold_reached(&self, c: &Cooked, certain: bool) -> Result<Folded> {
        match self.fold(c) {
            Err(_) if !certain => Ok(Folded {
                node: c.clone(),
                collation: Collation::Unknown,
            }),
            folded => folded,
        }
    }

    /// The arguments folded, left to right, and the collation they give the
    /// function over them.
    fn fold_all(&self, args: &[Cooked]) -> Result<(Vec<Cooked>, Collation)> {
        let mut nodes = Vec::with_capacity(args.len());
        let mut collations = Vec::with_capacity(args.len());
        for a in args {
            let f = self.fold(a)?;
            nodes.push(f.node);
            collations.push(f.collation);
        }
        Ok((nodes, Collation::merge(collations)))
    }

    fn fold_here(&self, c: &Cooked) -> Result<Folded> {
        let ty = c.ty;
        let result_oid = ty.map(|t| t.oid);
        // A node over `inputs`, of this node's type.
        let over = |node: Cooked, inputs: Collation| Folded {
            node,
            collation: inputs.of_result(self.interp, result_oid),
        };
        let kept = |kind: Kind| Cooked { kind, ty };
        Ok(match &c.kind {
            Kind::Variable(v) => Folded {
                node: c.clone(),
                collation: v.collation,
            },
            Kind::Const(..) => over(c.clone(), Collation::None),
            Kind::Op(op, args) => {
                let (args, inputs) = self.fold_all(args)?;
                over(self.operator(*op, args, inputs, ty)?, inputs)
            }
            Kind::Func(proc, args) => {
                let (args, inputs) = self.fold_all(args)?;
                let folded = self.call(*proc, result_oid, &args, inputs)?;
                over(
                    folded.unwrap_or_else(|| kept(Kind::Func(*proc, args))),
                    inputs,
                )
            }
            // The same function, written in a syntax of its own.
            Kind::Call(proc, args, form)
                if !form.variadic && args.iter().all(|(name, _)| name.is_none()) =>
            {
                let values: Vec<Cooked> = args.iter().map(|(_, a)| a.clone()).collect();
                let (values, inputs) = self.fold_all(&values)?;
                let folded = self.call(*proc, result_oid, &values, inputs)?;
                over(
                    folded.unwrap_or_else(|| {
                        let args = values.into_iter().map(|a| (None, a)).collect();
                        kept(Kind::Call(*proc, args, *form))
                    }),
                    inputs,
                )
            }
            Kind::ScalarArrayOp(op, use_or, args) => over(
                self.scalar_array_op(*op, *use_or, args, ty)?,
                Collation::None,
            ),
            Kind::Coerce(t, arg, explicit) => {
                let arg = self.fold(arg)?;
                Folded {
                    collation: self.coerced_collation(*t, arg.collation),
                    node: match ty.and_then(|t| t.typmod) {
                        Some(typmod) => self.length(*t, arg.node, typmod, *explicit)?,
                        None => self.coerce(*t, arg.node, *explicit)?,
                    },
                }
            }
            Kind::Collate(collation, arg) => Folded {
                node: kept(Kind::Collate(*collation, Box::new(self.fold(arg)?.node))),
                collation: Collation::Known {
                    oid: *collation,
                    explicit: true,
                },
            },
            Kind::Array(elem, elems) => {
                let (elems, inputs) = self.fold_all(elems)?;
                let folded = self.array(*elem, &elems, ty);
                over(
                    folded.unwrap_or_else(|| kept(Kind::Array(*elem, elems))),
                    inputs,
                )
            }
            Kind::Row(fields, t) => {
                let (fields, inputs) = self.fold_all(fields)?;
                over(kept(Kind::Row(fields, *t)), inputs)
            }
            Kind::Bool(op, args) if *op == ast::BoolExprType::NotExpr as u8 => {
                let node = match args.as_slice() {
                    [arg] => self.negate(self.fold(arg)?.node),
                    _ => c.clone(),
                };
                over(node, Collation::None)
            }
            Kind::Bool(op, args) => over(
                self.and_or(*op == ast::BoolExprType::AndExpr as u8, args)?,
                Collation::None,
            ),
            Kind::NullTest(is_null, arg) => {
                let arg = self.fold(arg)?.node;
                over(self.null_test(*is_null, arg), Collation::None)
            }
            Kind::BoolTest(test, arg) => {
                let arg = self.fold(arg)?.node;
                let decided = match constant_of(&arg) {
                    Some((oid::BOOL, None)) => bool_test(*test, None),
                    Some(_) => as_bool(&arg).and_then(|v| bool_test(*test, Some(v))),
                    None => None,
                };
                over(
                    match decided {
                        Some(v) => bool_const(Some(v)),
                        None => kept(Kind::BoolTest(*test, Box::new(arg))),
                    },
                    Collation::None,
                )
            }
            Kind::Case(test, arms, default) => self.case(test.as_deref(), arms, default, ty)?,
            Kind::Coalesce(args) => self.coalesce(args, ty)?,
            Kind::MinMax(greatest, args) => {
                let (args, inputs) = self.fold_all(args)?;
                let folded = self.min_max(*greatest, &args, inputs, ty)?;
                over(
                    folded.unwrap_or_else(|| kept(Kind::MinMax(*greatest, args))),
                    inputs,
                )
            }
            Kind::NullIf(op, args) => {
                let (args, inputs) = self.fold_all(args)?;
                let node = match args.as_slice() {
                    // A NULL is equal to nothing.
                    [first, second] if is_null(first) || is_null(second) => first.clone(),
                    [first, _] => match self.compare(*op, &args, inputs)? {
                        Some(true) => constant(result_oid.unwrap_or(oid::UNKNOWN), None),
                        Some(false) => first.clone(),
                        None => kept(Kind::NullIf(*op, args)),
                    },
                    _ => c.clone(),
                };
                over(node, inputs)
            }
            Kind::Distinct(op, args) => {
                let (args, inputs) = self.fold_all(args)?;
                let constants: Option<Vec<_>> = args.iter().map(constant_of).collect();
                let node = match constants.as_deref() {
                    Some([(_, l), (_, r)]) if l.is_none() || r.is_none() => {
                        bool_const(Some(l.is_some() || r.is_some()))
                    }
                    _ => match self.compare(*op, &args, inputs)? {
                        Some(equal) => bool_const(Some(!equal)),
                        None => kept(Kind::Distinct(*op, args)),
                    },
                };
                over(node, Collation::None)
            }
            Kind::Subscript(base, subs) => {
                let base = self.fold(base)?;
                let bound = |b: &Option<Cooked>| -> Result<Option<Cooked>> {
                    b.as_ref().map(|b| Ok(self.fold(b)?.node)).transpose()
                };
                let subs = subs
                    .iter()
                    .map(|(lower, upper, slice)| Ok((bound(lower)?, bound(upper)?, *slice)))
                    .collect::<Result<Vec<_>>>()?;
                let folded = self.subscript(&base.node, &subs);
                over(
                    folded.unwrap_or_else(|| kept(Kind::Subscript(Box::new(base.node), subs))),
                    base.collation,
                )
            }
            // Not known, or not modeled.
            Kind::Var(_) | Kind::Raw(_) | Kind::Field(..) | Kind::Call(..) => Folded {
                node: c.clone(),
                collation: Collation::Unknown.of_result(self.interp, result_oid),
            },
        })
    }

    fn operator(
        &self,
        op: PgOperatorOid,
        args: Vec<Cooked>,
        collation: Collation,
        ty: Option<Ty>,
    ) -> Result<Cooked> {
        let row = self.interp.pg_operator.get(&op);
        let result = row
            .and_then(|r| r.oprresult)
            .filter(|t| !crate::polymorphic::is_polymorphic(*t))
            .or(ty.map(|t| t.oid));
        if let Some(proc) = row.and_then(|r| r.oprcode)
            && let Some(folded) = self.call(proc, result, &args, collation)?
        {
            return Ok(folded);
        }
        // simplify_boolean_equality.
        if matches!(op.get(), BOOLEAN_EQUAL | BOOLEAN_NOT_EQUAL)
            && let [l, r] = args.as_slice()
        {
            let equal = op.get() == BOOLEAN_EQUAL;
            if let Some(b) = as_bool(l) {
                return Ok(self.equal_to(b == equal, r.clone()));
            }
            if let Some(b) = as_bool(r) {
                return Ok(self.equal_to(b == equal, l.clone()));
            }
        }
        Ok(Cooked {
            kind: Kind::Op(op, args),
            ty,
        })
    }

    /// What the comparison `op` of two constants gives (`None`: unknown).
    fn compare(
        &self,
        op: PgOperatorOid,
        args: &[Cooked],
        collation: Collation,
    ) -> Result<Option<bool>> {
        let Some(proc) = self.interp.pg_operator.get(&op).and_then(|r| r.oprcode) else {
            return Ok(None);
        };
        let folded = self.call(proc, Some(oid::BOOL), args, collation)?;
        Ok(folded.as_ref().and_then(as_bool))
    }

    /// evaluate_function: routine `proc`, returning `result`, over the
    /// folded `args` — NULL when it is strict and one is a NULL constant,
    /// its value when they all are constants and it may be run.
    fn call(
        &self,
        proc: PgProcOid,
        result: Option<PgTypeOid>,
        args: &[Cooked],
        collation: Collation,
    ) -> Result<Option<Cooked>> {
        let Some(row) = self.interp.pg_proc.get(&proc) else {
            return Ok(None);
        };
        if row.proretset || row.prorettype == oid::RECORD {
            return Ok(None);
        }
        if row.proisstrict && args.iter().any(is_null) {
            return Ok(result.map(|t| constant(t, None)));
        }
        if let Some(proc) = allowed::over_text(self.interp, row) {
            let args = args
                .iter()
                .map(|a| self.coerce(oid::TEXT, a.clone(), false))
                .collect::<Result<Vec<_>>>()?;
            return self.call(proc, result, &args, collation);
        }
        if let Some((proc, last)) = allowed::inlined(self.interp, row) {
            let args: Vec<Cooked> = args.iter().cloned().chain([last]).collect();
            return self.call(proc, result, &args, collation);
        }
        let Some(values) = args.iter().map(constant_of).collect::<Option<Vec<_>>>() else {
            return Ok(None);
        };
        // An enum's value is a row of pg_enum.
        if let [(l, Some(a)), (r, Some(b))] = values.as_slice()
            && l == r
            && row.prolang == crate::pg_catalog::INTERNAL_LANGUAGE
            && self
                .interp
                .get_type(*l)
                .is_some_and(|t| t.typtype == TypType::Enum)
        {
            let order = || {
                let place = |label| super::enum_place(self.interp, *l, label);
                place(a)?.partial_cmp(&place(b)?)
            };
            let holds = match row.prosrc.as_deref() {
                Some("enum_eq") => Some(a == b),
                Some("enum_ne") => Some(a != b),
                Some("enum_lt") => order().map(Ordering::is_lt),
                Some("enum_le") => order().map(Ordering::is_le),
                Some("enum_gt") => order().map(Ordering::is_gt),
                Some("enum_ge") => order().map(Ordering::is_ge),
                _ => None,
            };
            return Ok(holds.map(|h| bool_const(Some(h))));
        }
        if let Some(folded) = self
            .array_joined(row, result, &values)
            .or_else(|| self.array_function(row, &values, collation))
        {
            return Ok(Some(folded));
        }
        let types = values.iter().map(|(t, _)| *t);
        let collation = match (row.prosrc.as_deref(), values.as_slice()) {
            (Some("upper" | "lower"), [(_, Some(s))]) if maps_alike(s) => Collation::C,
            _ => collation,
        };
        if !allowed::may_run(self.interp, row, types, collation, !self.plans)
            || !values
                .iter()
                .all(|(t, v)| v.is_none_or(|v| allowed::readable(*t, v)))
        {
            return Ok(None);
        }
        let values: Vec<(u32, Option<&str>)> = values.iter().map(|(t, v)| (t.get(), *v)).collect();
        self.settle(
            row.prorettype,
            self.session
                .call(proc.get(), row.prorettype, &values, allowed::prints(proc)),
        )
    }

    /// The constant of type `t` an evaluation gives.
    fn settle(&self, t: PgTypeOid, result: pg::Outcome) -> Result<Option<Cooked>> {
        match result {
            pg::Outcome::Value(v) => Ok(Some(constant(t, Some(v)))),
            pg::Outcome::Null => Ok(Some(constant(t, None))),
            pg::Outcome::Error(e) if !self.lenient => Err(Failure::new(e)),
            pg::Outcome::Error(_) | pg::Outcome::Unknown => Ok(None),
        }
    }

    /// ExecEvalScalarArrayOp over an ARRAY of constants (an IN list): the
    /// comparisons in order, up to the one that decides.
    fn scalar_array_op(
        &self,
        op: PgOperatorOid,
        use_or: bool,
        args: &[Cooked],
        ty: Option<Ty>,
    ) -> Result<Cooked> {
        let [left, right] = args else {
            return Ok(Cooked {
                kind: Kind::ScalarArrayOp(op, use_or, args.to_vec()),
                ty,
            });
        };
        let left = self.fold(left)?;
        if let Kind::Array(elem, items) = &right.kind
            && constant_of(&left.node).is_some()
        {
            let (items, inputs) = self.fold_all(items)?;
            if let Some(result) = self.any_or_all(op, use_or, &left, &items, inputs)? {
                return Ok(result);
            }
            let items = self
                .array(*elem, &items, right.ty)
                .unwrap_or_else(|| Cooked {
                    kind: Kind::Array(*elem, items),
                    ty: right.ty,
                });
            return Ok(Cooked {
                kind: Kind::ScalarArrayOp(op, use_or, vec![left.node, items]),
                ty,
            });
        }
        let right = self.fold(right)?;
        if constant_of(&left.node).is_some()
            && let Some((t, value)) = constant_of(&right.node)
        {
            let Some(value) = value else {
                return Ok(bool_const(None));
            };
            if let Some(items) = self.items(t, value)
                && let Some(result) = self.any_or_all(op, use_or, &left, &items, right.collation)?
            {
                return Ok(result);
            }
        }
        Ok(Cooked {
            kind: Kind::ScalarArrayOp(op, use_or, vec![left.node, right.node]),
            ty,
        })
    }

    /// The elements of `value`, of the array type `t`.
    fn items(&self, t: PgTypeOid, value: &str) -> Option<Vec<Cooked>> {
        let elem = self.interp.get_type(t)?.typelem?;
        if self.interp.array_type_of(elem) != Some(t) {
            return None;
        }
        let parts = crate::literal_input::array_parts(value, elem, self.interp)?;
        Some(parts.items.into_iter().map(|v| constant(elem, v)).collect())
    }

    fn any_or_all(
        &self,
        op: PgOperatorOid,
        use_or: bool,
        left: &Folded,
        items: &[Cooked],
        collation: Collation,
    ) -> Result<Option<Cooked>> {
        let Some(proc) = self.interp.pg_operator.get(&op).and_then(|r| r.oprcode) else {
            return Ok(None);
        };
        if items.iter().any(|i| constant_of(i).is_none()) {
            return Ok(None);
        }
        let collation = Collation::merge([left.collation, collation]);
        let mut result = Some(!use_or);
        for item in items {
            let args = [left.node.clone(), item.clone()];
            let Some(one) = self.call(proc, Some(oid::BOOL), &args, collation)? else {
                return Ok(None);
            };
            match as_bool(&one) {
                Some(v) if v == use_or => return Ok(Some(bool_const(Some(v)))),
                Some(_) => {}
                None => result = None,
            }
        }
        Ok(Some(bool_const(result)))
    }

    /// ExecEvalMinMax over constants: NULLs are skipped, and the first of
    /// two equal values stays.
    fn min_max(
        &self,
        greatest: bool,
        args: &[Cooked],
        collation: Collation,
        ty: Option<Ty>,
    ) -> Result<Option<Cooked>> {
        let (Some(ty), Some(values)) =
            (ty, args.iter().map(constant_of).collect::<Option<Vec<_>>>())
        else {
            return Ok(None);
        };
        let collatable = [oid::TEXT, oid::VARCHAR, oid::BPCHAR].contains(&ty.oid);
        if collatable && !collation.is_c() {
            return Ok(None);
        }
        let mut best: Option<&str> = None;
        for value in values.iter().filter_map(|(_, v)| *v) {
            if !allowed::readable(ty.oid, value) {
                return Ok(None);
            }
            let Some(current) = best else {
                best = Some(value);
                continue;
            };
            let Some(order) = super::compare(ty.oid, value, current) else {
                return Ok(None);
            };
            if (greatest && order.is_gt()) || (!greatest && order.is_lt()) {
                best = Some(value);
            }
        }
        Ok(Some(constant(ty.oid, best.map(str::to_owned))))
    }

    /// A CASE: the arms whose condition is FALSE or NULL dropped, those
    /// after a TRUE one too.
    fn case(
        &self,
        test: Option<&Cooked>,
        arms: &[(Cooked, Cooked)],
        default: &Cooked,
        ty: Option<Ty>,
    ) -> Result<Folded> {
        let test = test.map(|t| self.fold(t)).transpose()?;
        let mut kept = Vec::new();
        let mut results = Vec::new();
        let mut certain = true;
        let mut last = None;
        for (when, then) in arms {
            let when = self.fold_reached(when, certain)?;
            let decided = match &test {
                None => match constant_of(&when.node) {
                    Some((_, None)) => Some(false),
                    _ => as_bool(&when.node),
                },
                Some(test) => match self.case_equals(test, &when) {
                    Err(e) if certain && !self.lenient => return Err(e),
                    Err(_) => None,
                    Ok(v) => v,
                },
            };
            match decided {
                Some(false) => continue,
                Some(true) => {
                    last = Some(self.fold_reached(then, certain)?);
                    break;
                }
                None => {}
            }
            // An arm PostgreSQL may drop, or stop at.
            certain &= match &test {
                None => self.varies(&when.node),
                Some(t) => self.varies(&t.node) || self.varies(&when.node),
            };
            let then = self.fold_reached(then, certain)?;
            results.push(then.collation);
            kept.push((when.node, then.node));
        }
        let last = match last {
            Some(last) => last,
            None => self.fold_reached(default, certain)?,
        };
        results.push(last.collation);
        if kept.is_empty() {
            return Ok(last);
        }
        Ok(Folded {
            node: Cooked {
                kind: Kind::Case(test.map(|t| Box::new(t.node)), kept, Box::new(last.node)),
                ty,
            },
            collation: Collation::merge(results).of_result(self.interp, ty.map(|t| t.oid)),
        })
    }

    /// Whether a simple CASE's test equals a WHEN's value: `test = value` by
    /// the default `=` of their types (NULL counts as FALSE).
    fn case_equals(&self, test: &Folded, when: &Folded) -> Result<Option<bool>> {
        if is_null(&test.node) || is_null(&when.node) {
            return Ok(Some(false));
        }
        let (Some((l, _)), Some((r, _))) = (constant_of(&test.node), constant_of(&when.node))
        else {
            return Ok(None);
        };
        let crate::lookup::OperatorMatch::Found(op) =
            self.interp.find_operator_detailed("=", Some(l), r)
        else {
            return Ok(None);
        };
        let Some(row) = self.interp.pg_operator.get(&op.oid) else {
            return Ok(None);
        };
        // (Each side coerced to the operator's declared types.)
        let left = match row.oprleft {
            Some(t) if t != l => self.coerce(t, test.node.clone(), false)?,
            _ => test.node.clone(),
        };
        let collation = Collation::merge([test.collation, when.collation]);
        self.compare(op.oid, &[left, when.node.clone()], collation)
    }

    /// A COALESCE: NULLs dropped, nothing kept after what is never NULL.
    fn coalesce(&self, args: &[Cooked], ty: Option<Ty>) -> Result<Folded> {
        let mut kept = Vec::new();
        let mut collations = Vec::new();
        let mut certain = true;
        for a in args {
            let a = self.fold_reached(a, certain)?;
            collations.push(a.collation);
            if is_null(&a.node) {
                continue;
            }
            certain &= self.varies(&a.node);
            let stops = self.never_null(&a.node);
            kept.push(a.node);
            if stops {
                break;
            }
        }
        let collation = Collation::merge(collations).of_result(self.interp, ty.map(|t| t.oid));
        let node = match kept.len() {
            0 => constant(ty.map_or(oid::UNKNOWN, |t| t.oid), None),
            1 => kept.remove(0),
            _ => Cooked {
                kind: Kind::Coalesce(kept),
                ty,
            },
        };
        Ok(Folded { node, collation })
    }

    /// `expr_is_nonnullable`, without a planner root: no column is.
    fn never_null(&self, c: &Cooked) -> bool {
        match &c.kind {
            Kind::Const(_, v) => v.is_some(),
            Kind::Array(..) | Kind::NullTest(..) | Kind::BoolTest(..) => true,
            Kind::Coalesce(args) | Kind::MinMax(_, args) => args.iter().any(|a| self.never_null(a)),
            Kind::Case(_, arms, default) => {
                self.never_null(default) && arms.iter().all(|(_, then)| self.never_null(then))
            }
            Kind::Coerce(t, arg, _) => self.is_relabel(*t, arg.ty) && self.never_null(arg),
            Kind::Collate(_, arg) => self.never_null(arg),
            Kind::Func(proc, _)
            | Kind::Call(
                proc,
                _,
                CallForm {
                    variadic: false, ..
                },
            ) => allowed::never_null(self.interp, *proc),
            _ => false,
        }
    }

    fn null_test(&self, is_null: bool, arg: Cooked) -> Cooked {
        if let Kind::Row(fields, _) = &arg.kind {
            // One test a field: all must hold.
            let mut tests = Vec::new();
            for f in fields {
                match constant_of(f).map(|(_, v)| v.is_none()) {
                    Some(null) if null != is_null => return bool_const(Some(false)),
                    Some(_) => {}
                    None if self.never_null(f) && is_null => return bool_const(Some(false)),
                    None if self.never_null(f) => {}
                    None => tests.push(Cooked {
                        kind: Kind::NullTest(is_null, Box::new(f.clone())),
                        ty: Some(bool_ty()),
                    }),
                }
            }
            return match tests.len() {
                0 => bool_const(Some(true)),
                1 => tests.remove(0),
                _ => Cooked {
                    kind: Kind::Bool(ast::BoolExprType::AndExpr as u8, tests),
                    ty: Some(bool_ty()),
                },
            };
        }
        if !self.is_row(&arg) {
            let non_null = match constant_of(&arg) {
                Some((_, v)) => Some(v.is_some()),
                None => self.never_null(&arg).then_some(true),
            };
            if let Some(non_null) = non_null {
                return bool_const(Some(non_null != is_null));
            }
        }
        Cooked {
            kind: Kind::NullTest(is_null, Box::new(arg)),
            ty: Some(bool_ty()),
        }
    }

    /// Whether `c` is of a row type (`type_is_rowtype`: NullTest's
    /// `argisrow`); unknown counts as one, which nothing folds.
    fn is_row(&self, c: &Cooked) -> bool {
        let Some(t) = c.ty else {
            return true;
        };
        let base = self.interp.unwrap_domain(t.oid);
        base == oid::RECORD
            || self
                .interp
                .get_type(base)
                .is_none_or(|ty| ty.typtype == TypType::Composite)
    }

    /// `other = b` simplified (simplify_boolean_equality): `other` itself when
    /// `b` is true, else `NOT other` (negate_clause).
    fn equal_to(&self, b: bool, other: Cooked) -> Cooked {
        if b { other } else { self.negate(other) }
    }

    /// negate_clause: `NOT c`, pushed down where PG does.
    fn negate(&self, c: Cooked) -> Cooked {
        use ast::BoolExprType::{AndExpr, NotExpr, OrExpr};
        let negator =
            |op: &PgOperatorOid| self.interp.pg_operator.get(op).and_then(|r| r.oprnegate);
        let kind = match &c.kind {
            Kind::Const(t, v)
                if *t == oid::BOOL && v.as_deref().is_none_or(|v| v == "t" || v == "f") =>
            {
                return bool_const(v.as_deref().map(|v| v == "f"));
            }
            Kind::Op(op, args) => negator(op).map(|n| Kind::Op(n, args.clone())),
            Kind::ScalarArrayOp(op, use_or, args) => {
                negator(op).map(|n| Kind::ScalarArrayOp(n, !use_or, args.clone()))
            }
            // make_orclause / make_andclause: not flattened.
            Kind::Bool(op, args) if *op == AndExpr as u8 || *op == OrExpr as u8 => {
                let flipped = if *op == AndExpr as u8 {
                    OrExpr
                } else {
                    AndExpr
                };
                Some(Kind::Bool(
                    flipped as u8,
                    args.iter().map(|a| self.negate(a.clone())).collect(),
                ))
            }
            Kind::Bool(op, args) if *op == NotExpr as u8 && args.len() == 1 => {
                return args[0].clone();
            }
            Kind::NullTest(is_null, arg) if !self.is_row(arg) => {
                Some(Kind::NullTest(!is_null, arg.clone()))
            }
            _ => None,
        };
        match kind {
            Some(kind) => Cooked { kind, ty: c.ty },
            // What negate_clause can't push into gets a NOT.
            None => Cooked {
                kind: Kind::Bool(NotExpr as u8, vec![c]),
                ty: Some(bool_ty()),
            },
        }
    }

    /// simplify_and_arguments / simplify_or_arguments: each argument folded
    /// in turn, nested ANDs (ORs) flattened, TRUE (FALSE) dropped, FALSE
    /// (TRUE) deciding — what comes after isn't looked at —, NULLs reduced
    /// to one NULL constant at the end; no argument left is TRUE (FALSE),
    /// one is itself.
    fn and_or(&self, is_and: bool, args: &[Cooked]) -> Result<Cooked> {
        let op = if is_and {
            ast::BoolExprType::AndExpr
        } else {
            ast::BoolExprType::OrExpr
        } as u8;
        let mut out = Vec::new();
        let mut have_null = false;
        let mut certain = true;
        for arg in args {
            let mut pending =
                std::collections::VecDeque::from([self.fold_reached(arg, certain)?.node]);
            while let Some(arg) = pending.pop_front() {
                if let Kind::Bool(k, sub) = &arg.kind
                    && *k == op
                {
                    for s in sub.iter().rev() {
                        pending.push_front(s.clone());
                    }
                    continue;
                }
                if matches!(constant_of(&arg), Some((oid::BOOL, None))) {
                    have_null = true;
                    continue;
                }
                match as_bool(&arg) {
                    Some(b) if b != is_and => return Ok(bool_const(Some(b))),
                    Some(_) => continue,
                    None => {
                        certain &= self.varies(&arg);
                        out.push(arg);
                    }
                }
            }
        }
        if have_null {
            out.push(bool_const(None));
        }
        Ok(match out.len() {
            0 => bool_const(Some(is_and)),
            1 => out.pop().expect("one argument"),
            _ => Cooked {
                kind: Kind::Bool(op, out),
                ty: Some(bool_ty()),
            },
        })
    }

    /// Whether the folded `c` certainly stays an expression over a row,
    /// whatever the planner knows that isn't known here: it can't become a
    /// constant that decides what is evaluated after it.
    fn varies(&self, c: &Cooked) -> bool {
        self.plans
            && match &c.kind {
                Kind::Variable(v) => !v.may_be_constant,
                // (A SQL function may be inlined to a constant.)
                Kind::Op(op, args) => {
                    args.iter().any(|a| self.varies(a))
                        && args
                            .iter()
                            .all(|a| self.varies(a) || matches!(constant_of(a), Some((_, Some(_)))))
                        && self
                            .interp
                            .pg_operator
                            .get(op)
                            .and_then(|o| self.interp.pg_proc.get(&o.oprcode?))
                            .is_some_and(|p| p.prolang == crate::pg_catalog::INTERNAL_LANGUAGE)
                }
                Kind::Coerce(_, arg, _) | Kind::Collate(_, arg) => self.varies(arg),
                Kind::Bool(_, args) => args.iter().all(|a| self.varies(a)),
                _ => false,
            }
    }

    /// The collation state of a value of state `arg` coerced to `t`: a
    /// domain with a collation of its own gives that one.
    fn coerced_collation(&self, t: PgTypeOid, arg: Collation) -> Collation {
        let own = Collation::of_type(self.interp, t);
        let is_domain = self
            .interp
            .get_type(t)
            .is_some_and(|ty| ty.typtype == TypType::Domain);
        match own {
            Collation::Known { oid, .. } if is_domain && oid != crate::expr::DEFAULT_COLLATION => {
                own
            }
            _ => arg.of_result(self.interp, Some(t)),
        }
    }

    /// The function `pg_cast` has from `source` to `target`.
    fn cast_function(
        &self,
        source: PgTypeOid,
        target: PgTypeOid,
    ) -> Option<&'a crate::pg_catalog::PgProc> {
        let cast = self.interp.cast_by_pair.get(&(source, target))?;
        let func = self.interp.pg_cast.get(cast)?.castfunc?;
        self.interp.pg_proc.get(&func)
    }

    /// The length coercion of `arg`, a value of type `t`, to the type
    /// modifier `typmod` (coerce_type_typmod): the cast function from the
    /// type to itself.
    fn length(&self, t: PgTypeOid, arg: Cooked, typmod: i32, explicit: bool) -> Result<Cooked> {
        if let Some(func) = self.cast_function(t, t) {
            let args = [
                arg.clone(),
                constant(oid::INT4, Some(typmod.to_string())),
                constant(oid::BOOL, Some(if explicit { "t" } else { "f" }.to_owned())),
            ];
            let args = &args[..func.proargtypes.len().min(args.len())];
            if let Some(folded) = self.call(func.oid, Some(t), args, Collation::None)? {
                return Ok(folded);
            }
        }
        Ok(Cooked {
            kind: Kind::Coerce(t, Box::new(arg), explicit),
            ty: Some(Ty {
                oid: t,
                typmod: Some(typmod),
            }),
        })
    }

    /// Whether domain `t`, or one it is over, has a CHECK: else a value that
    /// isn't NULL is one of it.
    fn has_checks(&self, t: PgTypeOid) -> bool {
        use crate::ddl::types::DomainConstraintKind;
        self.interp.domain_chain(t).iter().any(|d| {
            let constraints = self.interp.domain_constraints.get(d);
            constraints
                .into_iter()
                .flatten()
                .any(|c| c.kind == DomainConstraintKind::Check)
        })
    }

    /// `arg` (folded) coerced to `t`: a constant converted as PG's coercion
    /// converts it — a relabeling, a cast function, a conversion through the
    /// types' input and output functions; a domain without constraints is a
    /// relabeling of its base type (eval_const_expressions'
    /// CoerceToDomain).
    fn coerce(&self, t: PgTypeOid, arg: Cooked, explicit: bool) -> Result<Cooked> {
        let unfolded = |arg: Cooked| Ok(coerced(t, arg));
        let is_domain = self
            .interp
            .get_type(t)
            .is_some_and(|ty| ty.typtype == TypType::Domain);
        if is_domain {
            let base = self.interp.unwrap_domain(t);
            let Some(arg_ty) = arg.ty else {
                return unfolded(arg);
            };
            // Coerced to the base type first, and to the domain's type
            // modifier (coerce_to_domain).
            let mut inner = if self.interp.unwrap_domain(arg_ty.oid) == base {
                match constant_of(&arg) {
                    Some((_, v)) => constant(base, v.map(str::to_owned)),
                    None if self.is_relabel(t, Some(arg_ty)) => return Ok(self.relabel(t, arg)),
                    None => return unfolded(arg),
                }
            } else {
                self.coerce(base, arg.clone(), explicit)?
            };
            if let Some(typmod) = self.interp.effective_typmod(t, None)
                && constant_of(&inner).is_some()
            {
                inner = self.length(base, inner, typmod, explicit)?;
            }
            return match inner.kind {
                Kind::Const(_, v)
                    if !crate::ddl::tables::domain_has_constraints(self.interp, t)
                        || !self.plans && v.is_some() && !self.has_checks(t) =>
                {
                    Ok(constant(t, v))
                }
                Kind::Const(..) => unfolded(inner),
                _ => unfolded(arg),
            };
        }
        let Some((arg_t, value)) = constant_of(&arg) else {
            if self.is_relabel(t, arg.ty) {
                return Ok(self.relabel(t, arg));
            }
            return unfolded(arg);
        };
        // A domain's value relabeled to its base first.
        let source = self.interp.unwrap_domain(arg_t);
        if source == t {
            return Ok(constant(t, value.map(str::to_owned)));
        }
        let folded = match coercion_pathway(t, source, CoercionContext::Explicit, self.interp) {
            Some(CoercionPath::Relabel) => match value {
                None => Some(constant(t, None)),
                // The same text reads the same in both types.
                Some(v) if allowed::carried(source) && allowed::carried(t) => {
                    Some(constant(t, Some(v.to_owned())))
                }
                Some(_) => None,
            },
            Some(CoercionPath::Func) => match self.cast_function(source, t) {
                Some(func) => {
                    let args = [
                        constant(source, value.map(str::to_owned)),
                        constant(oid::INT4, Some("-1".to_owned())),
                        constant(oid::BOOL, Some(if explicit { "t" } else { "f" }.to_owned())),
                    ];
                    let args = &args[..func.proargtypes.len().clamp(1, args.len())];
                    self.call(func.oid, Some(t), args, Collation::None)?
                }
                None => None,
            },
            Some(CoercionPath::CoerceViaIo) => match value {
                None => Some(constant(t, None)),
                Some(_) if !allowed::carried(source) || !allowed::carried(t) => None,
                // (The settings make the conversion a stable one.)
                Some(_)
                    if self.plans
                        && (super::session::converts_stably(source, false)
                            || super::session::converts_stably(t, true)) =>
                {
                    None
                }
                // (A literal no setting-free reading was found for.)
                Some(v) if !allowed::readable(source, v) => None,
                Some(v) => match super::output(&self.session, source, v) {
                    Some(text) => self.settle(t, self.session.input(t, None, &text))?,
                    None => None,
                },
            },
            Some(CoercionPath::ArrayCoerce) | None => None,
        };
        folded.map_or_else(|| unfolded(arg), Ok)
    }

    /// Whether coercing a value of type `src` to `t` is a `RelabelType`
    /// once folded: a binary coercion, or a domain over `src`'s base
    /// without constraints (CoerceToDomain → applyRelabelType).
    fn is_relabel(&self, t: PgTypeOid, src: Option<Ty>) -> bool {
        let Some(src) = src else {
            return false;
        };
        let is_domain = self
            .interp
            .get_type(t)
            .is_some_and(|ty| ty.typtype == TypType::Domain);
        if is_domain {
            self.interp.unwrap_domain(t) == self.interp.unwrap_domain(src.oid)
                && !crate::ddl::tables::domain_has_constraints(self.interp, t)
        } else {
            coercion_pathway(t, src.oid, CoercionContext::Explicit, self.interp)
                == Some(CoercionPath::Relabel)
        }
    }

    /// applyRelabelType: `arg` relabeled to `t` — the relabelings already
    /// on it stripped, and none at all when what is left is of type `t`
    /// (with the default type modifier).
    fn relabel(&self, t: PgTypeOid, arg: Cooked) -> Cooked {
        let mut arg = arg;
        while let Kind::Coerce(d, inner, _) = &arg.kind
            && arg.ty.is_none_or(|t| t.typmod.is_none())
            && self.is_relabel(*d, inner.ty)
        {
            arg = (**inner).clone();
        }
        match arg.ty {
            Some(ty) if ty.oid == t && ty.typmod.is_none() => arg,
            _ => coerced(t, arg),
        }
    }

    /// An ARRAY of constants is evaluated (ece_evaluate_expr).
    fn array(&self, elem: PgTypeOid, elems: &[Cooked], ty: Option<Ty>) -> Option<Cooked> {
        let t = ty?.oid;
        let of = array::element(self.interp, t)?;
        let items: Vec<(PgTypeOid, Option<&str>)> =
            elems.iter().map(constant_of).collect::<Option<_>>()?;
        if items
            .iter()
            .any(|(i, v)| *i != elem || v.is_some_and(|v| !allowed::readable(*i, v)))
        {
            return None;
        }
        let array = if of == elem {
            Array::of(items.iter().map(|(_, v)| v.map(str::to_owned)).collect())
        } else {
            let arrays = items
                .iter()
                .map(|(_, v)| Array::read(self.interp, of, (*v)?))
                .collect::<Option<_>>()?;
            Array::nested(arrays)?
        };
        Some(constant(t, Some(array.write(self.interp, t, of)?)))
    }

    /// A subscripting of a constant array by constants (`a[i]`, `a[l:u]`).
    fn subscript(&self, base: &Cooked, subs: &[Subscripts]) -> Option<Cooked> {
        let (t, value) = constant_of(base)?;
        let elem = array::element(self.interp, t)?;
        let slices = subs.iter().any(|(_, _, slice)| *slice);
        let result = if slices { t } else { elem };
        let Some(value) = value else {
            return Some(constant(result, None));
        };
        if !allowed::readable(t, value) {
            return None;
        }
        let array = Array::read(self.interp, elem, value)?;
        // A bound: omitted, or its value (`None`: NULL).
        let bound = |b: &Option<Cooked>| match b {
            None => Some(Ok(None)),
            Some(b) => match constant_of(b)? {
                (_, None) => Some(Err(())),
                (_, Some(i)) => Some(Ok(Some(i.parse::<i32>().ok()?))),
            },
        };
        let bounds: Vec<_> = subs
            .iter()
            .map(|(lower, upper, slice)| Some((bound(lower)?, bound(upper)?, *slice)))
            .collect::<Option<_>>()?;
        // A NULL bound makes the result NULL.
        let bounds: std::result::Result<Vec<_>, ()> = bounds
            .into_iter()
            .map(|(lower, upper, slice)| match (lower?, upper?) {
                // In a slicing, `[n]` is `[1:n]`.
                (None, upper) if slices && !slice => Ok((Some(1), upper)),
                bounds => Ok(bounds),
            })
            .collect();
        let Ok(bounds) = bounds else {
            return Some(constant(result, None));
        };
        if slices {
            let slice = array.slice(&bounds);
            return Some(constant(t, Some(slice.write(self.interp, t, elem)?)));
        }
        let at: Vec<i32> = bounds.iter().map(|(_, i)| *i).collect::<Option<_>>()?;
        Some(constant(elem, array.get(&at)))
    }

    /// `array || array`, `array || element`, `element || array`.
    fn array_joined(
        &self,
        proc: &crate::pg_catalog::PgProc,
        result: Option<PgTypeOid>,
        args: &[(PgTypeOid, Option<&str>)],
    ) -> Option<Cooked> {
        if proc.prolang != crate::pg_catalog::INTERNAL_LANGUAGE {
            return None;
        }
        let (prosrc, [l, r]) = (proc.prosrc.as_deref()?, args) else {
            return None;
        };
        let (t, of) = match prosrc {
            "array_cat" => (l.0, r.0),
            "array_append" => (l.0, self.interp.array_type_of(r.0)?),
            "array_prepend" => (r.0, self.interp.array_type_of(l.0)?),
            _ => return None,
        };
        if t != of || result.is_some_and(|r| r != t) {
            return None;
        }
        let elem = array::element(self.interp, t)?;
        if [l, r]
            .iter()
            .any(|(t, v)| v.is_some_and(|v| !allowed::readable(*t, v)))
        {
            return None;
        }
        let read = |value: Option<&str>| match value {
            Some(v) => Array::read(self.interp, elem, v),
            None => Some(Array::of(Vec::new())),
        };
        let joined = match prosrc {
            "array_cat" => match (l.1, r.1) {
                (one, None) | (None, one) => {
                    return Some(constant(t, one.map(str::to_owned)));
                }
                _ => read(l.1)?.joined(read(r.1)?)?,
            },
            "array_append" => read(l.1)?.with(r.1.map(str::to_owned), false)?,
            _ => read(r.1)?.with(l.1.map(str::to_owned), true)?,
        };
        Some(constant(t, Some(joined.write(self.interp, t, elem)?)))
    }

    /// The bounds of an array, and how two of a type compare.
    fn array_function(
        &self,
        proc: &crate::pg_catalog::PgProc,
        args: &[(PgTypeOid, Option<&str>)],
        collation: Collation,
    ) -> Option<Cooked> {
        if proc.prolang != crate::pg_catalog::INTERNAL_LANGUAGE {
            return None;
        }
        let ((t, Some(value)), rest) = args.split_first()? else {
            return None;
        };
        let elem = array::element(self.interp, *t)?;
        if !allowed::readable(*t, value) {
            return None;
        }
        let prosrc = proc.prosrc.as_deref()?;
        let number = |n: Option<i32>| Some(constant(oid::INT4, n.map(|n| n.to_string())));
        match (prosrc, rest) {
            ("array_ndims" | "array_cardinality", []) => {
                let array = Array::read(self.interp, elem, value)?;
                match prosrc {
                    "array_ndims" => {
                        let n = i32::try_from(array.dimensions.len()).ok()?;
                        number((n > 0).then_some(n))
                    }
                    _ => number(Some(i32::try_from(array.items.len()).ok()?)),
                }
            }
            ("array_length" | "array_lower" | "array_upper", [(oid::INT4, Some(dimension))]) => {
                let array = Array::read(self.interp, elem, value)?;
                let dimension: i64 = dimension.parse().ok()?;
                let bounds = usize::try_from(dimension - 1)
                    .ok()
                    .and_then(|d| array.dimensions.get(d));
                number(match (prosrc, bounds) {
                    (_, None) => None,
                    ("array_length", Some((_, n))) => Some(*n),
                    ("array_lower", Some((lower, _))) => Some(*lower),
                    (_, Some((lower, n))) => Some(lower.checked_add(n - 1)?),
                })
            }
            (
                "array_eq" | "array_ne" | "array_lt" | "array_le" | "array_gt" | "array_ge",
                [(other, Some(b))],
            ) if t == other && allowed::readable(*t, b) => {
                let equality = matches!(prosrc, "array_eq" | "array_ne");
                let ordered = collation == Collation::None || collation.is_c();
                if !(ordered || equality && collation.is_deterministic(self.interp)) {
                    return None;
                }
                let by = super::comparison(crate::polymorphic::ANYARRAY)?;
                Some(bool_const(Some(match prosrc {
                    "array_eq" => super::equal_by(by, *t, value, b)?,
                    "array_ne" => !super::equal_by(by, *t, value, b)?,
                    "array_lt" => super::compare_by(by, *t, value, b)?.is_lt(),
                    "array_le" => super::compare_by(by, *t, value, b)?.is_le(),
                    "array_gt" => super::compare_by(by, *t, value, b)?.is_gt(),
                    _ => super::compare_by(by, *t, value, b)?.is_ge(),
                })))
            }
            _ => None,
        }
    }
}

/// A subscript of a [`Kind::Subscript`].
type Subscripts = (Option<Cooked>, Option<Cooked>, bool);

/// Whether every locale maps the case of `text` as C does: ASCII without the
/// letter whose mapping one changes (Turkish `i` → `İ`).
fn maps_alike(text: &str) -> bool {
    text.is_ascii() && !text.contains(['i', 'I'])
}

/// What `BoolTestType` `test` gives for a boolean.
fn bool_test(test: u8, v: Option<bool>) -> Option<bool> {
    use ast::BoolTestType::*;
    let is = |t: ast::BoolTestType| test == t as u8;
    Some(match () {
        _ if is(IsTrue) => v == Some(true),
        _ if is(IsNotTrue) => v != Some(true),
        _ if is(IsFalse) => v == Some(false),
        _ if is(IsNotFalse) => v != Some(false),
        _ if is(IsUnknown) => v.is_none(),
        _ if is(IsNotUnknown) => v.is_some(),
        _ => return None,
    })
}

/// Whether the folded condition `c` certainly isn't `value`.
fn never(c: &Cooked, value: bool) -> bool {
    if let Some((_, v)) = constant_of(c) {
        return v.is_none() || as_bool(c) == Some(!value);
    }
    match &c.kind {
        Kind::Bool(op, args) if *op == ast::BoolExprType::NotExpr as u8 => {
            args.iter().all(|a| never(a, !value))
        }
        // An AND is never TRUE when one argument never is, never FALSE when
        // none ever is; an OR the other way round.
        Kind::Bool(op, args) => {
            if value == (*op == ast::BoolExprType::AndExpr as u8) {
                args.iter().any(|a| never(a, value))
            } else {
                args.iter().all(|a| never(a, value))
            }
        }
        _ => false,
    }
}
