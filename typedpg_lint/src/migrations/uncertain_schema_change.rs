//! `uncertain_schema_change`: a migration statement after which the
//! analyzer's catalog is uncertain, or more uncertain than before.
//!
//! A `DO` block, procedure or PL/pgSQL function whose effect depends on
//! run-time values (a loop over a table's rows, an `EXECUTE` of a computed
//! string) is not run by the analyzer: it records what the code *may* have
//! changed, and from then on the checks that read those parts assume the
//! widest possibility. The rule names what became uncertain and what that
//! costs, and suggests the declarative statements the analyzer follows.

use std::collections::BTreeSet;

use typedpg_analyzer::{LintRoles, LintUncertainty};
use typedpg_core::quote_identifier;
use typedpg_pg_query::ast::Node as N;

use crate::RawFinding;

/// What `after` adds to `before`: each part that is new, with only the
/// roles it adds when it widens a part `before` already had.
pub(super) fn widened(
    before: &[LintUncertainty],
    after: &[LintUncertainty],
) -> Vec<LintUncertainty> {
    let mut out = Vec::new();
    for part in after {
        if before.contains(part) {
            continue;
        }
        let Some((kind, roles)) = scoped(part) else {
            out.push(part.clone());
            continue;
        };
        let had = before
            .iter()
            .filter_map(scoped)
            .find(|(k, _)| *k == kind)
            .map(|(_, r)| r);
        if let Some(added) = added_roles(had, roles) {
            out.push(match part {
                LintUncertainty::GainedPrivileges(_) => LintUncertainty::GainedPrivileges(added),
                LintUncertainty::LostPrivileges(_) => LintUncertainty::LostPrivileges(added),
                LintUncertainty::Roles(_) => LintUncertainty::Roles(added),
                _ => LintUncertainty::Owners(added),
            });
        }
    }
    out
}

/// The kind and roles of a part that is a set of roles.
fn scoped(part: &LintUncertainty) -> Option<(std::mem::Discriminant<LintUncertainty>, &LintRoles)> {
    match part {
        LintUncertainty::GainedPrivileges(roles)
        | LintUncertainty::LostPrivileges(roles)
        | LintUncertainty::Roles(roles)
        | LintUncertainty::Owners(roles) => Some((std::mem::discriminant(part), roles)),
        _ => None,
    }
}

/// The roles of `after` that `before` lacks, if any.
fn added_roles(before: Option<&LintRoles>, after: &LintRoles) -> Option<LintRoles> {
    match (before, after) {
        (Some(LintRoles::Every), _) => None,
        (_, LintRoles::Every) => Some(LintRoles::Every),
        (None, named) => Some(named.clone()),
        (Some(LintRoles::Named(had)), LintRoles::Named(names)) => {
            let new: Vec<String> = names
                .iter()
                .filter(|name| !had.contains(name))
                .cloned()
                .collect();
            (!new.is_empty()).then_some(LintRoles::Named(new))
        }
    }
}

/// The finding for a statement whose code added `parts` to what the
/// catalog doesn't know. `migration` is the migration's name, for the
/// `migrate accept` advice.
pub(super) fn finding(node: &N, parts: &[LintUncertainty], migration: &str) -> RawFinding {
    let what = list(&parts.iter().map(describe).collect::<Vec<_>>());
    let access = parts.iter().any(|part| {
        !matches!(
            part,
            LintUncertainty::Routines | LintUncertainty::Triggers | LintUncertainty::Settings
        )
    });
    let mut costs: Vec<&str> = Vec::new();
    if parts.contains(&LintUncertainty::Catalog) {
        costs.push(
            "every later query and migration is checked against a schema the database may \
             not have, and role checks (`roles`, `sql!(role = …)`) no longer reject a query for a \
             missing privilege",
        );
    } else {
        if access {
            costs.push(
                "role checks (`roles`, `sql!(role = …)`) assume the most permissive outcome, \
                 so they no longer catch a missing grant or membership of these roles",
            );
        }
        if parts.contains(&LintUncertainty::Routines) {
            costs
                .push("later queries are checked against the routine definitions typedpg last saw");
        }
        if parts.contains(&LintUncertainty::Triggers) {
            costs.push("typedpg keeps assuming the trigger states it last saw");
        }
        if parts.contains(&LintUncertainty::Settings) {
            costs.push("current_setting() of a custom setting is unknown");
        }
    }
    let message = format!(
        "typedpg can't follow what {} does: {what}; from here on {}",
        label(node),
        list(&costs)
    );
    RawFinding {
        span: 0..0,
        message,
        help: Some(help(parts, migration)),
        fix: Vec::new(),
    }
}

fn label(node: &N) -> &'static str {
    match node {
        N::DoStmt(_) => "this DO block",
        N::CallStmt(_) => "the procedure this CALL runs",
        _ => "the code this statement runs",
    }
}

fn help(parts: &[LintUncertainty], migration: &str) -> String {
    let mut ways: Vec<String> = Vec::new();
    let granted: BTreeSet<&str> = parts
        .iter()
        .filter_map(|part| match part {
            LintUncertainty::GainedPrivileges(LintRoles::Named(names)) => Some(names),
            _ => None,
        })
        .flatten()
        .map(String::as_str)
        .collect();
    if !granted.is_empty() {
        let to = names(granted.iter().copied());
        ways.push(format!(
            "grant the privileges explicitly (`GRANT … ON ALL TABLES IN SCHEMA … TO {to}`, or \
             one `GRANT … ON <table> TO {to}` per table) instead of building them in a loop"
        ));
    }
    let groups: BTreeSet<&str> = parts
        .iter()
        .filter_map(|part| match part {
            LintUncertainty::GainedMembership {
                role: LintRoles::Named(names),
                ..
            } => Some(names),
            _ => None,
        })
        .flatten()
        .map(String::as_str)
        .collect();
    if !groups.is_empty() {
        let group = names(groups.iter().copied());
        ways.push(format!(
            "name the members (`GRANT {group} TO role_a, role_b`) instead of granting to \
             roles read from a table"
        ));
    }
    if parts.contains(&LintUncertainty::Routines) {
        ways.push("write each `CREATE OR REPLACE FUNCTION` out instead of building it".to_owned());
    }
    let advice = if ways.is_empty() {
        "rewrite it as plain statements typedpg can follow: the GRANTs, REVOKEs, CREATE ROLEs \
         or ALTERs it runs, without a loop over rows or an EXECUTE of a computed string"
            .to_owned()
    } else {
        format!(
            "rewrite it as plain statements typedpg can follow: {}",
            ways.join("; ")
        )
    };
    format!(
        "{advice}. If this migration has already run, edit the file to the equivalent \
         statements and record it without running it: `cargo typedpg migrate accept \
         {migration}` (`npx typedpg migrate accept {migration}`)"
    )
}

fn describe(part: &LintUncertainty) -> String {
    match part {
        LintUncertainty::GainedPrivileges(roles) => {
            format!("{} may have been granted privileges", subject(roles))
        }
        LintUncertainty::LostPrivileges(roles) => match roles {
            LintRoles::Every => "any role's privileges may have been revoked".to_owned(),
            LintRoles::Named(_) => {
                format!("privileges of {} may have been revoked", subject(roles))
            }
        },
        LintUncertainty::GainedMembership { role, member } => format!(
            "{} may have been made a member of {}",
            subject(member),
            subject(role)
        ),
        LintUncertainty::LostMembership { role, member } => format!(
            "memberships of {} in {} may have been revoked",
            subject(member),
            subject(role)
        ),
        LintUncertainty::Roles(roles) => {
            format!(
                "{} may have been created, altered or dropped",
                subject(roles)
            )
        }
        LintUncertainty::Owners(roles) => match roles {
            LintRoles::Every => "any object may have changed owner".to_owned(),
            LintRoles::Named(_) => {
                format!(
                    "objects may have changed owner to or from {}",
                    subject(roles)
                )
            }
        },
        LintUncertainty::DefaultPrivileges => "default privileges may have changed".to_owned(),
        LintUncertainty::Routines => "functions or procedures may have been redefined".to_owned(),
        LintUncertainty::Triggers => "triggers may have been enabled or disabled".to_owned(),
        LintUncertainty::Settings => "custom settings may have been set".to_owned(),
        LintUncertainty::Catalog => {
            "anything in the schema may have changed (it may run a statement of unknown kind)"
                .to_owned()
        }
    }
}

fn subject(roles: &LintRoles) -> String {
    match roles {
        LintRoles::Every => "any role".to_owned(),
        LintRoles::Named(names) => self::names(names.iter().map(String::as_str)),
    }
}

/// Role names, quoted as PostgreSQL quotes identifiers, joined by commas.
fn names<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let quoted: Vec<String> = names.map(quote_identifier).collect();
    list(&quoted)
}

/// `a`, `a and b`, `a, b and c`.
fn list<S: AsRef<str>>(items: &[S]) -> String {
    match items {
        [] => String::new(),
        [one] => one.as_ref().to_owned(),
        [init @ .., last] => format!(
            "{} and {}",
            init.iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>()
                .join(", "),
            last.as_ref()
        ),
    }
}
