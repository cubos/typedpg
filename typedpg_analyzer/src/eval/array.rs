//! Arrays built of constants, taken apart and joined: what `ExecEvalArrayExpr`,
//! `array_get_element` / `array_get_slice` and `array_cat` do, over the parts
//! PostgreSQL's `array_in` splits a value into.

use typedpg_pg_query::eval as pg;

use super::allowed;
use crate::oid::PgTypeOid;
use crate::pg_catalog::PgCatalog;

/// An array's lower bound and length by dimension, and its elements in order
/// (`None`: NULL).
pub(crate) struct Array {
    pub(crate) dimensions: Vec<(i32, i32)>,
    pub(crate) items: Vec<Option<String>>,
}

/// The element type of the array type `t`, whose values the evaluator carries.
pub(super) fn element(interp: &PgCatalog, t: PgTypeOid) -> Option<PgTypeOid> {
    let elem = interp.get_type(t)?.typelem?;
    (allowed::carried(t) && interp.array_type_of(elem) == Some(t)).then_some(elem)
}

/// How many elements `dimensions` hold.
fn count(dimensions: &[(i32, i32)]) -> usize {
    match dimensions {
        [] => 0,
        d => d
            .iter()
            .map(|(_, n)| usize::try_from(*n).unwrap_or(0))
            .product(),
    }
}

impl Array {
    /// The value `text` of an array type of elements `elem`.
    pub(crate) fn read(interp: &PgCatalog, elem: PgTypeOid, text: &str) -> Option<Array> {
        let parts = crate::literal_input::array_parts(text, elem, interp)?;
        Some(Array {
            dimensions: parts.dimensions(),
            items: parts.items,
        })
    }

    /// As `array_out` writes it, of the array type `t` over `elem`.
    pub(crate) fn write(
        &self,
        interp: &PgCatalog,
        t: PgTypeOid,
        elem: PgTypeOid,
    ) -> Option<String> {
        fn braced(
            lengths: &[(i32, i32)],
            delimiter: char,
            items: &mut std::slice::Iter<'_, Option<String>>,
            out: &mut String,
        ) {
            let Some(((_, n), inner)) = lengths.split_first() else {
                match items.next() {
                    Some(Some(item)) => {
                        out.push('"');
                        out.push_str(&item.replace('\\', r"\\").replace('"', r#"\""#));
                        out.push('"');
                    }
                    _ => out.push_str("NULL"),
                }
                return;
            };
            out.push('{');
            for i in 0..*n {
                if i > 0 {
                    out.push(delimiter);
                }
                braced(inner, delimiter, items, out);
            }
            out.push('}');
        }
        if count(&self.dimensions) != self.items.len() {
            return None;
        }
        let mut literal = String::new();
        if self.items.is_empty() {
            literal.push_str("{}");
        } else {
            for (lower, n) in &self.dimensions {
                literal.push_str(&format!("[{lower}:{}]", lower.checked_add(n - 1)?));
            }
            literal.push('=');
            let delimiter = char::from(interp.get_type(elem)?.typdelim as u32 as u8);
            braced(
                &self.dimensions,
                delimiter,
                &mut self.items.iter(),
                &mut literal,
            );
        }
        match pg::input(&pg::Session::default(), t.get(), None, &literal) {
            pg::Outcome::Value(text) => Some(text),
            _ => None,
        }
    }

    /// `ARRAY[…]` of elements, or of arrays (whose dimensions have to match).
    pub(super) fn of(items: Vec<Option<String>>) -> Array {
        let dimensions = match i32::try_from(items.len()) {
            Ok(n) if n > 0 => vec![(1, n)],
            _ => Vec::new(),
        };
        Array { dimensions, items }
    }

    pub(super) fn nested(arrays: Vec<Array>) -> Option<Array> {
        let n = i32::try_from(arrays.len()).ok()?;
        let inner = arrays.first()?.dimensions.clone();
        if arrays.iter().any(|a| a.dimensions != inner) {
            return None;
        }
        if inner.is_empty() {
            return Some(Array::of(Vec::new()));
        }
        Some(Array {
            dimensions: std::iter::once((1, n)).chain(inner).collect(),
            items: arrays.into_iter().flat_map(|a| a.items).collect(),
        })
    }

    /// `array[i][j]…` (array_get_element): NULL outside the bounds.
    pub(super) fn get(&self, subscripts: &[i32]) -> Option<String> {
        if subscripts.len() != self.dimensions.len() || self.items.is_empty() {
            return None;
        }
        let mut at = 0;
        for (i, (lower, n)) in subscripts.iter().zip(&self.dimensions) {
            let offset = i64::from(*i) - i64::from(*lower);
            if !(0..i64::from(*n)).contains(&offset) {
                return None;
            }
            at = at * usize::try_from(*n).ok()? + usize::try_from(offset).ok()?;
        }
        self.items.get(at)?.clone()
    }

    /// `array[l:u]…` (array_get_slice): what it holds within the bounds, an
    /// omitted one being the array's own; numbered from 1.
    pub(super) fn slice(&self, bounds: &[(Option<i32>, Option<i32>)]) -> Array {
        let empty = || Array::of(Vec::new());
        if self.dimensions.len() < bounds.len() || self.items.is_empty() {
            return empty();
        }
        let mut dimensions = Vec::new();
        let mut kept: Vec<usize> = vec![0];
        for (d, (lower, n)) in self.dimensions.iter().enumerate() {
            let (from, to) = bounds.get(d).copied().unwrap_or((None, None));
            let first = from.map_or(0, |f| (i64::from(f) - i64::from(*lower)).max(0));
            let last = to.map_or(i64::from(*n), |t| {
                (i64::from(t) - i64::from(*lower) + 1).min(i64::from(*n))
            });
            if first >= last {
                return empty();
            }
            let range = usize::try_from(first).unwrap_or(0)..usize::try_from(last).unwrap_or(0);
            let width = usize::try_from(*n).unwrap_or(0);
            dimensions.push((1, i32::try_from(range.len()).unwrap_or(0)));
            kept = kept
                .iter()
                .flat_map(|at| range.clone().map(move |i| at * width + i))
                .collect();
        }
        Array {
            dimensions,
            items: kept.into_iter().map(|i| self.items[i].clone()).collect(),
        }
    }

    /// `self || other` (array_cat). `None` when their dimensions don't match.
    pub(super) fn joined(self, other: Array) -> Option<Array> {
        if other.dimensions.is_empty() {
            return Some(self);
        }
        if self.dimensions.is_empty() {
            return Some(other);
        }
        let (a, b) = (&self.dimensions, &other.dimensions);
        let dimensions = if a.len() == b.len() && a[1..] == b[1..] {
            let ((lower, n), (_, m)) = (a[0], b[0]);
            std::iter::once((lower, n.checked_add(m)?))
                .chain(a[1..].iter().copied())
                .collect()
        } else if *a == b[1..] {
            let (lower, n) = b[0];
            std::iter::once((lower, n.checked_add(1)?))
                .chain(a.iter().copied())
                .collect()
        } else if a[1..] == *b {
            let (lower, n) = a[0];
            std::iter::once((lower, n.checked_add(1)?))
                .chain(b.iter().copied())
                .collect()
        } else {
            return None;
        };
        Some(Array {
            dimensions,
            items: self.items.into_iter().chain(other.items).collect(),
        })
    }

    /// `array || element`, or `element || array` (array_append,
    /// array_prepend). `None` when it isn't one-dimensional.
    pub(super) fn with(mut self, element: Option<String>, first: bool) -> Option<Array> {
        match self.dimensions.as_mut_slice() {
            [] => return Some(Array::of(vec![element])),
            [(_, n)] => *n = n.checked_add(1)?,
            _ => return None,
        }
        let at = if first { 0 } else { self.items.len() };
        self.items.insert(at, element);
        Some(self)
    }

    /// The arrays of its last `slice` dimensions, in order
    /// (array_create_iterator).
    pub(crate) fn slices(self, slice: usize) -> Option<Vec<Array>> {
        let at = self.dimensions.len().checked_sub(slice)?;
        let dimensions = self.dimensions[at..].to_vec();
        let size = count(&dimensions).max(1);
        Some(
            self.items
                .chunks(size)
                .map(|items| Array {
                    dimensions: dimensions.clone(),
                    items: items.to_vec(),
                })
                .collect(),
        )
    }
}
