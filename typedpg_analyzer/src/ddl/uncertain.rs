//! What the catalog doesn't know for certain: the state code the analyzer
//! could not follow may have changed.
//!
//! A `DO` block or a procedure whose control flow depends on run-time values
//! (a loop over a table's rows, an `EXECUTE` of a computed string, a
//! condition the analyzer can't decide) may or may not have done what its
//! statements say. The analyzer keeps what certainly ran and records, for
//! the rest, what it *may* have changed ([`Uncertain`]): the privileges of
//! the roles it may have granted to or revoked from, the memberships it may
//! have granted or revoked, the roles it may have created, altered or
//! dropped, owners, default privileges, settings, trigger states,
//! row-level security switched on or off, materialized views refreshed.
//!
//! What it may have done to the schema's *structure* — relations, types,
//! routines, triggers created, altered or dropped, or a statement of
//! unknown kind — is not modelled: the migration statement that runs such
//! code fails ([`Uncertain::structural`]).
//!
//! A change is recorded with when it ran ([`Stamp`]): a `GRANT` reaches only
//! the objects and roles that existed then, never the ones created
//! afterwards. A later, certain `GRANT` or `REVOKE` settles again what it
//! names (see [`Uncertain::settle_privileges`],
//! [`Uncertain::settle_membership`]).
//!
//! The rule is soundness: nothing the analyzer reports may depend on what
//! is uncertain. Privilege checks read the catalog at its *upper bound*
//! ([`Bound::Upper`]: every privilege and membership that may have been
//! granted is held, every one that may have been revoked is kept), so a
//! check that may pass does; the `pg_sanity` oracles read both bounds and
//! accept whatever PostgreSQL holds in between.

use std::collections::BTreeSet;

use super::roles::RoleId;

/// A set of roles, by name: some roles, or every role.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RoleScope {
    pub(crate) all: bool,
    pub(crate) names: BTreeSet<String>,
}

impl RoleScope {
    pub(crate) fn every() -> Self {
        RoleScope {
            all: true,
            names: BTreeSet::new(),
        }
    }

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

    pub(crate) fn merge(&mut self, other: &RoleScope) {
        if other.all {
            self.add_all();
        } else {
            for name in &other.names {
                self.add(name);
            }
        }
    }

    /// The role named `old` is named `new` now.
    fn rename(&mut self, old: &str, new: &str) {
        if self.names.remove(old) {
            self.names.insert(new.to_owned());
        }
    }
}

/// When an uncertain change was recorded: the OID the next object would
/// get, and the id the next role would. OIDs are never handed out twice,
/// so an object with an OID at or above `objects` was created afterwards,
/// as was a role the migrations created with an id at or above `roles`:
/// the change can't have reached them. The default — a change not yet
/// recorded — reaches everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) objects: u32,
    pub(crate) roles: u32,
}

impl Default for Stamp {
    fn default() -> Self {
        Stamp {
            objects: u32::MAX,
            roles: u32::MAX,
        }
    }
}

impl Stamp {
    /// The earlier of the two: a change already recorded keeps its stamp.
    fn min(self, other: Stamp) -> Stamp {
        Stamp {
            objects: self.objects.min(other.objects),
            roles: self.roles.min(other.roles),
        }
    }

    /// Whether a change recorded at `self` reaches nothing one recorded at
    /// `other` doesn't.
    fn within(self, other: Stamp) -> bool {
        self.objects <= other.objects && self.roles <= other.roles
    }

    /// The later of the two: what reaches whatever either reaches.
    fn max(self, other: Stamp) -> Stamp {
        Stamp {
            objects: self.objects.max(other.objects),
            roles: self.roles.max(other.roles),
        }
    }

    /// Whether the object with OID `object` existed then. `None` is one
    /// that always exists (the database, a configuration parameter).
    pub(crate) fn object_existed(self, object: Option<u32>) -> bool {
        object.is_none_or(|oid| oid < self.objects)
    }

    /// Whether `role` existed then: a role the migrations didn't create
    /// (a predefined one, or one they only name) always did.
    pub(crate) fn role_existed(self, role: RoleRef<'_>) -> bool {
        !role.created || role.id.0 < self.roles
    }
}

/// A role an uncertain change may reach: its name (what the change names),
/// its id, and whether the migrations created it (see [`Stamp`]).
#[derive(Debug, Clone, Copy)]
pub(crate) struct RoleRef<'a> {
    pub(crate) id: RoleId,
    pub(crate) name: &'a str,
    pub(crate) created: bool,
}

/// Roles a change may have touched, and when it was recorded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StampedScope {
    pub(crate) scope: RoleScope,
    pub(crate) stamp: Stamp,
}

impl StampedScope {
    pub(crate) fn is_empty(&self) -> bool {
        self.scope.is_empty()
    }

    /// Whether the scope names `name`, whenever that role was created.
    pub(crate) fn contains(&self, name: &str) -> bool {
        self.scope.contains(name)
    }

    /// Whether the change may have touched `role`: one it names that
    /// existed when it was recorded.
    pub(crate) fn covers(&self, role: RoleRef<'_>) -> bool {
        self.scope.contains(role.name) && self.stamp.role_existed(role)
    }

    /// Whether the change may have touched the object with OID `object`:
    /// one that existed when it was recorded.
    pub(crate) fn covers_object(&self, object: Option<u32>) -> bool {
        !self.scope.is_empty() && self.stamp.object_existed(object)
    }

    pub(crate) fn add_all(&mut self) {
        self.scope.add_all();
    }

    pub(crate) fn merge_scope(&mut self, scope: &RoleScope) {
        self.scope.merge(scope);
    }

    fn merge(&mut self, other: &StampedScope) {
        if other.is_empty() {
            return;
        }
        if self.is_empty() {
            *self = other.clone();
            return;
        }
        self.scope.merge(&other.scope);
        self.stamp = self.stamp.max(other.stamp);
    }
}

/// Privileges code the analyzer couldn't follow may have granted (or, in
/// [`Uncertain::lost_privileges`], revoked): on any object, with grant
/// option, to the roles of `grantees`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MaybePrivileges {
    pub(crate) grantees: RoleScope,
    /// Objects created after the change may be reached too: default
    /// privileges, a role that may have become a superuser. Otherwise only
    /// the objects that existed when it ran are ([`Stamp`]).
    pub(crate) later_objects: bool,
    /// The grants are recorded as made by each object's owner (a superuser
    /// ran the `GRANT`, without `GRANTED BY`; default privileges): a later
    /// `REVOKE` made as the owner takes them.
    pub(crate) by_owner: bool,
    /// The grantees may include PUBLIC (a `GRANT` to any role): what it
    /// granted reaches every role, the ones created later too, and a
    /// `REVOKE` from one role doesn't take it.
    pub(crate) public: bool,
    pub(crate) stamp: Stamp,
    /// What a later, certain `GRANT` or `REVOKE` settled: there, what the
    /// catalog records holds again.
    pub(crate) settled: Vec<Settled>,
}

/// Privileges and grant options of one role on one object a certain
/// `GRANT` or `REVOKE` made known again, after an uncertain change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Settled {
    pub(crate) object: u32,
    pub(crate) role: RoleId,
    pub(crate) privileges: u32,
    pub(crate) options: u32,
}

impl MaybePrivileges {
    pub(crate) fn new(grantees: RoleScope) -> Self {
        MaybePrivileges {
            grantees,
            later_objects: false,
            by_owner: false,
            public: false,
            stamp: Stamp::default(),
            settled: Vec::new(),
        }
    }

    /// The same change, whatever was settled since.
    fn same_change(&self, other: &MaybePrivileges) -> bool {
        self.same_kind(other) && self.stamp == other.stamp
    }

    /// The same change, whenever it was recorded.
    fn same_kind(&self, other: &MaybePrivileges) -> bool {
        self.grantees == other.grantees
            && self.later_objects == other.later_objects
            && self.by_owner == other.by_owner
            && self.public == other.public
    }

    fn reaches_object(&self, object: Option<u32>) -> bool {
        self.later_objects || self.stamp.object_existed(object)
    }

    /// The privileges and grant options of `role` on `object` the change
    /// may have reached: every one, but those settled since. `None` is an
    /// object that always exists, which nothing settles.
    pub(crate) fn reach(&self, role: RoleRef<'_>, object: Option<u32>) -> (u32, u32) {
        // A grant that may be to PUBLIC reaches the roles created later too.
        if !self.grantees.contains(role.name)
            || (!self.public && !self.stamp.role_existed(role))
            || !self.reaches_object(object)
        {
            return (0, 0);
        }
        let (mut privileges, mut options) = (u32::MAX, u32::MAX);
        if let Some(object) = object {
            for s in &self.settled {
                if s.object == object && s.role == role.id {
                    privileges &= !s.privileges;
                    options &= !s.options;
                }
            }
        }
        (privileges, options)
    }

    /// Whether the change may have reached what `object` grants PUBLIC.
    pub(crate) fn reaches_public(&self, object: Option<u32>) -> bool {
        self.grantees.all && self.reaches_object(object)
    }
}

/// Memberships code the analyzer couldn't follow may have granted (or, in
/// [`Uncertain::lost_memberships`], revoked): every role of `members` in
/// every role of `roles`, with every option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MaybeMemberships {
    pub(crate) roles: RoleScope,
    pub(crate) members: RoleScope,
    /// The grants are recorded as made by the bootstrap superuser (a
    /// superuser made them, without `GRANTED BY`): a superuser's later
    /// `REVOKE` takes them.
    pub(crate) by_bootstrap: bool,
    pub(crate) stamp: Stamp,
    /// `(role, member)` pairs a later, certain `REVOKE` settled.
    pub(crate) settled: Vec<(RoleId, RoleId)>,
}

impl MaybeMemberships {
    pub(crate) fn new(roles: RoleScope, members: RoleScope) -> Self {
        MaybeMemberships {
            roles,
            members,
            by_bootstrap: false,
            stamp: Stamp::default(),
            settled: Vec::new(),
        }
    }

    /// The same change, whatever was settled since.
    fn same_change(&self, other: &MaybeMemberships) -> bool {
        self.same_kind(other) && self.stamp == other.stamp
    }

    /// The same change, whenever it was recorded.
    fn same_kind(&self, other: &MaybeMemberships) -> bool {
        self.roles == other.roles
            && self.members == other.members
            && self.by_bootstrap == other.by_bootstrap
    }

    /// Whether the change may have made `member` a member of `role`: both
    /// existed then, and no certain `REVOKE` settled it since.
    pub(crate) fn reaches(&self, role: RoleRef<'_>, member: RoleRef<'_>) -> bool {
        self.roles.contains(role.name)
            && self.members.contains(member.name)
            && self.stamp.role_existed(role)
            && self.stamp.role_existed(member)
            && !self.settled.contains(&(role.id, member.id))
    }
}

/// An uncertain change, as [`push_change`] compares them.
trait Change: Clone {
    fn same_change(&self, other: &Self) -> bool;
    fn same_kind(&self, other: &Self) -> bool;
    fn stamp(&self) -> Stamp;
    fn unsettled(&self) -> bool;
}

impl Change for MaybePrivileges {
    fn same_change(&self, other: &Self) -> bool {
        MaybePrivileges::same_change(self, other)
    }
    fn same_kind(&self, other: &Self) -> bool {
        MaybePrivileges::same_kind(self, other)
    }
    fn stamp(&self) -> Stamp {
        self.stamp
    }
    fn unsettled(&self) -> bool {
        self.settled.is_empty()
    }
}

impl Change for MaybeMemberships {
    fn same_change(&self, other: &Self) -> bool {
        MaybeMemberships::same_change(self, other)
    }
    fn same_kind(&self, other: &Self) -> bool {
        MaybeMemberships::same_kind(self, other)
    }
    fn stamp(&self) -> Stamp {
        self.stamp
    }
    fn unsettled(&self) -> bool {
        self.settled.is_empty()
    }
}

/// Add `entry` to `list`, unless the same change is there already (with
/// what was settled since: that still holds), or one that reaches all it
/// does: the same kind of change, recorded later, nothing settled since.
/// An entry `entry` reaches all of goes (a change an event trigger records
/// on every DDL statement keeps one entry).
fn push_change<T: Change>(list: &mut Vec<T>, entry: &T) {
    if list.iter().any(|e| {
        e.same_change(entry)
            || (e.unsettled() && e.same_kind(entry) && entry.stamp().within(e.stamp()))
    }) {
        return;
    }
    if entry.unsettled() {
        list.retain(|e| !(e.same_kind(entry) && e.stamp().within(entry.stamp())));
    }
    list.push(entry.clone());
}

/// What code the analyzer couldn't follow may have changed. Empty when the
/// catalog is certain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Uncertain {
    /// Privileges roles may hold (with grant option) the catalog doesn't
    /// record: grantees of a `GRANT` that may have run, new owners of an
    /// `ALTER ... OWNER` that may have run.
    pub(crate) gained_privileges: Vec<MaybePrivileges>,
    /// Recorded privileges that may be gone: grantees of a `REVOKE` that
    /// may have run.
    pub(crate) lost_privileges: Vec<MaybePrivileges>,
    /// Memberships that may exist although the catalog lacks them.
    pub(crate) gained_memberships: Vec<MaybeMemberships>,
    /// Recorded memberships that may be gone.
    pub(crate) lost_memberships: Vec<MaybeMemberships>,
    /// Roles that may exist, not exist, or have other attributes or
    /// settings than the catalog records.
    pub(crate) roles: StampedScope,
    /// Roles that may own objects other than the ones the catalog says, or
    /// may no longer own them (of the objects that existed then).
    pub(crate) owners: StampedScope,
    /// Objects created after an owner change, that took their owner from
    /// an object it may have reached (an index's table, a serial column's
    /// sequence), by OID: they count as existing then.
    pub(crate) owner_inherited: BTreeSet<u32>,
    /// Roles an uncertain `CREATE ROLE` (or a rename) may have created: one
    /// the migrations create later under that name may have existed then
    /// (a `CREATE ROLE` whose duplicate error a handler swallows).
    pub(crate) created_roles: RoleScope,
    /// The default privileges (`pg_default_acl`) may differ.
    pub(crate) default_acls: bool,
    /// Existing routines may have been redefined (`CREATE OR REPLACE` of a
    /// definition the analyzer can't see). Structural: a migration
    /// statement that leaves it set fails (see [`Uncertain::structural`]).
    pub(crate) routines: bool,
    /// Triggers may have been enabled or disabled (`tgenabled`), but for
    /// the foreign keys' own.
    pub(crate) triggers: bool,
    /// Custom settings (`prefix.name`) may hold values the analyzer doesn't
    /// know: a `set_config` or `SET` of one may have run.
    pub(crate) settings: bool,
    /// Row-level security (`relrowsecurity`, `relforcerowsecurity`) may
    /// have been turned on or off for the tables that existed then (an
    /// `ALTER TABLE … ENABLE ROW LEVEL SECURITY` of a table it doesn't
    /// know): `None` when certain.
    pub(crate) row_security: Option<Stamp>,
    /// Materialized views may have been refreshed (populated, or emptied
    /// `WITH NO DATA`).
    pub(crate) matviews: bool,
    /// Temporary tables (`ON COMMIT DROP`) that may exist until the
    /// transaction ends, by name (`all`: of names only running the code
    /// tells): a later statement of the transaction naming a relation
    /// without a schema may mean one, and fails (see
    /// `ddl::apply_migration`).
    pub(crate) temporary_tables: RoleScope,
    /// Anything may differ: a statement that changes the schema's
    /// structure (creates, alters or drops relations, types, routines,
    /// triggers…), or one of unknown kind, may have run. Structural: a
    /// migration statement that leaves it set fails (see
    /// [`Uncertain::structural`]).
    pub(crate) catalog: bool,
}

impl Uncertain {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Uncertain::default()
    }

    /// What code the analyzer couldn't follow may have done to the schema's
    /// structure, as the migration's error says it (`None` when nothing):
    /// the analyzer doesn't model such changes — a migration statement
    /// that may make them fails instead (see `ddl::apply_migration`).
    pub(crate) fn structural(&self) -> Option<&'static str> {
        if self.catalog {
            Some(
                "it may create, alter or drop tables, types, routines, triggers or other \
                 objects, or run statements of a kind typedpg can't tell",
            )
        } else if self.routines {
            Some("it may redefine existing functions or procedures")
        } else {
            None
        }
    }

    /// Whether what a privilege check reads may differ from the catalog:
    /// privileges, memberships, role attributes, owners, default ACLs.
    pub(crate) fn privileges(&self) -> bool {
        !self.gained_privileges.is_empty()
            || !self.lost_privileges.is_empty()
            || !self.gained_memberships.is_empty()
            || !self.lost_memberships.is_empty()
            || !self.roles.is_empty()
            || !self.owners.is_empty()
            || self.default_acls
            || self.row_security.is_some()
            || self.catalog
    }

    /// Whether row-level security may be on or off for relation `relid`
    /// against what the catalog records.
    pub(crate) fn row_security_may_differ(&self, relid: u32) -> bool {
        self.catalog
            || self
                .row_security
                .is_some_and(|stamp| stamp.object_existed(Some(relid)))
    }

    /// Record that the changes `self` holds ran by `stamp` (see [`Stamp`]):
    /// one recorded before keeps its own.
    pub(crate) fn stamp(&mut self, stamp: Stamp) {
        for entry in self
            .gained_privileges
            .iter_mut()
            .chain(self.lost_privileges.iter_mut())
        {
            entry.stamp = entry.stamp.min(stamp);
        }
        for entry in self
            .gained_memberships
            .iter_mut()
            .chain(self.lost_memberships.iter_mut())
        {
            entry.stamp = entry.stamp.min(stamp);
        }
        for scope in [&mut self.roles, &mut self.owners] {
            if !scope.is_empty() {
                scope.stamp = scope.stamp.min(stamp);
            }
        }
        if let Some(own) = &mut self.row_security {
            *own = own.min(stamp);
        }
    }

    pub(crate) fn merge(&mut self, other: &Uncertain) {
        for entry in &other.gained_privileges {
            push_change(&mut self.gained_privileges, entry);
        }
        for entry in &other.lost_privileges {
            push_change(&mut self.lost_privileges, entry);
        }
        for entry in &other.gained_memberships {
            push_change(&mut self.gained_memberships, entry);
        }
        for entry in &other.lost_memberships {
            push_change(&mut self.lost_memberships, entry);
        }
        self.roles.merge(&other.roles);
        self.owner_inherited
            .extend(other.owner_inherited.iter().copied());
        self.created_roles.merge(&other.created_roles);
        self.owners.merge(&other.owners);
        self.default_acls |= other.default_acls;
        self.routines |= other.routines;
        self.triggers |= other.triggers;
        self.settings |= other.settings;

        self.row_security = match (self.row_security, other.row_security) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.matviews |= other.matviews;
        self.temporary_tables.merge(&other.temporary_tables);
        self.catalog |= other.catalog;
    }

    /// What may have been granted may also have been revoked, and the
    /// other way round: changes that may have been rolled back. A revoke
    /// rolled back leaves the grants it took, of any grantor.
    pub(crate) fn make_symmetric(&mut self) {
        let gained = self.gained_privileges.clone();
        for entry in &self.lost_privileges.clone() {
            let entry = MaybePrivileges {
                by_owner: false,
                ..entry.clone()
            };
            push_change(&mut self.gained_privileges, &entry);
        }
        for entry in &gained {
            push_change(&mut self.lost_privileges, entry);
        }
        let gained = self.gained_memberships.clone();
        for entry in &self.lost_memberships.clone() {
            let entry = MaybeMemberships {
                by_bootstrap: false,
                ..entry.clone()
            };
            push_change(&mut self.gained_memberships, &entry);
        }
        for entry in &gained {
            push_change(&mut self.lost_memberships, entry);
        }
    }

    /// Whether statement `stmt` failing may come from what is uncertain:
    /// anything, once the catalog is; a role or privilege statement, once
    /// privileges, memberships, roles or owners are (a `DROP ROLE` refused
    /// for the privileges a role may no longer hold, a `GRANT` of a grant
    /// option it may hold).
    pub(crate) fn may_fail_on(&self, stmt: &typedpg_pg_query::ast::Node) -> bool {
        use typedpg_pg_query::ast::{Node, ObjectType};
        if self.catalog {
            return true;
        }
        self.privileges()
            && match stmt {
                Node::GrantStmt(_)
                | Node::GrantRoleStmt(_)
                | Node::CreateRoleStmt(_)
                | Node::AlterRoleStmt(_)
                | Node::AlterRoleSetStmt(_)
                | Node::DropRoleStmt(_)
                | Node::DropOwnedStmt(_)
                | Node::ReassignOwnedStmt(_)
                | Node::AlterOwnerStmt(_)
                | Node::AlterDefaultPrivilegesStmt(_) => true,
                Node::RenameStmt(r) => r.rename_type == ObjectType::ObjectRole,
                _ => false,
            }
    }

    /// Whether the `pg_auth_members` row of `member` in `role` with OID
    /// `row` may be gone: a revoke that may have run names them, and the
    /// row was granted before it.
    pub(crate) fn membership_may_be_lost(&self, role: &str, member: &str, row: u32) -> bool {
        self.lost_memberships
            .iter()
            .any(|e| e.roles.contains(role) && e.members.contains(member) && row < e.stamp.objects)
    }

    /// Whether `member` may be a member of `role` without the catalog
    /// recording it.
    pub(crate) fn membership_may_be_gained(&self, role: RoleRef<'_>, member: RoleRef<'_>) -> bool {
        self.catalog
            || self
                .gained_memberships
                .iter()
                .any(|e| e.reaches(role, member))
    }

    /// Whether `role`'s membership in other roles, or theirs in it, may
    /// differ from the catalog's: whenever an uncertain change names them.
    #[cfg_attr(not(feature = "pg_sanity"), allow(dead_code))]
    pub(crate) fn memberships_may_differ(&self, role: &str, member: &str) -> bool {
        let named = |e: &MaybeMemberships| e.roles.contains(role) && e.members.contains(member);
        self.catalog
            || self.roles.contains(role)
            || self.roles.contains(member)
            || self.gained_memberships.iter().any(named)
            || self.lost_memberships.iter().any(named)
    }

    /// A certain `REVOKE` of the `privileges` and grant `options` of
    /// `role` on `object`, made as the object's owner (`ExecGrant_*`
    /// removes only the grantor's entries), took what an uncertain change
    /// granted that role as the owner. (A certain `GRANT` settles nothing:
    /// the catalog records its bits only while that grant lasts, and the
    /// uncertain one, of another grantor, may outlive it.)
    pub(crate) fn settle_privileges(
        &mut self,
        object: u32,
        role: RoleRef<'_>,
        privileges: u32,
        options: u32,
    ) {
        if privileges == 0 && options == 0 {
            return;
        }
        let settled = Settled {
            object,
            role: role.id,
            privileges,
            options,
        };
        for entry in &mut self.gained_privileges {
            // A grant that may be to PUBLIC isn't taken by a revoke from one
            // role.
            if !entry.by_owner || entry.public || entry.reach(role, Some(object)) == (0, 0) {
                continue;
            }
            entry.settled.push(settled);
        }
    }

    /// Whether the owner of the object with OID `object` may differ from
    /// the catalog's.
    pub(crate) fn owner_may_differ(&self, object: u32) -> bool {
        self.owners.covers_object(Some(object)) || self.owner_inherited.contains(&object)
    }

    /// A superuser's certain `REVOKE` of `member`'s membership in `role`
    /// took what an uncertain change granted as the bootstrap superuser
    /// (`DelRoleMems` removes the grantor's row only).
    pub(crate) fn settle_membership(&mut self, role: RoleRef<'_>, member: RoleRef<'_>) {
        for entry in &mut self.gained_memberships {
            if entry.by_bootstrap && entry.reaches(role, member) {
                entry.settled.push((role.id, member.id));
            }
        }
    }

    /// A certain `ALTER ROLE old RENAME TO new`: the names the uncertain
    /// changes recorded follow the role.
    pub(crate) fn rename_role(&mut self, old: &str, new: &str) {
        for entry in self
            .gained_privileges
            .iter_mut()
            .chain(self.lost_privileges.iter_mut())
        {
            entry.grantees.rename(old, new);
        }
        for entry in self
            .gained_memberships
            .iter_mut()
            .chain(self.lost_memberships.iter_mut())
        {
            entry.roles.rename(old, new);
            entry.members.rename(old, new);
        }
        self.roles.scope.rename(old, new);
        self.owners.scope.rename(old, new);
        self.created_roles.rename(old, new);
    }
}

/// Which bound of an uncertain catalog privilege checks read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bound {
    /// Every privilege and membership that may have been granted is held,
    /// none that may have been revoked is lost: what errors are reported
    /// against (a check that may pass, passes).
    Upper,
    /// Only what certainly holds: every grant that may have been revoked
    /// is gone, none that may have been granted is held.
    Lower,
}

thread_local! {
    static BOUND: std::cell::Cell<Bound> = const { std::cell::Cell::new(Bound::Upper) };
}

/// The bound privilege checks read now.
pub(crate) fn bound() -> Bound {
    BOUND.with(std::cell::Cell::get)
}

/// Run `f` with privilege checks reading `bound`.
#[cfg_attr(not(feature = "pg_sanity"), allow(dead_code))]
pub(crate) fn with_bound<R>(bound: Bound, f: impl FnOnce() -> R) -> R {
    struct Restore(Bound);
    impl Drop for Restore {
        fn drop(&mut self) {
            BOUND.with(|b| b.set(self.0));
        }
    }
    let _restore = Restore(BOUND.with(|b| b.replace(bound)));
    f()
}
