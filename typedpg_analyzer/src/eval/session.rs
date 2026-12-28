//! The settings what is evaluated runs under: `DateStyle`, `IntervalStyle`
//! and `TimeZone`, which change how dates, times and intervals are read,
//! printed and computed.

use typedpg_pg_query::eval as pg;
use typedpg_pg_query::eval::{DateOrder, DateStyle, IntervalStyle};

use crate::ddl::session::TimeZone;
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
}

impl Session {
    /// An application's, of which nothing is known.
    pub(crate) const UNKNOWN: Session = Session {
        date: None,
        interval: None,
        timezone: None,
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
            };
        }
        Session {
            date: interp.datestyle.declared().copied().flatten(),
            interval: interp.intervalstyle.of_new_session().copied().flatten(),
            timezone: interp.timezone.declared().and_then(zone),
        }
    }

    /// The migrations' own session, whose settings a stored expression is
    /// printed under.
    pub(crate) fn of_migrations(interp: &PgCatalog) -> Session {
        Session {
            date: interp.datestyle.get(),
            interval: interp.intervalstyle.get(),
            timezone: zone(&interp.timezone.get()),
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

    /// What `f` gives under every value of the settings not known here:
    /// nothing certain when they give different results, unless each is an error.
    fn under(
        &self,
        dates: &[(DateStyle, DateOrder)],
        intervals: &[IntervalStyle],
        f: impl Fn(&pg::Session) -> pg::Outcome,
    ) -> pg::Outcome {
        let mut result = None;
        for &(date_style, date_order) in self.date.as_ref().map_or(dates, std::slice::from_ref) {
            for &interval_style in self
                .interval
                .as_ref()
                .map_or(intervals, std::slice::from_ref)
            {
                let one = f(&pg::Session {
                    date_style,
                    date_order,
                    interval_style,
                    timezone: self.timezone.clone(),
                });
                match &result {
                    None => result = Some(one),
                    Some(other) if *other == one => {}
                    // It fails whichever they are: with the message of
                    // PostgreSQL's defaults, the first ones.
                    Some(pg::Outcome::Error(_)) if matches!(one, pg::Outcome::Error(_)) => {}
                    Some(_) => return pg::Outcome::Unknown,
                }
            }
        }
        result.unwrap_or(pg::Outcome::Unknown)
    }

    /// `text` read by type `t`'s input function under `typmod`.
    pub(super) fn input(&self, t: PgTypeOid, typmod: Option<i32>, text: &str) -> pg::Outcome {
        let (dates, intervals) = match t {
            oid::INTERVAL => (
                ANY_STYLE,
                &[IntervalStyle::Postgres, IntervalStyle::SqlStandard][..],
            ),
            _ if depends_on_settings(t) => (
                &[
                    (DateStyle::Iso, DateOrder::Mdy),
                    (DateStyle::Iso, DateOrder::Dmy),
                    (DateStyle::Iso, DateOrder::Ymd),
                ][..],
                ANY_INTERVAL_STYLE,
            ),
            _ => (ANY_STYLE, ANY_INTERVAL_STYLE),
        };
        self.under(dates, intervals, |s| pg::input(s, t.get(), typmod, text))
    }

    /// `value`, of type `t`, printed by its output function.
    pub(super) fn output(&self, t: PgTypeOid, value: &str) -> pg::Outcome {
        const DATES: &[(DateStyle, DateOrder)] = &[
            (DateStyle::Iso, DateOrder::Mdy),
            (DateStyle::Sql, DateOrder::Mdy),
            (DateStyle::Sql, DateOrder::Dmy),
            (DateStyle::Postgres, DateOrder::Mdy),
            (DateStyle::Postgres, DateOrder::Dmy),
            (DateStyle::German, DateOrder::Dmy),
        ];
        const INTERVALS: &[IntervalStyle] = &[
            IntervalStyle::Postgres,
            IntervalStyle::PostgresVerbose,
            IntervalStyle::SqlStandard,
            IntervalStyle::Iso8601,
        ];
        let (dates, intervals) = match t {
            oid::DATE | oid::TIMESTAMP | oid::TIMESTAMPTZ => (DATES, ANY_INTERVAL_STYLE),
            oid::INTERVAL => (ANY_STYLE, INTERVALS),
            _ => (ANY_STYLE, ANY_INTERVAL_STYLE),
        };
        self.under(dates, intervals, |s| pg::output(s, t.get(), value))
    }

    /// Function `func`, which depends on no other setting than `TimeZone`,
    /// over `args`.
    pub(super) fn call(
        &self,
        func: u32,
        ret: PgTypeOid,
        args: &[(u32, Option<&str>)],
    ) -> pg::Outcome {
        self.under(ANY_STYLE, ANY_INTERVAL_STYLE, |s| {
            pg::call(s, func, ret.get(), args)
        })
    }
}

/// The zone the setting names, if known.
fn zone(setting: &TimeZone) -> Option<String> {
    match setting {
        TimeZone::Set(zone) => Some(zone.clone()),
        TimeZone::Unknown => None,
    }
}

/// Where the style makes no difference.
const ANY_STYLE: &[(DateStyle, DateOrder)] = &[(DateStyle::Iso, DateOrder::Mdy)];
const ANY_INTERVAL_STYLE: &[IntervalStyle] = &[IntervalStyle::Postgres];

/// Whether the values of the built-in type `t` are read or printed under the
/// session's settings.
pub(crate) fn depends_on_settings(t: PgTypeOid) -> bool {
    matches!(
        t,
        oid::DATE | oid::TIME | oid::TIMETZ | oid::TIMESTAMP | oid::TIMESTAMPTZ | oid::INTERVAL
    )
}
