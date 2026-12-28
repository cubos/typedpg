//! The settings what is evaluated runs under: `DateStyle`, `IntervalStyle`
//! and `TimeZone`, which change how dates, times and intervals are read,
//! printed and computed, and `extra_float_digits` and `bytea_output`, which
//! change how floating-point numbers and bytes are printed.

use typedpg_pg_query::eval as pg;
use typedpg_pg_query::eval::{DateOrder, DateStyle, IntervalStyle};

use super::allowed;
use crate::ddl::session::{Guc, TimeZone};
use crate::oid::PgTypeOid;
use crate::pg_catalog::{PgCatalog, oid};

/// A session's settings, as far as they are known: what one that isn't
/// changes is unknown.
#[derive(Clone, Debug)]
pub(crate) struct Session {
    date: Option<(DateStyle, DateOrder)>,
    interval: Option<IntervalStyle>,
    /// `None` too for a zone whose offset isn't known.
    timezone: Option<String>,
    float_digits: Option<i32>,
    bytea_escape: Option<bool>,
}

impl Session {
    /// An application's, of which nothing is known.
    pub(crate) const UNKNOWN: Session = Session {
        date: None,
        interval: None,
        timezone: None,
        float_digits: None,
        bytea_escape: None,
    };

    /// The session that runs what is analyzed: the migrations' own while they
    /// are applied, else one the database starts (`ALTER DATABASE ... SET`).
    ///
    /// A setting nothing sets has PostgreSQL's default in the migrations'
    /// session. In an application's, `DateStyle` and `TimeZone` are unknown
    /// then: `initdb` writes them in the server's configuration after the
    /// machine's locale and zone, and a client may have its own.
    pub(crate) fn of(interp: &PgCatalog) -> Session {
        if interp.in_migration {
            return Session {
                date: interp.datestyle.certain().copied().flatten(),
                interval: interp.intervalstyle.certain().copied().flatten(),
                timezone: interp.timezone.certain().and_then(zone),
                float_digits: interp.float_digits.certain().copied().flatten(),
                bytea_escape: interp.bytea_escape.certain().copied().flatten(),
            };
        }
        fn get<T: Clone + PartialEq>(guc: &Guc<Option<T>>) -> Option<T> {
            guc.of_new_session().cloned().flatten()
        }
        Session {
            date: interp.datestyle.declared().copied().flatten(),
            interval: get(&interp.intervalstyle),
            timezone: interp.timezone.declared().and_then(zone),
            float_digits: get(&interp.float_digits),
            bytea_escape: get(&interp.bytea_escape),
        }
    }

    /// The migrations' own session, whose settings a stored expression is
    /// printed under.
    pub(crate) fn of_migrations(interp: &PgCatalog) -> Session {
        Session {
            date: interp.datestyle.get(),
            interval: interp.intervalstyle.get(),
            timezone: zone(&interp.timezone.get()),
            float_digits: interp.float_digits.get(),
            bytea_escape: interp.bytea_escape.get(),
        }
    }

    /// [`Session::of`], what the server's configuration says unknown in a
    /// migration too: for a value that is kept, and claims made of it,
    /// wherever the server is.
    pub(crate) fn declared(interp: &PgCatalog) -> Session {
        let mut session = Session::of(interp);
        if interp.in_migration {
            session.date = interp.datestyle.set_here().copied().flatten();
            session.timezone = interp.timezone.set_here().and_then(zone);
        }
        session
    }

    /// What `f` gives under the session's settings, and under every one of
    /// `candidates` for those not known here: nothing certain when they give
    /// different results, unless each is an error.
    fn under(
        &self,
        candidates: &Candidates,
        f: impl Fn(&pg::Session) -> pg::Outcome,
    ) -> pg::Outcome {
        fn of<'a, T>(known: &'a Option<T>, candidates: &'a [T]) -> &'a [T] {
            known.as_ref().map_or(candidates, std::slice::from_ref)
        }
        let mut result = None;
        for &(date_style, date_order) in of(&self.date, candidates.dates) {
            for &interval_style in of(&self.interval, candidates.intervals) {
                for &float_digits in of(&self.float_digits, candidates.float_digits) {
                    for &bytea_escape in of(&self.bytea_escape, candidates.bytea_escape) {
                        let one = f(&pg::Session {
                            date_style,
                            date_order,
                            interval_style,
                            timezone: self.timezone.clone(),
                            float_digits,
                            bytea_escape,
                        });
                        match &result {
                            None => result = Some(one),
                            Some(other) if *other == one => {}
                            // It fails whichever they are: with the message of
                            // PostgreSQL's defaults, the first ones.
                            Some(pg::Outcome::Error(_)) if matches!(one, pg::Outcome::Error(_)) => {
                            }
                            Some(_) => return pg::Outcome::Unknown,
                        }
                    }
                }
            }
        }
        result.unwrap_or(pg::Outcome::Unknown)
    }

    /// `text` read by type `t`'s input function under `typmod`.
    pub(super) fn input(&self, t: PgTypeOid, typmod: Option<i32>, text: &str) -> pg::Outcome {
        let mut candidates = Candidates::ONE;
        match allowed::element(t) {
            oid::INTERVAL => {
                candidates.intervals = &[IntervalStyle::Postgres, IntervalStyle::SqlStandard];
            }
            _ if depends_on_settings(t) => {
                candidates.dates = &[
                    (DateStyle::Iso, DateOrder::Mdy),
                    (DateStyle::Iso, DateOrder::Dmy),
                    (DateStyle::Iso, DateOrder::Ymd),
                ];
            }
            _ => {}
        }
        self.under(&candidates, |s| pg::input(s, t.get(), typmod, text))
    }

    /// `value`, of type `t`, printed by its output function.
    pub(super) fn output(&self, t: PgTypeOid, value: &str) -> pg::Outcome {
        self.under(&Candidates::printing([t]), |s| {
            pg::output(s, t.get(), value)
        })
    }

    /// Function `func` over `args`, which depends on no other setting than
    /// `TimeZone` — but, when it `prints` them, those their text depends on.
    pub(super) fn call(
        &self,
        func: u32,
        ret: PgTypeOid,
        args: &[(u32, Option<&str>)],
        prints: bool,
    ) -> pg::Outcome {
        let candidates = if prints {
            Candidates::printing(args.iter().map(|(t, _)| PgTypeOid::from_raw(*t)))
        } else {
            Candidates::ONE
        };
        self.under(&candidates, |s| pg::call(s, func, ret.get(), args))
    }
}

/// The zone the setting names, if known.
fn zone(setting: &TimeZone) -> Option<String> {
    match setting {
        TimeZone::Set(zone) => Some(zone.clone()),
        TimeZone::Unknown => None,
    }
}

/// The values of each setting to evaluate under where it isn't known: one
/// where it makes no difference, else one of each that does.
struct Candidates {
    dates: &'static [(DateStyle, DateOrder)],
    intervals: &'static [IntervalStyle],
    float_digits: &'static [i32],
    bytea_escape: &'static [bool],
}

impl Candidates {
    const ONE: Candidates = Candidates {
        dates: &[(DateStyle::Iso, DateOrder::Mdy)],
        intervals: &[IntervalStyle::Postgres],
        float_digits: &[1],
        bytea_escape: &[false],
    };

    /// To print values of the types `types`.
    fn printing(types: impl IntoIterator<Item = PgTypeOid>) -> Candidates {
        let mut candidates = Candidates::ONE;
        for t in types {
            match allowed::element(t) {
                oid::DATE | oid::TIMESTAMP | oid::TIMESTAMPTZ => {
                    candidates.dates = &[
                        (DateStyle::Iso, DateOrder::Mdy),
                        (DateStyle::Sql, DateOrder::Mdy),
                        (DateStyle::Sql, DateOrder::Dmy),
                        (DateStyle::Postgres, DateOrder::Mdy),
                        (DateStyle::Postgres, DateOrder::Dmy),
                        (DateStyle::German, DateOrder::Dmy),
                    ];
                }
                oid::INTERVAL => {
                    candidates.intervals = &[
                        IntervalStyle::Postgres,
                        IntervalStyle::PostgresVerbose,
                        IntervalStyle::SqlStandard,
                        IntervalStyle::Iso8601,
                    ];
                }
                oid::BYTEA => candidates.bytea_escape = &[false, true],
                e if prints_floats(e) => candidates.float_digits = FLOAT_DIGITS,
                _ => {}
            }
        }
        candidates
    }
}

/// `extra_float_digits`' range; the positive ones print the same.
const FLOAT_DIGITS: &[i32] = &[
    1, 0, -1, -2, -3, -4, -5, -6, -7, -8, -9, -10, -11, -12, -13, -14, -15,
];

/// Whether type `t`'s output function prints `float8`s or `float4`s.
fn prints_floats(t: PgTypeOid) -> bool {
    [
        oid::FLOAT4,
        oid::FLOAT8,
        oid::POINT,
        oid::LSEG,
        oid::PATH,
        oid::BOX,
        oid::POLYGON,
        oid::LINE,
        oid::CIRCLE,
    ]
    .contains(&t)
}

/// Whether the values of the built-in type `t` are read under the session's
/// settings: a date or time, or an array or range of them.
pub(crate) fn depends_on_settings(t: PgTypeOid) -> bool {
    matches!(
        allowed::element(t),
        oid::DATE | oid::TIME | oid::TIMETZ | oid::TIMESTAMP | oid::TIMESTAMPTZ | oid::INTERVAL
    )
}

/// Whether type `t`'s input function (`reads`) or its output function is a
/// stable one, which only an execution runs.
pub(super) fn converts_stably(t: PgTypeOid, reads: bool) -> bool {
    allowed::element(t) != t
        || match t {
            oid::TIME | oid::TIMETZ => reads,
            oid::MONEY | oid::ACLITEM => true,
            _ => depends_on_settings(t),
        }
}
