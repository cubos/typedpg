//! Session state set by migrations: the `search_path`,
//! `check_function_bodies` and `allow_system_table_mods` GUCs, and the
//! session's user identity (`SET ROLE`, `SET SESSION AUTHORIZATION`), which
//! `$user` in the search path names.
//!
//! PG keeps `search_path` as a list of schema *names* and resolves it
//! lazily (`recomputeNamespacePath` in `namespace.c`): entries naming a
//! schema that does not exist are skipped, and start to count as soon as the
//! schema is created. The catalog mirrors that by storing the textual
//! setting in [`SearchPathGuc`] and re-deriving the resolved
//! [`PgCatalog::search_path`] OID list whenever the setting or the set of
//! schemas changes.
//!
//! Scoping follows a migration run by the runner — one connection, one
//! transaction per migration (= one `apply_sql` call): `SET` lasts for the
//! session, `SET LOCAL` until the end of the transaction (`COMMIT` /
//! `ROLLBACK` or the end of the `apply_sql` call).

use typedpg_pg_query::ast::{
    self, FuncCall, SelectStmt, TransactionStmt, TransactionStmtKind, VariableSetKind,
    VariableSetStmt,
};

use typedpg_pg_query::eval::{DateOrder, DateStyle, IntervalStyle};

use super::DdlError;
use super::reloptions::parse_bool;
use crate::error::AnalyzeError;
use crate::pg_catalog::PgCatalog;

/// PG 19's predefined roles (`pg_authid` rows every cluster has). Any other
/// `pg_*` name can't be a role: CREATE ROLE reserves the prefix.
pub(crate) const PREDEFINED_ROLES: &[&str] = &[
    "pg_checkpoint",
    "pg_create_subscription",
    "pg_database_owner",
    "pg_execute_server_program",
    "pg_maintain",
    "pg_monitor",
    "pg_read_all_data",
    "pg_read_all_settings",
    "pg_read_all_stats",
    "pg_read_server_files",
    "pg_signal_autovacuum_worker",
    "pg_signal_backend",
    "pg_stat_scan_tables",
    "pg_use_reserved_connections",
    "pg_write_all_data",
    "pg_write_server_files",
];

/// The session's user identity: the session user (`SET SESSION
/// AUTHORIZATION`) and the role on top of it (`SET ROLE`). `None` is the
/// connecting user — unknown to the analyzer — or no role.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Identity {
    session_user: Option<String>,
    role: Option<String>,
}

/// [`Identity`] at session level, and the `SET LOCAL` one for the rest of
/// the transaction.
#[derive(Clone, Debug, Default)]
pub(crate) struct SessionIdentity {
    session: Identity,
    local: Option<Identity>,
    /// The connecting user's name — the migrations' user's — when the
    /// caller told it ([`PgCatalog::set_connecting_user`]).
    connecting_user: Option<String>,
    /// The current database's name, when the caller told it
    /// ([`PgCatalog::set_database_name`]).
    database: Option<String>,
}

impl SessionIdentity {
    fn effective(&self) -> &Identity {
        self.local.as_ref().unwrap_or(&self.session)
    }

    /// Make `role` the effective current role (not the session user):
    /// `CreateSchemaCommand`'s `SetUserIdAndSecContext(owner_uid)` around the
    /// schema's elements.
    pub(crate) fn set_session_role(&mut self, role: Option<String>, is_local: bool) {
        self.update(is_local, |id| id.role = role);
    }

    /// `current_user`, when the migrations named it.
    pub(crate) fn current_user(&self) -> Option<&str> {
        let id = self.effective();
        id.role.as_deref().or(id.session_user.as_deref())
    }

    /// `session_user`, when the migrations named it.
    pub(crate) fn session_user(&self) -> Option<&str> {
        self.effective().session_user.as_deref()
    }

    /// The connecting user's name, when known.
    pub(crate) fn connecting_user(&self) -> Option<&str> {
        self.connecting_user.as_deref()
    }

    /// The current database's name, when known.
    pub(crate) fn database(&self) -> Option<&str> {
        self.database.as_deref()
    }

    /// Name the connecting user: a schema named after it is no longer
    /// pending.
    pub(crate) fn set_connecting_user(&mut self, name: String) {
        self.connecting_user = Some(name);
    }

    fn update(&mut self, is_local: bool, f: impl FnOnce(&mut Identity)) {
        let mut id = self.effective().clone();
        f(&mut id);
        if is_local {
            self.local = Some(id);
        } else {
            // A session-level SET replaces a pending SET LOCAL value.
            self.local = None;
            self.session = id;
        }
    }
}

/// Textual `search_path` settings, from least to most specific.
#[derive(Clone, Debug, Default)]
pub(crate) struct SearchPathGuc {
    /// The server's setting, as the seed recorded it.
    default_setting: String,
    /// Server default: [`Self::default_setting`]'s entries.
    default: Vec<String>,
    /// Value set by a plain `SET search_path` / `set_config(..., false)`.
    session: Option<Vec<String>>,
    /// Value set by `SET LOCAL search_path` / `set_config(..., true)`.
    local: Option<Vec<String>>,
    /// Value `ALTER DATABASE ... SET search_path` gave the database's new
    /// sessions — the application's, not the migrations' own session.
    database: Option<Vec<String>>,
}

impl SearchPathGuc {
    /// The server's `search_path` setting, as text.
    pub(crate) fn with_default(setting: &str) -> Self {
        Self {
            default_setting: setting.to_owned(),
            default: split_identifier_string(setting),
            session: None,
            local: None,
            database: None,
        }
    }

    /// The setting a new session of the database starts with, as text
    /// [`Self::with_default`] reads back.
    pub(crate) fn new_session_setting(&self) -> String {
        match &self.database {
            None => self.default_setting.clone(),
            Some(names) => names
                .iter()
                .map(|n| format!("\"{}\"", n.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(", "),
        }
    }

    /// The setting a new session of `role` starts with, given the role's
    /// own (`ALTER ROLE r SET`) and every role's (`ALTER ROLE ALL SET`):
    /// pg_db_role_setting applies the role's, then the database's, then
    /// every role's, over the server's.
    pub(crate) fn new_session_of<'a>(
        &'a self,
        role: Option<&'a [String]>,
        all_roles: Option<&'a [String]>,
    ) -> &'a [String] {
        role.or(self.database.as_deref())
            .or(all_roles)
            .unwrap_or(&self.default)
    }

    pub(crate) fn new_session(&self) -> &[String] {
        self.database.as_deref().unwrap_or(&self.default)
    }

    /// `current_setting('search_path')`: the setting in effect, as text.
    pub(crate) fn effective_setting(&self) -> String {
        if self.local.is_none() && self.session.is_none() {
            return self.default_setting.clone();
        }
        self.effective()
            .iter()
            .map(|n| typedpg_core::quote_identifier(n))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(crate) fn effective(&self) -> &[String] {
        self.local
            .as_deref()
            .or(self.session.as_deref())
            .unwrap_or(&self.default)
    }
}

/// The custom settings (placeholder variables, `prefix.name`: no server
/// parameter of their own, unless an extension's library defines one) the
/// migrations' session set, with their session values and pending `SET
/// LOCAL` ones. One the session never set is taken as unset — the server's
/// configuration may define some the analyzer can't see.
#[derive(Clone, Debug, Default)]
pub(crate) struct CustomSettings {
    session: std::collections::BTreeMap<String, String>,
    local: std::collections::BTreeMap<String, Option<String>>,
}

impl CustomSettings {
    /// Whether `name` is a custom setting's (a dotted name,
    /// valid_custom_variable_name).
    pub(crate) fn is_custom(name: &str) -> bool {
        name.contains('.')
    }

    /// Its value now: `None` when unset.
    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        match self.local.get(&name) {
            Some(local) => local.as_deref(),
            None => self.session.get(&name).map(String::as_str),
        }
    }

    /// `SET [LOCAL]` (`Some`), or `RESET` / `SET ... TO DEFAULT` (`None`).
    fn set(&mut self, name: &str, value: Option<String>, is_local: bool) {
        let name = name.to_ascii_lowercase();
        if is_local {
            self.local.insert(name, value);
        } else {
            self.local.remove(&name);
            match value {
                Some(value) => self.session.insert(name, value),
                None => self.session.remove(&name),
            };
        }
    }
}

/// A boolean setting with its session value and a pending `SET LOCAL` one.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BoolGuc {
    /// The value its boot / RESET leaves.
    default: bool,
    session: bool,
    local: Option<bool>,
}

impl BoolGuc {
    pub(crate) const fn new(default: bool) -> Self {
        Self {
            default,
            session: default,
            local: None,
        }
    }

    /// The value in effect.
    pub(crate) fn get(&self) -> bool {
        self.local.unwrap_or(self.session)
    }

    /// `SET [LOCAL]` (`value`), or `SET ... TO DEFAULT` / `RESET` (`None`).
    fn set(&mut self, value: Option<bool>, is_local: bool) {
        let value = value.unwrap_or(self.default);
        if is_local {
            self.local = Some(value);
        } else {
            // A session-level SET replaces a pending SET LOCAL value too.
            self.local = None;
            self.session = value;
        }
    }
}

/// The settings a routine's `SET` clauses give it (`proconfig`), as the
/// validator runs under them.
pub(crate) struct RoutineSettings {
    /// Whether the validator checks the body.
    pub(crate) check_bodies: bool,
    /// `search_path`'s value for the validation, when the routine sets one.
    search_path: Option<Vec<String>>,
}

impl RoutineSettings {
    /// ProcedureCreate: with `check_function_bodies` on, the validator runs
    /// under the routine's `proconfig` (its own `SET check_function_bodies
    /// = off` included); with it off, `proconfig` isn't applied and nothing
    /// is checked. Each item replaces an earlier one for the same setting,
    /// and `SET name TO DEFAULT` removes it (`update_proconfig_value`).
    pub(crate) fn of(interp: &PgCatalog, set_items: &[&ast::Node]) -> Self {
        let session = interp.check_function_bodies.get();
        let mut check_bodies = None;
        let mut search_path = None;
        for item in set_items {
            let ast::Node::VariableSetStmt(set) = item else {
                continue;
            };
            let kind = set.kind;
            if set.name.eq_ignore_ascii_case("check_function_bodies") {
                check_bodies = match kind {
                    // FROM CURRENT: the session's value, which is on here.
                    VariableSetKind::VarSetCurrent => Some(session),
                    VariableSetKind::VarSetValue => match set.args.as_slice() {
                        [arg] => const_arg_string(arg.as_ref()).and_then(|v| parse_bool(&v)),
                        _ => None,
                    },
                    _ => None,
                };
            } else if set.name.eq_ignore_ascii_case("search_path") {
                search_path = match kind {
                    VariableSetKind::VarSetCurrent => {
                        Some(interp.search_path_guc.effective().to_vec())
                    }
                    VariableSetKind::VarSetValue => search_path_args(set),
                    _ => None,
                };
            }
        }
        Self {
            check_bodies: session && check_bodies.unwrap_or(true),
            search_path: search_path.filter(|_| session),
        }
    }

    /// Run `f` with the routine's `search_path` in effect, as the validator
    /// of a body given as a string runs (an inline body was parsed before,
    /// under the session's path).
    pub(crate) fn apply<R>(&self, interp: &mut PgCatalog, f: impl FnOnce(&PgCatalog) -> R) -> R {
        let Some(path) = &self.search_path else {
            return f(interp);
        };
        let saved = interp.search_path_guc.clone();
        interp.set_search_path(Some(path.clone()), true);
        let result = f(interp);
        interp.restore_search_path(saved);
        result
    }
}

impl PgCatalog {
    /// Re-derive [`PgCatalog::search_path`] from the textual setting: every
    /// entry naming an existing schema, in order, without duplicates.
    /// Entries naming a schema that does not exist are skipped, as
    /// PostgreSQL skips them — a `search_path` is never an error for that.
    ///
    /// Outside the migrations the setting is a new session's — the server's,
    /// or the database's (`ALTER DATABASE ... SET`): the application's
    /// queries run in sessions of their own, which a migration's `SET
    /// search_path` doesn't reach.
    ///
    /// Tell the catalog the connecting user's name — the role the
    /// migrations run as (see [`PgCatalog::MIGRATIONS_USER`]) — which
    /// `CURRENT_USER` / `SESSION_USER` name in `CREATE SCHEMA AUTHORIZATION`
    /// and `$user` names in the search path. Unknown by default: the
    /// migrations' user is then the bootstrap superuser.
    pub fn set_connecting_user(&mut self, name: &str) {
        self.session_identity.set_connecting_user(name.to_owned());
        self.refresh_search_path();
    }

    /// Tell the catalog the name of the database the migrations run in,
    /// which privilege errors on the database name. Unknown by default.
    pub fn set_database_name(&mut self, name: &str) {
        self.session_identity.database = Some(name.to_owned());
    }

    pub(crate) fn refresh_search_path(&mut self) {
        let mut resolved = Vec::new();
        let setting = if self.in_migration {
            self.search_path_guc.effective()
        } else {
            self.search_path_guc.new_session()
        };
        // recomputeNamespacePath: an explicit `pg_temp` is the session's
        // temporary schema, searched where it's listed; listed first, it's
        // where new objects go even before it exists (activeTempCreationPending
        // — the analyzer creates it right away).
        let mut temp_first = false;
        // recomputeNamespacePath leaves out the schemas the current role
        // has no USAGE on — known for a role the DDL privilege checks
        // apply to (`permissions::restricted`).
        let restricted = self
            .session_identity
            .current_user()
            .filter(|_| self.in_migration)
            .and_then(|name| self.roles.id(name))
            .filter(|&role| super::permissions::restricted(self, role))
            .map(|role| self.roles.name(role).to_owned());
        for name in setting {
            // `$user` is the schema named after current_user: in the
            // migrations' session the role they named, else the connecting
            // user; the application's queries are analyzed as the
            // connecting user. The connecting user is the bootstrap
            // superuser when its name is otherwise unknown
            // (`PgCatalog::MIGRATIONS_USER` is that same role), so `$user`
            // then names the schema named after the bootstrap superuser.
            let name = match name.as_str() {
                "pg_temp" => {
                    match self.temp_namespace.filter(|_| self.in_migration) {
                        Some(temp) if !resolved.contains(&temp) => resolved.push(temp),
                        Some(_) => {}
                        None => temp_first |= resolved.is_empty() && self.in_migration,
                    }
                    continue;
                }
                "$user" => self
                    .session_identity
                    .current_user()
                    .filter(|_| self.in_migration)
                    .or(self.session_identity.connecting_user())
                    .unwrap_or_else(|| self.roles.name(self.roles.bootstrap)),
                other => other,
            };
            if let Some(oid) = self.namespace_oid(name)
                && !resolved.contains(&oid)
                && restricted.as_deref().is_none_or(|role| {
                    self.has_schema_privilege(role, oid, super::acl::Privilege::Usage)
                })
            {
                resolved.push(oid);
            }
        }
        if temp_first && let Ok(temp) = super::util::temp_namespace(self) {
            resolved.insert(0, temp);
        }
        self.search_path = resolved;
    }

    /// The boolean GUC the session tracks by that name, if any.
    fn bool_guc_mut(&mut self, name: &str) -> Option<&mut BoolGuc> {
        if name.eq_ignore_ascii_case("check_function_bodies") {
            Some(&mut self.check_function_bodies)
        } else if name.eq_ignore_ascii_case("allow_system_table_mods") {
            Some(&mut self.allow_system_table_mods)
        } else if name.eq_ignore_ascii_case("row_security") {
            Some(&mut self.row_security_guc)
        } else {
            None
        }
    }

    /// End of the current transaction: `SET LOCAL` values lapse.
    pub(crate) fn end_transaction_scope(&mut self) {
        self.check_function_bodies.local = None;
        self.allow_system_table_mods.local = None;
        self.row_security_guc.local = None;
        self.timezone_utc.local = None;
        self.timezone.local = None;
        self.datestyle.local = None;
        self.intervalstyle.local = None;
        self.float_digits.local = None;
        self.bytea_escape.local = None;
        self.custom_settings.local.clear();
        let local_identity = self.session_identity.local.take().is_some();
        if self.search_path_guc.local.take().is_some() || local_identity {
            self.refresh_search_path();
        }
        // New enum labels are committed.
        self.uncommitted_enum_labels.clear();
        self.enums_created_in_transaction.clear();
        // Relcache entries are rebuilt from the catalogs again.
        self.relcache_index_attnames.clear();
        self.indexes_with_new_relfilenode.clear();
        self.tables_with_new_relfilenode.clear();
        self.transaction_oid_floor = self.next_oid_value();
        // ON COMMIT DROP temporary tables go — those code the analyzer
        // couldn't follow may have created too.
        self.roles.uncertain.temporary_tables = Default::default();
        for table in std::mem::take(&mut self.on_commit_drop).into_inner() {
            crate::ddl::drop::drop_relation_by_oid(self, table);
        }
    }

    /// CREATE SCHEMA element scope: `schema` goes in front of the
    /// current path until [`Self::restore_search_path`] puts back the
    /// returned settings.
    pub(crate) fn push_search_path_front(&mut self, schema: &str) -> SearchPathGuc {
        let saved = self.search_path_guc.clone();
        let mut names = vec![schema.to_owned()];
        names.extend(saved.effective().iter().filter(|n| *n != schema).cloned());
        self.search_path_guc.local = Some(names);
        self.refresh_search_path();
        saved
    }

    /// Extension-script scope (execute_extension_script): the path is
    /// exactly `names` until [`Self::restore_search_path`] puts back the
    /// returned settings.
    pub(crate) fn replace_search_path(&mut self, names: Vec<String>) -> SearchPathGuc {
        let saved = self.search_path_guc.clone();
        self.search_path_guc.local = Some(names);
        self.refresh_search_path();
        saved
    }

    /// The end of an extension script's or a routine's `SET search_path`
    /// scope: its path is reverted, but not a plain `SET` that ran in it,
    /// which replaced it (AtEOXact_GUC keeps a `GUC_SET` value).
    /// An `ALTER DATABASE ... SET` the script ran stays too: it is no
    /// setting of the session.
    pub(crate) fn restore_scoped_search_path(&mut self, saved: SearchPathGuc) {
        let database = self.search_path_guc.database.take();
        let plain_set = self.search_path_guc.local.is_none();
        let session = self.search_path_guc.session.take();
        self.search_path_guc = saved;
        self.search_path_guc.database = database;
        if plain_set {
            self.search_path_guc.local = None;
            self.search_path_guc.session = session;
        }
        self.refresh_search_path();
    }

    pub(crate) fn restore_search_path(&mut self, saved: SearchPathGuc) {
        self.search_path_guc = saved;
        self.refresh_search_path();
    }

    fn set_search_path(&mut self, value: Option<Vec<String>>, is_local: bool) {
        if is_local {
            self.search_path_guc.local = value;
        } else {
            // A session-level SET also replaces any pending SET LOCAL value
            // for the rest of the transaction (PG's GUC stack does the same).
            self.search_path_guc.local = None;
            self.search_path_guc.session = value;
        }
        self.refresh_search_path();
    }
}

/// `SET [LOCAL] ROLE` / `SET [LOCAL] SESSION AUTHORIZATION` (the `role`
/// and `session_authorization` GUCs, which pg_settings doesn't list):
/// `value` is the new name, `None` for DEFAULT / RESET. check_role /
/// check_session_authorization reject a role that doesn't exist; whether
/// the session may take it (membership, a superuser session user) depends
/// on cluster state and is not checked.
fn set_identity(
    interp: &mut PgCatalog,
    setting: &str,
    value: Option<&str>,
    is_local: bool,
) -> Result<(), DdlError> {
    let session_authorization = setting.eq_ignore_ascii_case("session_authorization");
    // SET ROLE NONE (or 'none') is RESET ROLE.
    let value = value.filter(|v| session_authorization || *v != "none");
    if let Some(name) = value
        && !super::roles::role_is_known(interp, name)
    {
        return Err(DdlError::TypeNotFound(super::role_not_exist_message(name)));
    }
    let value = value.map(str::to_owned);
    interp.session_identity.update(is_local, |id| {
        if session_authorization {
            // A new session user comes without a role.
            *id = Identity {
                session_user: value,
                role: None,
            };
        } else {
            id.role = value;
        }
    });
    interp.refresh_search_path();
    Ok(())
}

/// `SET [LOCAL] search_path ...` / `RESET search_path` / `RESET ALL`, and
/// the session identity (`SET ROLE`, `SET SESSION AUTHORIZATION`). Other
/// settings don't influence static analysis and are ignored.
pub(crate) fn variable_set(interp: &mut PgCatalog, stmt: &VariableSetStmt) -> Result<(), DdlError> {
    let kind = stmt.kind;
    if stmt.name.eq_ignore_ascii_case("role")
        || stmt.name.eq_ignore_ascii_case("session_authorization")
    {
        return match kind {
            VariableSetKind::VarSetValue => match stmt.args.as_slice() {
                [arg] => match const_arg_string(arg.as_ref()) {
                    Some(value) => set_identity(interp, &stmt.name, Some(&value), stmt.is_local),
                    None => Ok(()),
                },
                _ => Ok(()),
            },
            VariableSetKind::VarSetDefault | VariableSetKind::VarReset => {
                set_identity(interp, &stmt.name, None, stmt.is_local)
            }
            _ => Ok(()),
        };
    }
    // RESET ALL leaves the identity alone (GUC_NO_RESET_ALL).
    if kind == VariableSetKind::VarResetAll {
        interp.set_search_path(None, false);
        interp.check_function_bodies = BoolGuc::new(true);
        interp.allow_system_table_mods = BoolGuc::new(false);
        interp.timezone_utc = BoolGuc::new(true);
        interp.timezone.reset();
        interp.datestyle.reset();
        interp.intervalstyle.reset();
        interp.float_digits.reset();
        interp.bytea_escape.reset();
        interp.custom_settings = CustomSettings::default();
        return Ok(());
    }
    // The parameter must exist and be settable, and a new value valid.
    let null =
        kind == VariableSetKind::VarSetValue && super::guc::null_arg(&stmt.name, &stmt.args)?;
    if matches!(
        kind,
        VariableSetKind::VarSetValue
            | VariableSetKind::VarSetDefault
            | VariableSetKind::VarSetCurrent
            | VariableSetKind::VarReset
    ) && let Some(setting) = super::guc::check_settable(interp, &stmt.name)?.cloned()
        && kind == VariableSetKind::VarSetValue
        && !null
        && let [arg] = stmt.args.as_slice()
        && let Some(value) = const_arg_string(arg.as_ref())
    {
        super::guc::check_value(interp, &setting, &value)?;
    }
    if stmt.name.eq_ignore_ascii_case("constraint_exclusion")
        || stmt.name.eq_ignore_ascii_case("plan_cache_mode")
    {
        interp.planner_settings_changed = true;
    }
    if CustomSettings::is_custom(&stmt.name) {
        match kind {
            VariableSetKind::VarSetValue => {
                let value = match stmt.args.as_slice() {
                    [arg] => const_arg_string(arg.as_ref()),
                    _ => None,
                };
                match value {
                    Some(value) => {
                        interp
                            .custom_settings
                            .set(&stmt.name, Some(value), stmt.is_local)
                    }
                    None => interp.roles.uncertain.settings = true,
                }
            }
            VariableSetKind::VarSetDefault | VariableSetKind::VarReset => {
                interp.custom_settings.set(&stmt.name, None, stmt.is_local);
            }
            _ => interp.roles.uncertain.settings = true,
        }
        return Ok(());
    }
    if stmt.name.eq_ignore_ascii_case("timezone") {
        let utc = match (kind, stmt.args.as_slice()) {
            (VariableSetKind::VarSetValue, [arg]) => Some(timezone_arg_is_utc(arg.as_ref())),
            (VariableSetKind::VarSetValue, _) => Some(false),
            _ => None,
        };
        if kind != VariableSetKind::VarSetCurrent {
            interp.timezone_utc.set(utc, stmt.is_local);
        }
    }
    if let Some(setting) = ValueSetting::of(interp, stmt, false) {
        if kind != VariableSetKind::VarSetCurrent {
            setting.set(interp, stmt.is_local);
        }
        return Ok(());
    }
    if let Some(guc) = interp.bool_guc_mut(&stmt.name) {
        match kind {
            VariableSetKind::VarSetValue => {
                if let [arg] = stmt.args.as_slice()
                    && let Some(value) = const_arg_string(arg.as_ref()).and_then(|v| parse_bool(&v))
                {
                    guc.set(Some(value), stmt.is_local);
                }
            }
            VariableSetKind::VarSetDefault | VariableSetKind::VarReset => {
                guc.set(None, stmt.is_local);
            }
            _ => {}
        }
        return Ok(());
    }
    if !stmt.name.eq_ignore_ascii_case("search_path") {
        return Ok(());
    }
    match kind {
        VariableSetKind::VarSetValue => {
            if let Some(names) = search_path_args(stmt) {
                interp.set_search_path(Some(names), stmt.is_local);
            }
        }
        VariableSetKind::VarSetDefault | VariableSetKind::VarReset => {
            interp.set_search_path(None, stmt.is_local);
        }
        _ => {}
    }
    Ok(())
}

/// `ALTER DATABASE name SET / RESET ...`: a setting for the database's new
/// sessions (pg_db_role_setting). The analyzer can't tell which database
/// the application connects to, so any name is taken as the migrations'
/// own — the one the application uses. `search_path`, `row_security` and the
/// settings dates and times depend on matter.
pub(crate) fn alter_database_set(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::AlterDatabaseSetStmt,
) -> Result<(), DdlError> {
    let Some(set) = stmt.setstmt.as_ref() else {
        return Ok(());
    };
    let kind = set.kind;
    let is_search_path = set.name.eq_ignore_ascii_case("search_path");
    let is_row_security = set.name.eq_ignore_ascii_case("row_security");
    if kind == VariableSetKind::VarResetAll {
        interp.search_path_guc.database = None;
        interp.database_row_security = None;
        set_new_sessions(interp, Sessions::Database, set);
        interp.refresh_search_path();
        return Ok(());
    }
    // The parameter must exist and be settable, and a new value valid, as
    // for SET.
    let null = kind == VariableSetKind::VarSetValue && super::guc::null_arg(&set.name, &set.args)?;
    if let Some(setting) = super::guc::check_settable(interp, &set.name)?.cloned()
        && kind == VariableSetKind::VarSetValue
        && !null
        && let [arg] = set.args.as_slice()
        && let Some(value) = const_arg_string(arg.as_ref())
    {
        super::guc::check_value(interp, &setting, &value)?;
    }
    set_new_sessions(interp, Sessions::Database, set);
    if is_row_security {
        interp.database_row_security = match kind {
            VariableSetKind::VarSetValue => match set.args.as_slice() {
                [arg] => {
                    const_arg_string(arg.as_ref()).and_then(|v| super::reloptions::parse_bool(&v))
                }
                _ => None,
            },
            // FROM CURRENT: the migrations' session's value now.
            VariableSetKind::VarSetCurrent => Some(interp.row_security_guc.get()),
            _ => None,
        };
        return Ok(());
    }
    if !is_search_path {
        return Ok(());
    }
    interp.search_path_guc.database = match kind {
        VariableSetKind::VarSetValue => match search_path_args(set) {
            Some(names) => Some(names),
            None => return Ok(()),
        },
        // FROM CURRENT: the session's value now.
        VariableSetKind::VarSetCurrent => Some(interp.search_path_guc.effective().to_vec()),
        _ => None,
    };
    interp.refresh_search_path();
    Ok(())
}

/// The schema names of `SET search_path = ...`, when all are constants.
pub(crate) fn search_path_args(stmt: &VariableSetStmt) -> Option<Vec<String>> {
    // Each argument is one schema name: the grammar hands identifiers and
    // string literals over alike, and `flatten_set_variable_args` quotes
    // every one of them (search_path is GUC_LIST_QUOTE), so `SET
    // search_path = 'a, b'` names a single schema `a, b`. PostgreSQL 19's
    // `SET search_path TO NULL` empties it.
    if let [Some(ast::Node::AConst(c))] = stmt.args.as_slice()
        && c.isnull
    {
        return Some(Vec::new());
    }
    stmt.args
        .iter()
        .map(|arg| match arg.as_ref() {
            Some(ast::Node::AConst(c)) => match c.val.as_ref() {
                Some(ast::AConstValue::String(s)) => Some(s.sval.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// `COMMIT` / `ROLLBACK` (and their prepared / savepoint-less variants) end
/// the transaction scope of `SET LOCAL`, and close the transaction's
/// cursors.
pub(crate) fn transaction(interp: &mut PgCatalog, stmt: &TransactionStmt) -> Result<(), DdlError> {
    let kind = stmt.kind;
    if matches!(
        kind,
        TransactionStmtKind::TransStmtCommit
            | TransactionStmtKind::TransStmtRollback
            | TransactionStmtKind::TransStmtPrepare
    ) {
        if kind == TransactionStmtKind::TransStmtRollback {
            interp.cursors.abort();
        } else {
            interp.cursors.commit();
        }
        interp.end_transaction_scope();
    }
    Ok(())
}

/// A top-level `SELECT` in a migration is not analyzed, but
/// `SELECT [pg_catalog.]set_config('search_path', '<list>', <is_local>)` —
/// the form `pg_dump` emits — changes the session's search path. Apply it
/// when all three arguments are constants (anything else can't be known
/// statically). A PL/pgSQL function such a `SELECT` calls runs (see
/// [`super::do_block::select_call`]); what every other routine it calls
/// may change — one called per row of its `FROM`, or that the analyzer
/// can't run — is recorded as uncertain ([`super::calls`]).
pub(crate) fn select_side_effects(
    interp: &mut PgCatalog,
    node: &ast::Node,
    stmt: &SelectStmt,
) -> Result<(), DdlError> {
    let mut ran = Vec::new();
    constant_calls(interp, stmt, &mut ran)?;
    super::calls::record_statement(interp, node, &ran);
    Ok(())
}

/// The calls of [`select_side_effects`]'s `SELECT` without `FROM` or
/// `WHERE`: those it ran go to `ran`.
fn constant_calls(
    interp: &mut PgCatalog,
    stmt: &SelectStmt,
    ran: &mut Vec<*const FuncCall>,
) -> Result<(), DdlError> {
    if !stmt.from_clause.is_empty() || stmt.where_clause.is_some() {
        return Ok(());
    }
    for target in &stmt.target_list {
        let Some(ast::Node::ResTarget(rt)) = target.as_ref() else {
            continue;
        };
        let Some(ast::Node::FuncCall(fc)) = rt.val.as_ref() else {
            continue;
        };
        super::cluster::large_object_calls(interp, fc);
        let call: &FuncCall = fc;
        if postgis_add_to_search_path(interp, fc) {
            ran.push(std::ptr::from_ref(call));
            continue;
        }
        if super::do_block::select_call(interp, fc)? {
            ran.push(std::ptr::from_ref(call));
        }
        // A `set_config` over constants is followed below (what it sets
        // that the analyzer reads).
        let constant_args = fc.args.iter().all(|a| match a {
            Some(ast::Node::AConst(_)) => true,
            Some(ast::Node::TypeCast(c)) => matches!(c.arg, Some(ast::Node::AConst(_))),
            _ => false,
        });
        let names: Vec<&str> = fc
            .funcname
            .iter()
            .filter_map(|n| super::util::node_string(n.as_ref()))
            .collect();
        if constant_args
            && matches!(
                names.as_slice(),
                ["set_config"] | ["pg_catalog", "set_config"]
            )
        {
            ran.push(std::ptr::from_ref(call));
        }
        if let Some((setting, value, is_local)) = constant_identity_set_config(fc) {
            set_identity(interp, &setting, Some(&value), is_local)?;
            continue;
        }
        // What every evaluation of `set_config` / `current_setting` over
        // constants raises.
        let name: Vec<&str> = fc
            .funcname
            .iter()
            .filter_map(|n| super::util::node_string(n.as_ref()))
            .collect();
        if let [proname @ ("set_config" | "current_setting")]
        | ["pg_catalog", proname @ ("set_config" | "current_setting")] = name.as_slice()
        {
            let args: Vec<_> = fc
                .args
                .iter()
                .map(|a| super::guc::ConstArg::of(a.as_ref()))
                .collect();
            super::guc::constant_call_error(interp, proname, &args)?;
        }
        if let Some((setting, value, is_local)) = constant_custom_set_config(fc) {
            interp.custom_settings.set(&setting, Some(value), is_local);
        }
        if let Some((value, is_local)) = constant_named_set_config(fc, "search_path") {
            interp.set_search_path(Some(split_identifier_string(&value)), is_local);
        }
        if let Some((value, is_local)) = constant_named_set_config(fc, "timezone") {
            interp
                .timezone_utc
                .set(Some(timezone_is_utc(&value)), is_local);
            interp.timezone.set(Some(TimeZone::Set(value)), is_local);
        }
        for name in ValueSetting::NAMES {
            if let Some((value, is_local)) = constant_named_set_config(fc, name)
                && let Some(setting) = ValueSetting::named(interp, name, Some(Some(&value)), false)
            {
                setting.set(interp, is_local);
            }
        }
        for name in ["check_function_bodies", "allow_system_table_mods"] {
            if let Some((value, is_local)) = constant_named_set_config(fc, name)
                && let Some(value) = parse_bool(&value)
                && let Some(guc) = interp.bool_guc_mut(name)
            {
                guc.set(Some(value), is_local);
            }
        }
    }
    Ok(())
}

/// PostGIS topology's `topology.AddToSearchPath(schema)`, which its
/// installation script calls with `'topology'`: a PL/pgSQL function reading
/// the server's settings, modeled as it behaves (postgis_topology 3.7.0).
/// The search path it starts from is the database's (`ALTER DATABASE ...
/// SET`), else the configuration file's — taken as not setting one — else
/// the built-in `"$user", public`. Unless that text already contains the
/// quoted schema name, the schema is appended and the database set to the
/// result; either way the session's path becomes it (a plain `SET`, which
/// outlasts the function's own `SET search_path` and the extension
/// script's). `false` when `fc` is no such call over a constant.
fn postgis_add_to_search_path(interp: &mut PgCatalog, fc: &FuncCall) -> bool {
    let name: Vec<&str> = fc
        .funcname
        .iter()
        .filter_map(|n| super::util::node_string(n.as_ref()))
        .collect();
    let (schema, proname) = match name.as_slice() {
        [schema, proname] => (Some(*schema), *proname),
        [proname] => (None, *proname),
        _ => return false,
    };
    if proname != "addtosearchpath" {
        return false;
    }
    let [arg] = fc.args.as_slice() else {
        return false;
    };
    let arg = match arg.as_ref() {
        Some(ast::Node::TypeCast(tc)) => tc.arg.as_ref(),
        other => other,
    };
    let Some(target) = const_arg_string(arg) else {
        return false;
    };
    // The extension's own script calls it before its members are recorded.
    let installing = interp.installing_extension.as_deref() == Some("postgis_topology");
    let from_topology = interp
        .find_functions(schema, proname)
        .into_iter()
        .filter(|p| p.proargtypes.len() == 1)
        .any(|p| installing || interp.extension_of_proc(p.oid) == Some("postgis_topology"));
    if !from_topology {
        return false;
    }
    let render = |names: &[String]| {
        names
            .iter()
            .map(|n| typedpg_core::quote_identifier(n))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut current = match &interp.search_path_guc.database {
        Some(names) => render(names),
        // pg_settings.boot_val.
        None => "\"$user\", public".to_owned(),
    };
    if !current.contains(&typedpg_core::quote_identifier(&target)) {
        current = format!("{current}, {}", typedpg_core::quote_identifier(&target));
        interp.search_path_guc.database = Some(split_identifier_string(&current));
    }
    interp.set_search_path(Some(split_identifier_string(&current)), false);
    true
}

/// A `SET TIME ZONE` / `SET timezone` value: a number of hours, an
/// interval (`INTERVAL '...'`), or a zone name or POSIX specification.
fn timezone_arg_is_utc(arg: Option<&typedpg_pg_query::ast::Node>) -> bool {
    match arg {
        Some(ast::Node::TypeCast(tc)) => match const_arg_string(tc.arg.as_ref()) {
            // An interval: zero when every number in it is.
            Some(value) => value.chars().filter(char::is_ascii_digit).all(|c| c == '0'),
            None => false,
        },
        _ => const_arg_string(arg).is_some_and(|v| timezone_is_utc(&v)),
    }
}

/// Whether TimeZone `value` is a zone with the one fixed offset 0, as
/// check_timezone reads it: a number of hours; a zone of the tz database
/// whose only offset is 0 (`UTC`, `GMT`, `Etc/UTC`, ... — case
/// insensitively); a POSIX specification of offset 0 and no daylight
/// saving time (`+00`, `00:00`, `UTC0`, `<+00>0`, `XXX+0`). Any other
/// zone — even one at 0 today, like `Africa/Abidjan`, which had other
/// offsets before — isn't.
pub(crate) fn timezone_is_utc(value: &str) -> bool {
    let value = value.trim();
    if let Ok(hours) = value.parse::<f64>() {
        return hours == 0.0;
    }
    const UTC_ZONES: &[&str] = &[
        "utc",
        "uct",
        "gmt",
        "gmt0",
        "gmt+0",
        "gmt-0",
        "greenwich",
        "universal",
        "zulu",
        "etc/utc",
        "etc/uct",
        "etc/gmt",
        "etc/gmt0",
        "etc/gmt+0",
        "etc/gmt-0",
        "etc/greenwich",
        "etc/universal",
        "etc/zulu",
    ];
    if UTC_ZONES.contains(&value.to_ascii_lowercase().as_str()) {
        return true;
    }
    // A POSIX specification: an abbreviation (letters, or `<...>`), then
    // the offset — with nothing after it (no daylight saving rule).
    let offset = if let Some(rest) = value.strip_prefix('<') {
        match rest.split_once('>') {
            Some((_, offset)) => offset,
            None => return false,
        }
    } else {
        let letters = value.chars().take_while(char::is_ascii_alphabetic).count();
        if letters != 0 && letters < 3 {
            return false;
        }
        &value[letters..]
    };
    let digits = offset.strip_prefix(['+', '-']).unwrap_or(offset);
    !digits.is_empty()
        && digits.split(':').count() <= 3
        && digits
            .split(':')
            .all(|part| !part.is_empty() && part.chars().all(|c| c == '0'))
}

/// A constant `SET` argument as the string GUC code parses.
pub(crate) fn const_arg_string(arg: Option<&typedpg_pg_query::ast::Node>) -> Option<String> {
    match arg {
        Some(ast::Node::AConst(c)) => match c.val.as_ref()? {
            ast::AConstValue::Integer(i) => Some(i.ival.to_string()),
            ast::AConstValue::Float(f) => Some(f.fval.clone()),
            ast::AConstValue::String(s) => Some(s.sval.clone()),
            ast::AConstValue::Boolean(b) => Some(b.boolval.to_string()),
            ast::AConstValue::BitString(_) => None,
        },
        _ => None,
    }
}

/// `set_config('role' | 'session_authorization', '<name>', <is_local>)`
/// with constant arguments.
fn constant_identity_set_config(fc: &FuncCall) -> Option<(String, String, bool)> {
    let name: Vec<&str> = fc
        .funcname
        .iter()
        .filter_map(|n| super::util::node_string(n.as_ref()))
        .collect();
    if !matches!(
        name.as_slice(),
        ["set_config"] | ["pg_catalog", "set_config"]
    ) {
        return None;
    }
    let [setting, value, is_local] = fc.args.as_slice() else {
        return None;
    };
    let as_const = |n: Option<&typedpg_pg_query::ast::Node>| match n {
        Some(ast::Node::AConst(c)) => c.val.clone(),
        _ => None,
    };
    let Some(ast::AConstValue::String(setting)) = as_const(setting.as_ref()) else {
        return None;
    };
    if !setting.sval.eq_ignore_ascii_case("role")
        && !setting.sval.eq_ignore_ascii_case("session_authorization")
    {
        return None;
    }
    let Some(ast::AConstValue::String(value)) = as_const(value.as_ref()) else {
        return None;
    };
    let is_local = match as_const(is_local.as_ref())? {
        ast::AConstValue::Boolean(b) => b.boolval,
        _ => return None,
    };
    Some((setting.sval, value.sval, is_local))
}

/// What a statement sets one of the settings values are read, printed and
/// computed under to: `None` back to what it is without it, `Some(None)` to
/// what isn't known here.
pub(crate) enum ValueSetting {
    TimeZone(Option<TimeZone>),
    DateStyle(Option<Option<(DateStyle, DateOrder)>>),
    IntervalStyle(Option<Option<IntervalStyle>>),
    FloatDigits(Option<Option<i32>>),
    ByteaEscape(Option<Option<bool>>),
}

impl ValueSetting {
    /// But `TimeZone`, which `SET` takes more than strings for.
    const NAMES: [&str; 4] = [
        "DateStyle",
        "IntervalStyle",
        "extra_float_digits",
        "bytea_output",
    ];

    /// What `stmt` (a `SET`, or the one of an `ALTER DATABASE` or `ALTER
    /// ROLE`, for `new` sessions) sets of them; `FROM CURRENT` sets the
    /// session's value, not known where the server's configuration says it.
    fn of(interp: &PgCatalog, stmt: &VariableSetStmt, new: bool) -> Option<ValueSetting> {
        let name = stmt.name.to_ascii_lowercase();
        let current = stmt.kind == VariableSetKind::VarSetCurrent;
        let value = stmt.kind == VariableSetKind::VarSetValue;
        if current {
            return Some(match name.as_str() {
                "timezone" => {
                    let zone = interp.timezone.set_here().cloned();
                    ValueSetting::TimeZone(Some(zone.unwrap_or(TimeZone::Unknown)))
                }
                "datestyle" => {
                    let style = interp.datestyle.set_here().copied();
                    ValueSetting::DateStyle(Some(style.flatten()))
                }
                "intervalstyle" => ValueSetting::IntervalStyle(Some(interp.intervalstyle.get())),
                "extra_float_digits" => ValueSetting::FloatDigits(Some(interp.float_digits.get())),
                "bytea_output" => ValueSetting::ByteaEscape(Some(interp.bytea_escape.get())),
                _ => return None,
            });
        }
        if name == "timezone" {
            return Some(ValueSetting::TimeZone(value.then(
                || match stmt.args.as_slice() {
                    [arg] => TimeZone::of(interp, arg.as_ref()),
                    _ => TimeZone::Unknown,
                },
            )));
        }
        let text: Option<Vec<String>> = stmt
            .args
            .iter()
            .map(|a| const_arg_string(a.as_ref()))
            .collect();
        let text = text.map(|v| v.join(","));
        ValueSetting::named(interp, &name, value.then_some(text.as_deref()), new)
    }

    /// The one of [`Self::NAMES`] called `name` set to `value`, `Some(None)`
    /// one not known here, in the migrations' session or in `new` ones,
    /// whose DateStyle before it is the server's.
    fn named(
        interp: &PgCatalog,
        name: &str,
        value: Option<Option<&str>>,
        new: bool,
    ) -> Option<ValueSetting> {
        let (current, default) = if new {
            (None, None)
        } else {
            // What an earlier migration declared for new sessions may be what
            // this one started with, and resets to.
            (
                interp.datestyle.certain().copied().flatten(),
                interp.datestyle.reset_value().copied().flatten(),
            )
        };
        let word = value.map(|v| v.map(|v| v.trim().to_ascii_lowercase()));
        Some(match name.to_ascii_lowercase().as_str() {
            "datestyle" => {
                ValueSetting::DateStyle(value.map(|v| parse_datestyle(v?, current, default)))
            }
            "intervalstyle" => ValueSetting::IntervalStyle(word.map(|v| match v?.as_str() {
                "postgres" => Some(IntervalStyle::Postgres),
                "postgres_verbose" => Some(IntervalStyle::PostgresVerbose),
                "sql_standard" => Some(IntervalStyle::SqlStandard),
                "iso_8601" => Some(IntervalStyle::Iso8601),
                _ => None,
            })),
            "extra_float_digits" => ValueSetting::FloatDigits(
                word.map(|v| v?.parse().ok().filter(|d| (-15..=3).contains(d))),
            ),
            "bytea_output" => ValueSetting::ByteaEscape(word.map(|v| match v?.as_str() {
                "escape" => Some(true),
                "hex" => Some(false),
                _ => None,
            })),
            _ => return None,
        })
    }

    /// `SET [LOCAL]`.
    fn set(self, interp: &mut PgCatalog, is_local: bool) {
        match self {
            ValueSetting::TimeZone(v) => interp.timezone.set(v, is_local),
            ValueSetting::DateStyle(v) => interp.datestyle.set(v, is_local),
            ValueSetting::IntervalStyle(v) => interp.intervalstyle.set(v, is_local),
            ValueSetting::FloatDigits(v) => interp.float_digits.set(v, is_local),
            ValueSetting::ByteaEscape(v) => interp.bytea_escape.set(v, is_local),
        }
    }
}

/// `ALTER DATABASE` / `ALTER ROLE ... SET` or `RESET` (`stmt`) of the settings
/// values depend on: what the new sessions of `whose` start with.
pub(crate) fn set_new_sessions(interp: &mut PgCatalog, whose: Sessions, stmt: &VariableSetStmt) {
    if stmt.kind == VariableSetKind::VarResetAll {
        interp.timezone.set_new_sessions(whose, None);
        interp.datestyle.set_new_sessions(whose, None);
        interp.intervalstyle.set_new_sessions(whose, None);
        interp.float_digits.set_new_sessions(whose, None);
        interp.bytea_escape.set_new_sessions(whose, None);
        return;
    }
    match ValueSetting::of(interp, stmt, true) {
        Some(ValueSetting::TimeZone(v)) => interp.timezone.set_new_sessions(whose, v),
        Some(ValueSetting::DateStyle(v)) => interp.datestyle.set_new_sessions(whose, v),
        Some(ValueSetting::IntervalStyle(v)) => interp.intervalstyle.set_new_sessions(whose, v),
        Some(ValueSetting::FloatDigits(v)) => interp.float_digits.set_new_sessions(whose, v),
        Some(ValueSetting::ByteaEscape(v)) => interp.bytea_escape.set_new_sessions(whose, v),
        None => {}
    }
}

/// check_datestyle: the style and field order `value` sets over `current`
/// (a value naming only one of them keeps the other; GERMAN also sets DMY
/// unless an order is named), `DEFAULT` naming the server's `default`.
fn parse_datestyle(
    value: &str,
    current: Option<(DateStyle, DateOrder)>,
    default: Option<(DateStyle, DateOrder)>,
) -> Option<(DateStyle, DateOrder)> {
    let (mut style, mut order) = (None, None);
    for token in split_identifier_string(value) {
        let t = token.to_ascii_lowercase();
        if t == "iso" {
            style = Some(DateStyle::Iso);
        } else if t == "sql" {
            style = Some(DateStyle::Sql);
        } else if t.starts_with("postgres") {
            style = Some(DateStyle::Postgres);
        } else if t == "german" {
            style = Some(DateStyle::German);
            order = order.or(Some(DateOrder::Dmy));
        } else if t == "ymd" {
            order = Some(DateOrder::Ymd);
        } else if t == "dmy" || t.starts_with("euro") {
            order = Some(DateOrder::Dmy);
        } else if t == "mdy" || t == "us" || t.starts_with("noneuro") {
            order = Some(DateOrder::Mdy);
        } else if t == "default" {
            style = style.or(default.map(|d| d.0));
            order = order.or(default.map(|d| d.1));
        }
    }
    Some((
        style.or(current.map(|c| c.0))?,
        order.or(current.map(|c| c.1))?,
    ))
}

/// PostgreSQL's `DateStyle`, `ISO, MDY`: the migrations' session is taken to
/// start with it. (`initdb` writes the server's after its locale.)
pub(crate) const DEFAULT_DATESTYLE: (DateStyle, DateOrder) = (DateStyle::Iso, DateOrder::Mdy);

/// `TimeZone`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TimeZone {
    /// As `SET` was given it: a zone's name or POSIX specification, a number
    /// of hours, or `INTERVAL '…'`.
    Set(String),
    /// Not known here.
    Unknown,
}

impl TimeZone {
    /// What a `SET TIME ZONE` argument sets.
    fn of(interp: &PgCatalog, arg: Option<&ast::Node>) -> TimeZone {
        let text = match arg {
            // `INTERVAL '…' [HOUR TO MINUTE]`, kept as its value
            // (flatten_set_variable_args).
            Some(ast::Node::TypeCast(tc)) => const_arg_string(tc.arg.as_ref()).and_then(|v| {
                let (t, typmod) = crate::nonnull::cast_target_typmod(tc, interp)?;
                let session = crate::eval::Session::of(interp);
                let (_, value) = crate::eval::input(&session, t, typmod, &v).value()?;
                Some(format!("INTERVAL '{value}'"))
            }),
            _ => const_arg_string(arg),
        };
        text.map_or(TimeZone::Unknown, TimeZone::Set)
    }
}

/// Whose new sessions a setting is for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Sessions {
    /// `ALTER DATABASE ... SET`.
    Database,
    /// `ALTER ROLE ALL SET`.
    AllRoles,
    /// `ALTER ROLE r SET`.
    Role(super::roles::RoleId),
}

/// A setting the session tracks: its boot / RESET value, the session's,
/// a `SET LOCAL` one until the transaction ends, and what `ALTER DATABASE`
/// and `ALTER ROLE` make other sessions start with.
#[derive(Clone, Debug)]
pub(crate) struct Guc<T> {
    default: T,
    /// `None`: nothing set it, or it was reset.
    session: Option<T>,
    pub(crate) local: Option<Option<T>>,
    database: Option<T>,
    all_roles: Option<T>,
    roles: std::collections::BTreeMap<super::roles::RoleId, T>,
}

impl<T: Clone + PartialEq> Guc<T> {
    pub(crate) fn new(default: T) -> Self {
        Self {
            default,
            session: None,
            local: None,
            database: None,
            all_roles: None,
            roles: std::collections::BTreeMap::new(),
        }
    }

    /// The value in effect in the migrations' session.
    pub(crate) fn get(&self) -> T {
        self.set_here().unwrap_or(&self.default).clone()
    }

    /// The one the migrations' session set.
    pub(crate) fn set_here(&self) -> Option<&T> {
        self.local.as_ref().unwrap_or(&self.session).as_ref()
    }

    /// The one in effect in the migrations' session, if certain: what an
    /// earlier migration declared for new sessions is in effect only if it
    /// ran in another one.
    pub(crate) fn certain(&self) -> Option<&T> {
        self.set_here().or_else(|| {
            [&self.database, &self.all_roles]
                .into_iter()
                .flatten()
                .chain(self.roles.values())
                .all(|v| *v == self.default)
                .then_some(&self.default)
        })
    }

    /// What `RESET` gives the migrations' session, if certain (see
    /// [`Guc::certain`]).
    pub(crate) fn reset_value(&self) -> Option<&T> {
        [&self.database, &self.all_roles]
            .into_iter()
            .flatten()
            .chain(self.roles.values())
            .all(|v| *v == self.default)
            .then_some(&self.default)
    }

    /// The value declared for an application's session; `None` too when a
    /// role has one of its own, as any may be the application's.
    pub(crate) fn declared(&self) -> Option<&T> {
        let value = self.database.as_ref().or(self.all_roles.as_ref())?;
        self.roles.values().all(|v| v == value).then_some(value)
    }

    /// The value an application's session starts with: the one declared,
    /// else the default.
    pub(crate) fn of_new_session(&self) -> Option<&T> {
        self.declared().or_else(|| {
            let none = self.database.is_none() && self.all_roles.is_none();
            (none && self.roles.values().all(|v| *v == self.default)).then_some(&self.default)
        })
    }

    /// `SET [LOCAL]` (`value`), or `SET ... TO DEFAULT` / `RESET` (`None`).
    fn set(&mut self, value: Option<T>, is_local: bool) {
        if is_local {
            self.local = Some(value);
        } else {
            self.local = None;
            self.session = value;
        }
    }

    /// `RESET ALL`.
    fn reset(&mut self) {
        self.set(None, false);
    }

    /// Role `role` was dropped.
    pub(crate) fn forget_role(&mut self, role: super::roles::RoleId) {
        self.roles.remove(&role);
    }

    fn set_new_sessions(&mut self, whose: Sessions, value: Option<T>) {
        match (whose, value) {
            (Sessions::Database, value) => self.database = value,
            (Sessions::AllRoles, value) => self.all_roles = value,
            (Sessions::Role(role), Some(value)) => {
                self.roles.insert(role, value);
            }
            (Sessions::Role(role), None) => {
                self.roles.remove(&role);
            }
        }
    }
}

/// `set_config('<setting>', '<value>', <is_local>)` with constant
/// arguments.
fn constant_named_set_config(fc: &FuncCall, setting_name: &str) -> Option<(String, bool)> {
    let name: Vec<&str> = fc
        .funcname
        .iter()
        .filter_map(|n| super::util::node_string(n.as_ref()))
        .collect();
    if !matches!(
        name.as_slice(),
        ["set_config"] | ["pg_catalog", "set_config"]
    ) {
        return None;
    }
    let [setting, value, is_local] = fc.args.as_slice() else {
        return None;
    };
    let as_const = |n: Option<&typedpg_pg_query::ast::Node>| match n {
        Some(ast::Node::AConst(c)) => c.val.clone(),
        _ => None,
    };
    let Some(ast::AConstValue::String(setting)) = as_const(setting.as_ref()) else {
        return None;
    };
    if !setting.sval.eq_ignore_ascii_case(setting_name) {
        return None;
    }
    let Some(ast::AConstValue::String(value)) = as_const(value.as_ref()) else {
        return None;
    };
    let is_local = match as_const(is_local.as_ref())? {
        ast::AConstValue::Boolean(b) => b.boolval,
        _ => return None,
    };
    Some((value.sval, is_local))
}

/// `set_config(name, value, is_local)` of a custom setting, all constants.
fn constant_custom_set_config(fc: &FuncCall) -> Option<(String, String, bool)> {
    let name: Vec<&str> = fc
        .funcname
        .iter()
        .filter_map(|n| super::util::node_string(n.as_ref()))
        .collect();
    if !matches!(
        name.as_slice(),
        ["set_config"] | ["pg_catalog", "set_config"]
    ) {
        return None;
    }
    let [setting, value, is_local] = fc.args.as_slice() else {
        return None;
    };
    let as_const = |n: Option<&typedpg_pg_query::ast::Node>| match n {
        Some(ast::Node::AConst(c)) => c.val.clone(),
        Some(ast::Node::TypeCast(tc)) => match tc.arg.as_ref() {
            Some(ast::Node::AConst(c)) => c.val.clone(),
            _ => None,
        },
        _ => None,
    };
    let Some(ast::AConstValue::String(setting)) = as_const(setting.as_ref()) else {
        return None;
    };
    if !CustomSettings::is_custom(&setting.sval) {
        return None;
    }
    let Some(ast::AConstValue::String(value)) = as_const(value.as_ref()) else {
        return None;
    };
    let is_local = match as_const(is_local.as_ref())? {
        ast::AConstValue::Boolean(b) => b.boolval,
        _ => return None,
    };
    Some((setting.sval, value.sval, is_local))
}

/// PG's `SplitIdentifierString(value, ',')` (`varlena.c`): split a GUC list
/// on commas, trimming whitespace; `"..."` entries keep their case (with
/// `""` as an escaped quote), bare ones are downcased.
fn split_identifier_string(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = value.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            break;
        }
        let mut name = String::new();
        if chars.next_if_eq(&'"').is_some() {
            while let Some(c) = chars.next() {
                if c == '"' {
                    if chars.next_if_eq(&'"').is_some() {
                        name.push('"');
                    } else {
                        break;
                    }
                } else {
                    name.push(c);
                }
            }
        } else {
            while let Some(c) = chars.next_if(|&c| c != ',' && !c.is_whitespace()) {
                name.push(c.to_ascii_lowercase());
            }
        }
        out.push(name);
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.next_if_eq(&',').is_none() {
            break;
        }
    }
    out
}

/// `EXPLAIN [(options)] statement` (ExplainQuery): the options are
/// validated (ParseExplainOptionList), then the statement is analyzed and
/// planned — and with ANALYZE, run (without, only its executor is
/// started: see [`crate::resolve::planned_only`]). Planning raises what it
/// raises for a query that runs ([`super::dml::check_executed`]), even
/// for `CREATE TABLE AS ... WITH NO DATA`, whose query EXPLAIN plans
/// anyway.
pub(crate) fn explain(
    interp: &mut PgCatalog,
    stmt: &typedpg_pg_query::ast::ExplainStmt,
) -> Result<(), DdlError> {
    let analyze = explain_options(&stmt.options)
        .map_err(|e| DdlError::Parse(e.to_string()))?
        .analyze;
    let Some(query) = stmt.query.as_ref() else {
        return Ok(());
    };
    match query {
        // ExplainOneUtility explains the cursor's query; no cursor opens.
        ast::Node::DeclareCursorStmt(d) if analyze => super::cursors::check_declare(interp, d),
        ast::Node::CreateTableAsStmt(ctas) if analyze => {
            super::views::create_table_as_planned(interp, ctas, true)
        }
        _ if analyze => super::apply_statement(interp, query),
        _ => crate::resolve::planned_only(|| match query {
            ast::Node::DeclareCursorStmt(d) => super::cursors::check_declare(interp, d),
            ast::Node::ExecuteStmt(e) => super::prepared::execute(interp, e),
            ast::Node::CreateTableAsStmt(ctas) => {
                match ctas.query.as_ref() {
                    // ExplainExecuteQuery revalidates the cached plan.
                    Some(ast::Node::ExecuteStmt(e)) => super::prepared::execute(interp, e),
                    Some(q) => super::dml::check_executed(interp, q),
                    None => Ok(()),
                }
            }
            _ => super::dml::check_executed(interp, query),
        }),
    }
}

/// `LCS_asString` of the first row mark of a SELECT's own locking clauses
/// (`query->rowMarks`; a subquery's are its own): the first clause's first
/// target — the relation it names first, or without `OF` the first
/// relation or subquery of the FROM clause — at the strongest strength a
/// clause asks of it (applyLockingClause keeps one mark per relation).
pub(super) fn first_row_mark_strength(stmt: &ast::Node) -> Option<&'static str> {
    use typedpg_pg_query::ast::LockingClause;
    let ast::Node::SelectStmt(sel) = stmt else {
        return None;
    };
    let clauses: Vec<&LockingClause> = sel
        .locking_clause
        .iter()
        .filter_map(|c| match c.as_ref() {
            Some(ast::Node::LockingClause(lc)) => Some(&**lc),
            _ => None,
        })
        .collect();
    let first = clauses.first()?;
    let names = |lc: &LockingClause| -> Vec<String> {
        lc.locked_rels
            .iter()
            .filter_map(|n| match n.as_ref() {
                Some(ast::Node::RangeVar(rv)) => Some(rv.relname.clone()),
                _ => None,
            })
            .collect()
    };
    let ctes: Vec<&str> = sel
        .with_clause
        .iter()
        .flat_map(|w| &w.ctes)
        .filter_map(|c| match c.as_ref() {
            Some(ast::Node::CommonTableExpr(c)) => Some(c.ctename.as_str()),
            _ => None,
        })
        .collect();
    // No relation or subquery to mark (`SELECT 1 FOR UPDATE`, only
    // functions or WITH queries in FROM): no row mark at all.
    let target = match names(first).into_iter().next() {
        Some(name) => name,
        None => sel
            .from_clause
            .iter()
            .find_map(|item| first_lockable(item.as_ref(), &ctes))?,
    };
    let strongest = clauses
        .iter()
        .filter(|lc| {
            let named = names(lc);
            named.is_empty() || named.contains(&target)
        })
        .max_by_key(|lc| lc.strength as i32)?;
    Some(crate::resolve::lock_strength_name(strongest))
}

/// The name of the first relation or subquery of FROM item `item`, in
/// range-table order (a join's left side first): what a locking clause
/// without `OF` marks first. Functions, VALUES and CTE references take no
/// mark.
fn first_lockable(item: Option<&typedpg_pg_query::ast::Node>, ctes: &[&str]) -> Option<String> {
    match item? {
        ast::Node::RangeVar(rv) => {
            if rv.schemaname.is_empty() && ctes.contains(&rv.relname.as_str()) {
                return None;
            }
            Some(
                rv.alias
                    .as_ref()
                    .map_or_else(|| rv.relname.clone(), |a| a.aliasname.clone()),
            )
        }
        // An unnamed subquery is marked too, though no `OF` can name it.
        ast::Node::RangeSubselect(rs) => Some(
            rs.alias
                .as_ref()
                .map(|a| a.aliasname.clone())
                .unwrap_or_default(),
        ),
        ast::Node::JoinExpr(j) => {
            first_lockable(j.larg.as_ref(), ctes).or_else(|| first_lockable(j.rarg.as_ref(), ctes))
        }
        _ => None,
    }
}

/// What an EXPLAIN's options select.
pub(crate) struct ExplainOptions {
    /// ANALYZE: the statement is run.
    pub(crate) analyze: bool,
    /// The type of the `QUERY PLAN` column (ExplainResultDesc): `json`
    /// for FORMAT JSON, `xml` for FORMAT XML, `text` otherwise.
    pub(crate) result_type: crate::PgTypeOid,
}

/// defGetBoolean (define.c): no value is true; `true` / `false` / `on` /
/// `off`, case insensitively, or the integers 1 and 0 — nothing else
/// (`maybe`, `yes`, `t`, `2`: `<option> requires a Boolean value`,
/// SQLSTATE 42601).
pub(crate) fn def_get_boolean(de: &typedpg_pg_query::ast::DefElem) -> Result<bool, DdlError> {
    let value = match de.arg.as_ref() {
        None => return Ok(true),
        Some(ast::Node::Integer(i)) => match i.ival {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        },
        Some(ast::Node::Boolean(b)) => Some(b.boolval),
        Some(other) => match string_arg(other).map(|s| s.to_ascii_lowercase()) {
            Some(s) if s == "true" || s == "on" => Some(true),
            Some(s) if s == "false" || s == "off" => Some(false),
            _ => None,
        },
    };
    value.ok_or_else(|| DdlError::Parse(format!("{} requires a Boolean value", de.defname)))
}

/// ParseExplainOptionList, for a migration's EXPLAIN and a query's alike.
/// An option the grammar of options rejects is a `syntax_error` (an
/// unknown one, defGetBoolean), a value or combination it doesn't take an
/// `invalid_parameter_value`.
pub(crate) fn explain_options(
    options: &[Option<typedpg_pg_query::ast::Node>],
) -> Result<ExplainOptions, AnalyzeError> {
    let boolean = |de: &typedpg_pg_query::ast::DefElem| -> Result<bool, AnalyzeError> {
        def_get_boolean(de).map_err(|e| AnalyzeError::SyntaxError(e.to_string()))
    };
    let (mut analyze, mut wal, mut generic) = (false, false, false);
    let (mut timing, mut serialize) = (None, false);
    let mut result_type = crate::pg_catalog::oid::TEXT;
    for opt in options {
        let Some(ast::Node::DefElem(de)) = opt.as_ref() else {
            continue;
        };
        let text = || de.arg.as_ref().and_then(string_arg);
        match de.defname.as_str() {
            "analyze" => analyze = boolean(de)?,
            "verbose" | "costs" | "buffers" | "settings" | "summary" | "memory" => {
                boolean(de)?;
            }
            "wal" => wal = boolean(de)?,
            "generic_plan" => generic = boolean(de)?,
            "timing" => timing = Some(boolean(de)?),
            "serialize" => {
                serialize = match text() {
                    None => true,
                    Some(v) if v == "off" || v == "none" => false,
                    Some(v) if v == "text" || v == "binary" => true,
                    Some(v) => {
                        return Err(AnalyzeError::Invalid(format!(
                            "unrecognized value for EXPLAIN option \"serialize\": \"{v}\""
                        )));
                    }
                };
            }
            "format" => {
                let v = text().unwrap_or_default();
                result_type = match v.as_str() {
                    "text" | "yaml" => crate::pg_catalog::oid::TEXT,
                    "json" => crate::PgTypeOid::from_raw(114),
                    "xml" => crate::PgTypeOid::from_raw(142),
                    _ => {
                        return Err(AnalyzeError::Invalid(format!(
                            "unrecognized value for EXPLAIN option \"format\": \"{v}\""
                        )));
                    }
                };
            }
            other => {
                return Err(AnalyzeError::SyntaxError(format!(
                    "unrecognized EXPLAIN option \"{other}\""
                )));
            }
        }
    }
    let requires_analyze = |option: &str| {
        Err(AnalyzeError::Invalid(format!(
            "EXPLAIN option {option} requires ANALYZE"
        )))
    };
    if wal && !analyze {
        return requires_analyze("WAL");
    }
    if timing.unwrap_or(analyze) && !analyze {
        return requires_analyze("TIMING");
    }
    if serialize && !analyze {
        return requires_analyze("SERIALIZE");
    }
    if generic && analyze {
        return Err(AnalyzeError::Invalid(
            "EXPLAIN options ANALYZE and GENERIC_PLAN cannot be used together".into(),
        ));
    }
    Ok(ExplainOptions {
        analyze,
        result_type,
    })
}

/// defGetString of an option value.
pub(crate) fn string_arg(n: &ast::Node) -> Option<String> {
    match n {
        ast::Node::String(s) => Some(s.sval.clone()),
        ast::Node::Integer(i) => Some(i.ival.to_string()),
        ast::Node::Float(f) => Some(f.fval.clone()),
        ast::Node::TypeName(tn) => Some(
            tn.names
                .iter()
                .filter_map(|n| super::util::node_string(n.as_ref()))
                .collect::<Vec<_>>()
                .join("."),
        ),
        _ => None,
    }
}

/// `SET CONSTRAINTS { ALL | name [, ...] } { DEFERRED | IMMEDIATE }`
/// (AfterTriggerSetState): each name must match a constraint in its schema
/// — or, unqualified, in the first schema of the search path that has one
/// — and SET ... DEFERRED needs every match to be deferrable.
pub(crate) fn set_constraints(
    interp: &PgCatalog,
    stmt: &typedpg_pg_query::ast::ConstraintsSetStmt,
) -> Result<(), DdlError> {
    for constraint in &stmt.constraints {
        let Some(ast::Node::RangeVar(rv)) = constraint.as_ref() else {
            continue;
        };
        let namespaces = if rv.schemaname.is_empty() {
            interp.schemas_for_lookup(None)
        } else {
            vec![super::util::existing_namespace(interp, &rv.schemaname)?]
        };
        let mut found = false;
        for ns in namespaces {
            for deferrable in constraint_deferrability(interp, ns, &rv.relname) {
                if !deferrable && stmt.deferred {
                    return Err(DdlError::UnsupportedDdl(format!(
                        "constraint \"{}\" is not deferrable",
                        rv.relname
                    )));
                }
                found = true;
            }
            if found {
                break;
            }
        }
        if !found {
            return Err(DdlError::TypeNotFound(format!(
                "constraint \"{}\" does not exist",
                rv.relname
            )));
        }
    }
    Ok(())
}

/// `condeferrable` of every constraint named `name` in schema `ns`
/// (`pg_constraint.connamespace`): table constraints, domain constraints
/// and constraint triggers.
fn constraint_deferrability(
    interp: &PgCatalog,
    ns: crate::oid::PgNamespaceOid,
    name: &str,
) -> Vec<bool> {
    use crate::pg_catalog::ConType;
    let mut out = Vec::new();
    for c in interp.pg_constraint.values() {
        if c.conname != name || interp.pg_class.get(&c.conrelid).map(|r| r.relnamespace) != Some(ns)
        {
            continue;
        }
        out.push(match c.contype {
            ConType::ForeignKey => interp
                .fk_details
                .get(&c.oid)
                .is_some_and(|fk| fk.deferrable()),
            // The constraint's index carries its name (indimmediate).
            ConType::PrimaryKey | ConType::Unique | ConType::Exclusion => interp
                .class_by_qname
                .get(&(ns, c.conname.clone()))
                .is_some_and(|index| interp.nonimmediate_indexes.contains(index)),
            // A constraint trigger's: its trigger's (which RENAME TRIGGER
            // doesn't rename).
            ConType::Trigger => interp
                .triggers
                .get(&c.conrelid)
                .into_iter()
                .flatten()
                .find(|t| t.constraint == Some(c.oid))
                .and_then(|t| t.constraint_deferrable)
                .unwrap_or(false),
            _ => false,
        });
    }
    for (domain, constraints) in &interp.domain_constraints {
        if interp.pg_type.get(domain).map(|t| t.typnamespace) == Some(ns) {
            out.extend(constraints.iter().filter(|c| c.name == name).map(|_| false));
        }
    }
    out
}
