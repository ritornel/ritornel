//! Scoped per-token permissions and named roles. See "Local credentials,
//! sessions, and tokens" in docs/internals/linking.md and "Session and frames"
//! in docs/internals/contract.md.
//!
//! Each permission is named as `area:action`. A token holds a fixed set of
//! permissions chosen when it is created, and remembers the named
//! [`TokenRole`] it started from (if any). A method declares the permissions
//! it requires in [`crate::methods::METHODS`].

use serde::{Deserialize, Serialize};

open_enum! { in_params
    /// One capability a session token may hold.
    ///
    /// The set is open where a server writes it, so a client reads a
    /// permission a newer server adds. A word this side does not know grants
    /// nothing: no [`PermissionSet`] holds it, a server refuses it in params,
    /// and never keeps it.
    #[derive(PartialOrd, Ord)]
    pub enum Permission {
        /// Read the library, listening history, covers, servers and players.
        LibraryRead = "library:read",
        /// Edit library metadata, ratings, scans, imports, corrections and library settings.
        LibraryWrite = "library:write",
        /// Control playback and queue state on reachable players.
        PlaybackControl = "playback:control",
        /// Read server health, jobs, link status, Last.fm status and settings (without paths).
        StatusRead = "status:read",
        /// See and manage folders and filesystem paths on the server's machine.
        FoldersManage = "folders:manage",
        /// Run server-level operations: settings, backups, library creation and transcode cache.
        ServerManage = "server:manage",
        /// Connect and configure external services such as Last.fm.
        ServicesConnect = "services:connect",
        /// Manage access: invites, links and tokens.
        AccessManage = "access:manage",
    }
}

impl Permission {
    /// The permission's bit in a [`PermissionSet`]: none for a word this
    /// side does not know.
    const fn bit(&self) -> u16 {
        match self {
            Self::Unrecognized(_) => 0,
            Self::LibraryRead => 1 << 0,
            Self::LibraryWrite => 1 << 1,
            Self::PlaybackControl => 1 << 2,
            Self::StatusRead => 1 << 3,
            Self::FoldersManage => 1 << 4,
            Self::ServerManage => 1 << 5,
            Self::ServicesConnect => 1 << 6,
            Self::AccessManage => 1 << 7,
        }
    }
}

/// A named permission bundle used as a starting point when issuing a token.
///
/// Separate from [`crate::ServerRole`] (whether a server is a hub or satellite).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TokenRole {
    /// All permissions: local owner credential and owner browser sessions.
    Owner,
    /// Library read/write, playback control and status: a personal desktop or phone.
    Personal,
    /// Library read and status: a headless satellite.
    Satellite,
    /// Library read and playback control: a guest or limited adapter.
    Guest,
    /// Status read only: a monitoring dashboard.
    Monitor,
}

impl TokenRole {
    /// Every named role in canonical order.
    pub const ALL: &'static [Self] = &[
        Self::Owner,
        Self::Personal,
        Self::Satellite,
        Self::Guest,
        Self::Monitor,
    ];

    /// The role as written on the wire and in storage.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Personal => "personal",
            Self::Satellite => "satellite",
            Self::Guest => "guest",
            Self::Monitor => "monitor",
        }
    }

    /// Parses a wire role name.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "owner" => Some(Self::Owner),
            "personal" => Some(Self::Personal),
            "satellite" => Some(Self::Satellite),
            "guest" => Some(Self::Guest),
            "monitor" => Some(Self::Monitor),
            _ => None,
        }
    }

    /// The default permissions for this role.
    pub const fn permissions(self) -> &'static [Permission] {
        match self {
            Self::Owner => Permission::ALL,
            Self::Personal => &[
                Permission::LibraryRead,
                Permission::LibraryWrite,
                Permission::PlaybackControl,
                Permission::StatusRead,
            ],
            Self::Satellite => &[Permission::LibraryRead, Permission::StatusRead],
            Self::Guest => &[Permission::LibraryRead, Permission::PlaybackControl],
            Self::Monitor => &[Permission::StatusRead],
        }
    }
}

/// A compact, copyable set of [`Permission`] values held by a session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct PermissionSet(u16);

impl PermissionSet {
    /// Every permission.
    pub const ALL: Self = Self::from_slice(Permission::ALL);

    /// A set containing every permission in `permissions` this side knows.
    /// A word it does not know is held by no set.
    pub const fn from_slice(mut permissions: &[Permission]) -> Self {
        let mut bits = 0u16;
        while let Some((first, rest)) = permissions.split_first() {
            bits |= first.bit();
            permissions = rest;
        }
        Self(bits)
    }

    /// The permission set for a named [`TokenRole`].
    pub const fn for_role(role: TokenRole) -> Self {
        Self::from_slice(role.permissions())
    }

    /// Whether this set holds `permission`. It never holds one this side
    /// does not know.
    pub const fn contains(self, permission: &Permission) -> bool {
        (self.0 & permission.bit()) != 0
    }

    /// Whether this set holds every permission in `required`: never when
    /// one is a word this side does not know.
    pub const fn contains_all(self, mut required: &[Permission]) -> bool {
        while let Some((first, rest)) = required.split_first() {
            if !self.contains(first) {
                return false;
            }
            required = rest;
        }
        true
    }

    /// Whether this set holds at least one permission in `candidates`.
    pub const fn contains_any(self, candidates: &[Permission]) -> bool {
        if candidates.is_empty() {
            return true;
        }
        let mask = Self::from_slice(candidates);
        (self.0 & mask.0) != 0
    }

    /// Whether this set holds every permission in `other`.
    pub const fn is_superset_of(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Whether this set holds no permissions.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns the permissions in canonical order.
    pub fn to_vec(self) -> Vec<Permission> {
        Permission::ALL
            .iter()
            .filter(|permission| self.contains(permission))
            .cloned()
            .collect()
    }

    /// Returns `role` if this set holds exactly `role`'s current permissions.
    pub const fn exact_role(self, role: Option<TokenRole>) -> Option<TokenRole> {
        match role {
            Some(role) if self.0 == Self::for_role(role).0 => Some(role),
            _ => None,
        }
    }

    /// Returns the named [`TokenRole`] whose permission set matches this set
    /// exactly, if any.
    pub const fn matching_role(self) -> Option<TokenRole> {
        let mut roles = TokenRole::ALL;
        while let Some((role, rest)) = roles.split_first() {
            if self.0 == Self::for_role(*role).0 {
                return Some(*role);
            }
            roles = rest;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_wire_names_and_parse_round_trip() {
        for permission in Permission::ALL {
            let wire = serde_json::to_string(permission).unwrap();
            assert_eq!(wire, format!("\"{}\"", permission.as_str()));
            assert_eq!(Permission::parse(permission.as_str()), *permission);
            let decoded: Permission = serde_json::from_str(&wire).unwrap();
            assert_eq!(decoded, *permission);
        }
        assert!(!Permission::parse("unknown:read").is_known());
    }

    #[test]
    fn unknown_permission_grants_nothing() {
        let unknown = Permission::parse("mixes:write");
        assert_eq!(unknown, serde_json::from_str("\"mixes:write\"").unwrap());
        let held = PermissionSet::from_slice(&[unknown.clone(), Permission::LibraryRead]);
        assert_eq!(held, PermissionSet::from_slice(&[Permission::LibraryRead]));
        assert_eq!(held.to_vec(), [Permission::LibraryRead]);
        assert!(PermissionSet::from_slice(std::slice::from_ref(&unknown)).is_empty());
        for set in [held, PermissionSet::ALL] {
            assert!(!set.contains(&unknown));
            assert!(!set.contains_all(std::slice::from_ref(&unknown)));
            assert!(!set.contains_all(&[Permission::LibraryRead, unknown.clone()]));
            assert!(!set.contains_any(std::slice::from_ref(&unknown)));
        }
        assert!(!PermissionSet::ALL.to_vec().contains(&unknown));
    }

    #[test]
    fn role_wire_names_and_permissions_match() {
        for role in TokenRole::ALL {
            let wire = serde_json::to_string(role).unwrap();
            assert_eq!(wire, format!("\"{}\"", role.as_str()));
            assert_eq!(TokenRole::parse(role.as_str()), Some(*role));
            let set = PermissionSet::for_role(*role);
            assert_eq!(set.exact_role(Some(*role)), Some(*role));
            assert_eq!(set.to_vec(), role.permissions());
        }
        assert_eq!(
            PermissionSet::for_role(TokenRole::Owner),
            PermissionSet::ALL
        );
        assert_eq!(
            PermissionSet::from_slice(&[Permission::StatusRead])
                .exact_role(Some(TokenRole::Personal)),
            None
        );
    }

    #[test]
    fn permission_set_operations_hold() {
        let personal = PermissionSet::for_role(TokenRole::Personal);
        assert!(personal.contains(&Permission::LibraryRead));
        assert!(!personal.contains(&Permission::FoldersManage));
        assert!(personal.contains_all(&[Permission::LibraryRead, Permission::StatusRead]));
        assert!(!personal.contains_all(&[Permission::LibraryRead, Permission::ServerManage]));
        assert!(personal.contains_any(&[Permission::FoldersManage, Permission::StatusRead]));
        assert!(!personal.contains_any(&[Permission::FoldersManage, Permission::AccessManage]));
        assert!(PermissionSet::ALL.is_superset_of(personal));
        assert!(!personal.is_superset_of(PermissionSet::ALL));
        assert_eq!(std::mem::size_of::<PermissionSet>(), 2);
        assert_eq!(PermissionSet::ALL.0, 0x00ff);
    }
}
