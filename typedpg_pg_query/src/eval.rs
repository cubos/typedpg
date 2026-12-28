//! Running PostgreSQL's own functions over constants.
//!
//! [`call`], [`input`] and [`output`] evaluate one built-in function with the
//! code of the release this crate carries (`csrc/pg/eval.c`). Values travel as
//! text, each read and written by its type's own input and output functions:
//! the text that reads the same under any setting (dates in ISO, instants in
//! UTC, intervals in ISO 8601). A [`Session`] is what an input function reads a
//! literal under, an output function prints under, and a function runs under.
//!
//! What the evaluation can't be certain of — a function whose source isn't
//! carried, a budget exceeded, an internal error — is [`Outcome::Unknown`];
//! [`Outcome::Error`] is an error a server raises.

use std::ffi::{CStr, CString, c_char, c_int};

/// An error a function raised, as a server reports it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EvalError {
    /// The five characters of the SQLSTATE.
    pub sqlstate: String,
    pub message: String,
    pub detail: Option<String>,
}

/// What an evaluation gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A value, as its type's output function writes it.
    Value(String),
    Null,
    Error(EvalError),
    /// Nothing certain.
    Unknown,
}

/// `DateStyle`'s output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DateStyle {
    Postgres = 0,
    Iso = 1,
    Sql = 2,
    German = 3,
}

/// `DateStyle`'s order of the fields of a date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DateOrder {
    Ymd = 0,
    Dmy = 1,
    Mdy = 2,
}

/// `IntervalStyle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntervalStyle {
    Postgres = 0,
    PostgresVerbose = 1,
    SqlStandard = 2,
    Iso8601 = 3,
}

/// The settings of a session that reading and printing values depends on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Session {
    pub date_style: DateStyle,
    pub date_order: DateOrder,
    pub interval_style: IntervalStyle,
    /// `TimeZone`, as `SET` takes it. `None`, or a zone whose offset changed
    /// over time: what depends on it is [`Outcome::Unknown`].
    pub timezone: Option<String>,
    /// `extra_float_digits`.
    pub float_digits: i32,
    /// `bytea_output` is `escape`, not `hex`.
    pub bytea_escape: bool,
}

impl Default for Session {
    /// PostgreSQL's defaults.
    fn default() -> Session {
        Session {
            date_style: DateStyle::Iso,
            date_order: DateOrder::Mdy,
            interval_style: IntervalStyle::Postgres,
            timezone: Some("UTC".to_owned()),
            float_digits: 1,
            bytea_escape: false,
        }
    }
}

/// `ShimEvalSession` in csrc/pg/eval.c.
#[repr(C)]
struct ShimEvalSession {
    date_style: c_int,
    date_order: c_int,
    interval_style: c_int,
    timezone: *const c_char,
    float_digits: c_int,
    bytea_escape: bool,
}

/// `ShimEvalArg` in csrc/pg/eval.c.
#[repr(C)]
struct ShimEvalArg {
    type_oid: u32,
    text: *const c_char,
}

/// `ShimEvalResult` in csrc/pg/eval.c.
#[repr(C)]
struct ShimEvalResult {
    status: c_int,
    sqlstate: [c_char; 6],
    text: *mut c_char,
    detail: *mut c_char,
    parts: *mut c_char,
}

unsafe extern "C" {
    fn shim_eval(
        op: c_int,
        func: u32,
        rettype: u32,
        typmod: i32,
        nargs: c_int,
        args: *const ShimEvalArg,
        session: *const ShimEvalSession,
    ) -> ShimEvalResult;
    fn shim_eval_free(result: ShimEvalResult);
    fn shim_comparison(ty: u32) -> u32;
    fn shim_is_builtin(prosrc: *const c_char) -> bool;
}

const CALL: c_int = 0;
const INPUT: c_int = 1;
const OUTPUT: c_int = 2;
const INTERNAL: c_int = 3;
const ARRAY_PARTS: c_int = 4;
const RANGE_PARTS: c_int = 5;
const MULTIRANGE_PARTS: c_int = 6;
const RECORD_PARTS: c_int = 7;
const REGEX: c_int = 8;

/// Bytes of argument text one evaluation takes.
const MAX_INPUT: usize = 1024 * 1024;

/// Call function `func`, which must take arguments of exactly the types of
/// `args` and return `ret`, over `args` (`None`: NULL). A strict function
/// must not be given a NULL: the caller knows its result.
pub fn call(session: &Session, func: u32, ret: u32, args: &[(u32, Option<&str>)]) -> Outcome {
    run(session, CALL, func, ret, -1, args)
}

/// Read `text` as a value of type `ty` with type modifier `typmod` (its input
/// function), written back in its canonical form.
pub fn input(session: &Session, ty: u32, typmod: Option<i32>, text: &str) -> Outcome {
    run(
        session,
        INPUT,
        0,
        ty,
        typmod.unwrap_or(-1),
        &[(ty, Some(text))],
    )
}

/// `value`, of type `ty`, as its output function writes it.
pub fn output(session: &Session, ty: u32, value: &str) -> Outcome {
    run(session, OUTPUT, 0, ty, -1, &[(ty, Some(value))])
}

/// The numbers `value`, of the date or time type `ty`, holds: days (`date`) or
/// microseconds since 2000-01-01 (in UTC for a `timestamptz`), microseconds
/// since midnight (`time`), or an interval's months, days and microseconds.
/// An infinity is the type's extremes.
pub fn internal(ty: u32, value: &str) -> Option<Vec<i64>> {
    let session = Session::default();
    match run(&session, INTERNAL, 0, ty, -1, &[(ty, Some(value))]) {
        Outcome::Value(numbers) => numbers.split(' ').map(|n| n.parse().ok()).collect(),
        _ => None,
    }
}

/// A container literal, split by its type's input function whatever the type of
/// its elements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parts {
    /// Its elements as written, unquoted, in order (`None`: NULL, or a bound a
    /// range doesn't have).
    pub items: Vec<Option<String>>,
    /// The error in its structure, met after the `items`.
    pub error: Option<EvalError>,
    shape: Vec<i32>,
}

impl Parts {
    /// The lower bound and length of each dimension of an array.
    pub fn dimensions(&self) -> Vec<(i32, i32)> {
        let (dimensions, _) = self.shape.as_chunks::<2>();
        dimensions.iter().map(|&[lower, n]| (lower, n)).collect()
    }

    /// Whether a range is written `empty`.
    pub fn is_empty_range(&self) -> bool {
        self.shape.first() == Some(&1)
    }

    /// Whether a range includes its lower and its upper bound.
    pub fn inclusive(&self) -> (bool, bool) {
        (self.shape.get(1) == Some(&1), self.shape.get(2) == Some(&1))
    }
}

/// The array literal `text`, its elements separated by `delimiter`. `None`:
/// nothing certain.
pub fn array_parts(delimiter: u8, text: &str) -> Option<Parts> {
    parts(ARRAY_PARTS, u32::from(delimiter), text)
}

/// The range literal `text`: its lower and upper bounds.
pub fn range_parts(text: &str) -> Option<Parts> {
    parts(RANGE_PARTS, 0, text)
}

/// The multirange literal `text`: its ranges, but the `empty` ones.
pub fn multirange_parts(text: &str) -> Option<Parts> {
    parts(MULTIRANGE_PARTS, 0, text)
}

/// The literal `text` of a composite type of `columns` columns.
pub fn record_parts(columns: usize, text: &str) -> Option<Parts> {
    parts(RECORD_PARTS, u32::try_from(columns).ok()?, text)
}

fn parts(op: c_int, func: u32, text: &str) -> Option<Parts> {
    // `text`, which the split ignores the type of.
    const TEXT: u32 = 25;
    let session = Session::default();
    let (outcome, items) = run_parts(&session, op, func, TEXT, -1, &[(TEXT, Some(text))]);
    let (shape, error) = match outcome {
        Outcome::Value(shape) => (shape, None),
        Outcome::Error(e) => (String::new(), Some(e)),
        Outcome::Null | Outcome::Unknown => return None,
    };
    Some(Parts {
        items: split_items(&items.unwrap_or_default())?,
        error,
        shape: shape.split(' ').filter_map(|n| n.parse().ok()).collect(),
    })
}

/// `n;` for a NULL, else `<bytes>:<text>;` (csrc/parts.h).
fn split_items(mut s: &str) -> Option<Vec<Option<String>>> {
    let mut items = Vec::new();
    while !s.is_empty() {
        s = if let Some(rest) = s.strip_prefix("n;") {
            items.push(None);
            rest
        } else {
            let (len, rest) = s.split_once(':')?;
            let (item, rest) = rest.split_at_checked(len.parse().ok()?)?;
            items.push(Some(item.to_owned()));
            rest.strip_prefix(';')?
        };
    }
    Some(items)
}

/// The error compiling the regular expression `pattern` under the `REG_*`
/// flags `flags` raises.
pub fn regex_error(pattern: &str, flags: u32) -> Option<EvalError> {
    const TEXT: u32 = 25;
    let session = Session::default();
    match run(&session, REGEX, flags, TEXT, -1, &[(TEXT, Some(pattern))]) {
        Outcome::Error(e) => Some(e),
        _ => None,
    }
}

/// The comparison function of the default btree operator class of the built-in
/// type `ty`.
pub fn comparison(ty: u32) -> Option<u32> {
    // SAFETY: reads a static table.
    Some(unsafe { shim_comparison(ty) }).filter(|f| *f != 0)
}

/// Whether `prosrc` names one of the release's built-in functions (what a
/// `LANGUAGE internal` function may run), imported or not.
pub fn is_builtin(prosrc: &str) -> bool {
    // SAFETY: reads the static table of built-in functions.
    CString::new(prosrc).is_ok_and(|p| unsafe { shim_is_builtin(p.as_ptr()) })
}

fn run(
    session: &Session,
    op: c_int,
    func: u32,
    ret: u32,
    typmod: i32,
    args: &[(u32, Option<&str>)],
) -> Outcome {
    run_parts(session, op, func, ret, typmod, args).0
}

/// The outcome, and the parts a literal was split into.
fn run_parts(
    session: &Session,
    op: c_int,
    func: u32,
    ret: u32,
    typmod: i32,
    args: &[(u32, Option<&str>)],
) -> (Outcome, Option<String>) {
    // FUNC_MAX_ARGS.
    if args.len() > 100 || args.iter().filter_map(|a| a.1).map(str::len).sum::<usize>() > MAX_INPUT
    {
        return (Outcome::Unknown, None);
    }
    // A NUL byte: no PostgreSQL text holds one.
    let Ok(texts) = args
        .iter()
        .map(|(_, text)| text.map(CString::new).transpose())
        .collect::<Result<Vec<_>, _>>()
    else {
        return (Outcome::Unknown, None);
    };
    let ffi: Vec<ShimEvalArg> = args
        .iter()
        .zip(&texts)
        .map(|((type_oid, _), text)| ShimEvalArg {
            type_oid: *type_oid,
            text: text.as_ref().map_or(std::ptr::null(), |t| t.as_ptr()),
        })
        .collect();
    // (A zone that is no text of the server's isn't known.)
    let timezone = session
        .timezone
        .as_deref()
        .and_then(|z| CString::new(z).ok());
    let session = ShimEvalSession {
        date_style: session.date_style as c_int,
        date_order: session.date_order as c_int,
        interval_style: session.interval_style as c_int,
        timezone: timezone.as_ref().map_or(std::ptr::null(), |z| z.as_ptr()),
        float_digits: session.float_digits,
        bytea_escape: session.bytea_escape,
    };
    let _guard = crate::LOCK.lock().unwrap_or_else(|e| e.into_inner());
    crate::stack::with_stack(|| {
        let nargs = ffi.len() as c_int;
        // SAFETY: `ffi`, `session` and the strings they point to outlive the
        // call, and the lock makes it the only one.
        let result = unsafe { shim_eval(op, func, ret, typmod, nargs, ffi.as_ptr(), &session) };
        // SAFETY: the strings are NULL or NUL-terminated, until freed.
        let string = |p: *const c_char| {
            (!p.is_null()).then(|| {
                unsafe { CStr::from_ptr(p) }
                    .to_str()
                    .map(str::to_owned)
                    .ok()
            })
        };
        let outcome = match (result.status, string(result.text).flatten()) {
            (0, Some(value)) => Outcome::Value(value),
            (1, _) => Outcome::Null,
            (2, Some(message)) => Outcome::Error(EvalError {
                sqlstate: unsafe { CStr::from_ptr(result.sqlstate.as_ptr()) }
                    .to_string_lossy()
                    .into_owned(),
                message,
                detail: string(result.detail).flatten(),
            }),
            _ => Outcome::Unknown,
        };
        let parts = string(result.parts).flatten();
        // SAFETY: freed once.
        unsafe { shim_eval_free(result) };
        (outcome, parts)
    })
}
