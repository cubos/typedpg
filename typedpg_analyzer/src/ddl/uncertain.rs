//! What code the analyzer could not follow may have done to the catalog.
//!
//! A `DO` block, procedure or PL/pgSQL function whose control flow depends
//! on run-time values (a loop over a table's rows, an `EXECUTE` of a
//! computed string, a condition the analyzer can't decide) is not run: the
//! analyzer keeps what certainly ran and records what the rest *may* have
//! changed ([`Uncertain`]), classified statement by statement
//! (`super::symbolic`, `super::calls`).
//!
//! Anything that changes what later analysis reads is not modelled: the
//! schema's structure, routines redefined, privileges or memberships
//! granted or revoked, roles created, altered, dropped or renamed (or
//! their attributes or settings), owners, default privileges, custom
//! settings (`prefix.name` — `current_setting` of one in a body the
//! analyzer follows is read from the catalog, so a change it can't follow
//! would change those decisions), row-level security turned on or off, and
//! trigger states. A migration statement that leaves such a change
//! recorded fails ([`Uncertain::unfollowable`]), naming the code and what
//! it may do — the catalog after it is never read, so no check has to
//! guess between bounds: every check reads the catalog as it certainly is.
//!
//! What changes nothing the analyzer reads stays accepted, recorded only
//! as far as later statements need it: rows written or truncated (nothing
//! recorded), a materialized view refreshed ([`Uncertain::matviews`]), a
//! temporary table created `ON COMMIT DROP`
//! ([`Uncertain::temporary_tables`], with the same-transaction rule in
//! `ddl::apply_migration`), and the narrow statements `classify_statement`
//! lists (`SET CONSTRAINTS`, storage parameters, `ALTER SEQUENCE … RESTART`,
//! `REPACK` without an index, `REINDEX`, `DROP TABLE IF EXISTS pg_temp.…`
//! of a table the catalog lacks).
//!
//! Within the statement that recorded a change, later code still runs
//! against the catalog as it certainly is; an error it then raises may
//! come from the recorded change, so the runners (`super::do_block`)
//! treat it as uncertain instead — the statement fails at its end either
//! way (see `Uncertain::unfollowable`).

use std::collections::BTreeSet;

/// A set of names: some names, or every name. Used for the temporary
/// tables code the analyzer couldn't follow may have created, by name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NameScope {
    pub(crate) all: bool,
    pub(crate) names: BTreeSet<String>,
}

impl NameScope {
    pub(crate) fn is_empty(&self) -> bool {
        !self.all && self.names.is_empty()
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.all || self.names.contains(name)
    }

    pub(crate) fn add(&mut self, name: &str) {
        if !self.all {
            self.names.insert(name.to_owned());
        }
    }

    pub(crate) fn add_all(&mut self) {
        self.all = true;
        self.names.clear();
    }

    pub(crate) fn merge(&mut self, other: &NameScope) {
        if other.all {
            self.add_all();
        } else {
            for name in &other.names {
                self.add(name);
            }
        }
    }
}

/// What code the analyzer couldn't follow may have changed. Empty when the
/// catalog is certain. Each flag but `matviews` and `temporary_tables`
/// makes the migration statement that leaves it set fail (see
/// [`Uncertain::unfollowable`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Uncertain {
    /// Anything may differ: a statement that changes the schema's
    /// structure (creates, alters or drops relations, types, routines,
    /// triggers…), one of unknown kind, a computed `role`,
    /// `session_authorization` or `search_path`, a C function that runs
    /// SQL given as text on another connection (`super::calls`).
    pub(crate) catalog: bool,
    /// Existing routines may have been redefined (`CREATE OR REPLACE` of
    /// a definition the analyzer can't see).
    pub(crate) routines: bool,
    /// Privileges (ACL entries, with grant option, including to or from
    /// PUBLIC) may have been granted or revoked.
    pub(crate) privileges: bool,
    /// Role memberships may have been granted or revoked.
    pub(crate) memberships: bool,
    /// Roles may have been created, altered, dropped or renamed, or
    /// their attributes or settings changed.
    pub(crate) roles: bool,
    /// Object owners may have changed.
    pub(crate) owners: bool,
    /// The default privileges (`pg_default_acl`) may have changed.
    pub(crate) default_acls: bool,
    /// Triggers may have been enabled or disabled (`tgenabled`), but for
    /// the foreign keys' own.
    pub(crate) triggers: bool,
    /// Custom settings (`prefix.name`) may hold values the analyzer
    /// doesn't know.
    pub(crate) settings: bool,
    /// Row-level security (`relrowsecurity`, `relforcerowsecurity`) may
    /// have been turned on or off.
    pub(crate) row_security: bool,
    /// Materialized views may have been refreshed (populated, or emptied
    /// `WITH NO DATA`). Accepted: which views are populated is read, but
    /// only to treat an unpopulated one as certainly empty.
    pub(crate) matviews: bool,
    /// Temporary tables (`ON COMMIT DROP`) that may exist until the
    /// transaction ends, by name (`all`: of names only running the code
    /// tells): a later statement of the transaction naming a relation
    /// without a schema may mean one, and fails (see
    /// `ddl::apply_migration`).
    pub(crate) temporary_tables: NameScope,
}

impl Uncertain {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Uncertain::default()
    }

    /// What code the analyzer couldn't follow may have done that changes
    /// what later analysis reads, as the migration's error says it (`None`
    /// when nothing): the analyzer doesn't model such changes — a
    /// migration statement that may make them fails instead (see
    /// `ddl::apply_migration`).
    pub(crate) fn unfollowable(&self) -> Option<String> {
        // Anything may have changed: the other clauses would only repeat
        // what this one already says.
        if self.catalog {
            return Some(
                "it may create, alter or drop tables, types, routines, triggers or other \
                 objects, or run statements of a kind typedpg can't tell"
                    .to_string(),
            );
        }
        let mut parts: Vec<&'static str> = Vec::new();
        if self.routines {
            parts.push("it may redefine existing functions or procedures");
        }
        if self.privileges {
            parts.push("it may grant or revoke privileges");
        }
        if self.memberships {
            parts.push("it may grant or revoke role memberships");
        }
        if self.roles {
            parts.push(
                "it may create, alter, drop or rename roles, or change their attributes or \
                 settings",
            );
        }
        if self.owners {
            parts.push("it may change object owners");
        }
        if self.default_acls {
            parts.push("it may change default privileges");
        }
        if self.triggers {
            parts.push("it may enable or disable triggers");
        }
        if self.settings {
            parts.push("it may change custom settings typedpg reads");
        }
        if self.row_security {
            parts.push("it may turn row-level security on or off");
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("; "))
        }
    }

    pub(crate) fn merge(&mut self, other: &Uncertain) {
        self.catalog |= other.catalog;
        self.routines |= other.routines;
        self.privileges |= other.privileges;
        self.memberships |= other.memberships;
        self.roles |= other.roles;
        self.owners |= other.owners;
        self.default_acls |= other.default_acls;
        self.triggers |= other.triggers;
        self.settings |= other.settings;
        self.row_security |= other.row_security;
        self.matviews |= other.matviews;
        self.temporary_tables.merge(&other.temporary_tables);
    }
}
