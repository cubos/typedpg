//! The text of the constants a stored expression holds: PG keeps a constant as
//! its value, and `get_const_expr` prints it through the type's output
//! function (`float8out`'s shortest digits, `numeric_out`'s display scale,
//! `date_out` in the session's DateStyle, `jsonb_out`'s normalized object…),
//! while the analyzer keeps the literal as written. The built-in types' is
//! PostgreSQL's own ([`crate::eval`]).

use typedpg_pg_query::eval::Parts;

use crate::eval::{self, Session};
use crate::oid::PgTypeOid;
use crate::pg_catalog::{PgCatalog, TypType, oid};

/// The text wanted of a constant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    /// The output function's, under the migrations' session's settings.
    Session,
    /// The one that reads as the same value under every setting.
    Canonical,
}

/// What the output function of type `t` prints for the value literal `v`
/// reads as (its input function, then its output function, under the
/// migrations' session's settings); `None` where that is not known here.
pub(crate) fn output(interp: &PgCatalog, t: PgTypeOid, v: &str) -> Option<String> {
    text_of(interp, &Session::declared(interp), t, v, Style::Session)
}

/// The text of the value literal `v` of type `t`, read by `session`, that
/// reads as the same value under every setting — the text a stored literal
/// is kept as. `None` where the value isn't known here.
pub(crate) fn canonical(
    interp: &PgCatalog,
    session: &Session,
    t: PgTypeOid,
    v: &str,
) -> Option<String> {
    text_of(interp, session, t, v, Style::Canonical)
}

/// Whether the constants of type `t` are read under the session's settings: a
/// datetime type, or an array, range or domain of one.
pub(crate) fn depends_on_settings(interp: &PgCatalog, t: PgTypeOid) -> bool {
    let base = interp.unwrap_domain(t);
    eval::depends_on_settings(base)
        || element_type(interp, base).is_some_and(|elem| depends_on_settings(interp, elem))
}

/// The element type of the true array type `t`.
fn element_type(interp: &PgCatalog, t: PgTypeOid) -> Option<PgTypeOid> {
    interp
        .get_type(t)?
        .typelem
        .filter(|elem| interp.array_type_of(*elem) == Some(t))
}

/// [`output`] / [`canonical`].
fn text_of(
    interp: &PgCatalog,
    session: &Session,
    t: PgTypeOid,
    v: &str,
    style: Style,
) -> Option<String> {
    let base = interp.unwrap_domain(t);
    if eval::carries(base) {
        let (_, value) = eval::input(session, base, None, v).value()?;
        return match style {
            Style::Session => eval::output(&Session::of_migrations(interp), base, &value),
            Style::Canonical => Some(value),
        };
    }
    if base == oid::UNKNOWN || interp.get_type(base)?.typtype == TypType::Enum {
        return Some(v.to_owned());
    }
    if let Some(elem) = element_type(interp, base) {
        let parts = crate::literal_input::array_parts(v, elem, interp)?;
        return array_text(&parts, |e| text_of(interp, session, elem, e, style));
    }
    // xml_out prints the text kept, but a declaration is rewritten.
    (base == oid::XML && !v.trim_start().starts_with("<?xml")).then(|| v.to_owned())
}

/// `array_out` of an array of a type the evaluator doesn't carry, whose
/// elements' output function `text` is.
fn array_text(parts: &Parts, text: impl Fn(&str) -> Option<String>) -> Option<String> {
    /// The elements braced as `lengths` nests them.
    fn braced(lengths: &[i32], items: &mut dyn Iterator<Item = String>) -> Option<String> {
        let Some((n, inner)) = lengths.split_first() else {
            return items.next();
        };
        let items: Option<Vec<String>> = (0..*n).map(|_| braced(inner, items)).collect();
        Some(format!("{{{}}}", items?.join(",")))
    }
    let quoted = |e: &Option<String>| match e {
        None => Some("NULL".to_owned()),
        Some(e) => Some(format!(
            "\"{}\"",
            text(e)?.replace('\\', r"\\").replace('"', r#"\""#)
        )),
    };
    let items: Vec<String> = parts.items.iter().map(quoted).collect::<Option<_>>()?;
    let dimensions = parts.dimensions();
    let bounds: String = dimensions
        .iter()
        .map(|(lower, n)| format!("[{lower}:{}]", lower + n - 1))
        .collect();
    let lengths: Vec<i32> = dimensions.iter().map(|(_, n)| *n).collect();
    let literal = if lengths.is_empty() {
        "{}".to_owned()
    } else {
        format!("{bounds}={}", braced(&lengths, &mut items.into_iter())?)
    };
    // Quoted where it has to be, as an array of texts is.
    let (_, text) = eval::input(&Session::UNKNOWN, oid::TEXTARRAY, None, &literal).value()?;
    Some(text)
}
