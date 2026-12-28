//! Running PostgreSQL's own functions over constants.
//!
//! [`call`], [`input`] and [`output`] evaluate one built-in function with the
//! code of the release this crate carries (`csrc/pg/eval.c`). Values travel as
//! text, each read and written by its type's own input and output functions.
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
}

unsafe extern "C" {
    fn shim_eval(
        op: c_int,
        func: u32,
        rettype: u32,
        typmod: i32,
        nargs: c_int,
        args: *const ShimEvalArg,
    ) -> ShimEvalResult;
    fn shim_eval_free(result: ShimEvalResult);
    fn shim_is_builtin(prosrc: *const c_char) -> bool;
}

const CALL: c_int = 0;
const INPUT: c_int = 1;
const OUTPUT: c_int = 2;

/// Bytes of argument text one evaluation takes.
const MAX_INPUT: usize = 1024 * 1024;

/// Call function `func`, which must take arguments of exactly the types of
/// `args` and return `ret`, over `args` (`None`: NULL). A strict function
/// must not be given a NULL: the caller knows its result.
pub fn call(func: u32, ret: u32, args: &[(u32, Option<&str>)]) -> Outcome {
    run(CALL, func, ret, -1, args)
}

/// Read `text` as a value of type `ty` with type modifier `typmod` (its input
/// function), written back in its canonical form.
pub fn input(ty: u32, typmod: Option<i32>, text: &str) -> Outcome {
    run(INPUT, 0, ty, typmod.unwrap_or(-1), &[(ty, Some(text))])
}

/// `value`, of type `ty`, as its output function writes it.
pub fn output(ty: u32, value: &str) -> Outcome {
    run(OUTPUT, 0, ty, -1, &[(ty, Some(value))])
}

/// Whether `prosrc` names one of the release's built-in functions (what a
/// `LANGUAGE internal` function may run), imported or not.
pub fn is_builtin(prosrc: &str) -> bool {
    // SAFETY: reads the static table of built-in functions.
    CString::new(prosrc).is_ok_and(|p| unsafe { shim_is_builtin(p.as_ptr()) })
}

fn run(op: c_int, func: u32, ret: u32, typmod: i32, args: &[(u32, Option<&str>)]) -> Outcome {
    // FUNC_MAX_ARGS.
    if args.len() > 100 || args.iter().filter_map(|a| a.1).map(str::len).sum::<usize>() > MAX_INPUT
    {
        return Outcome::Unknown;
    }
    // A NUL byte: no PostgreSQL text holds one.
    let Ok(texts) = args
        .iter()
        .map(|(_, text)| text.map(CString::new).transpose())
        .collect::<Result<Vec<_>, _>>()
    else {
        return Outcome::Unknown;
    };
    let ffi: Vec<ShimEvalArg> = args
        .iter()
        .zip(&texts)
        .map(|((type_oid, _), text)| ShimEvalArg {
            type_oid: *type_oid,
            text: text.as_ref().map_or(std::ptr::null(), |t| t.as_ptr()),
        })
        .collect();
    let _guard = crate::LOCK.lock().unwrap_or_else(|e| e.into_inner());
    crate::stack::with_stack(|| {
        // SAFETY: `ffi` and the strings it points to outlive the call, and
        // the lock makes it the only one.
        let result = unsafe { shim_eval(op, func, ret, typmod, ffi.len() as c_int, ffi.as_ptr()) };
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
        // SAFETY: freed once.
        unsafe { shim_eval_free(result) };
        outcome
    })
}
