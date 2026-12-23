use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum Role {
    Admin,
    Contributor,
    Listener,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Upload,
    EditAny,
    DeleteAny,
    Merge,
    DownloadOffline,
    CreateParty,
    ManageUsers,
}

use Permission::*;

pub type Overrides = BTreeMap<Permission, bool>;
pub type Permissions = BTreeSet<Permission>;

impl Role {
    pub fn permissions(self) -> Permissions {
        let all: &[Permission] = match self {
            Self::Admin => &[
                Upload,
                EditAny,
                DeleteAny,
                Merge,
                DownloadOffline,
                CreateParty,
                ManageUsers,
            ],
            Self::Contributor => &[Upload, DownloadOffline, CreateParty],
            Self::Listener => &[DownloadOffline, CreateParty],
        };
        all.iter().copied().collect()
    }

    /// Drops overrides that change nothing. Admins always have every permission.
    pub fn normalise(self, mut overrides: Overrides) -> Overrides {
        let defaults = self.permissions();
        overrides.retain(|permission, allowed| {
            self != Self::Admin && defaults.contains(permission) != *allowed
        });
        overrides
    }

    pub fn effective(self, overrides: &Overrides) -> Permissions {
        let mut permissions = self.permissions();
        if self != Self::Admin {
            for (permission, allowed) in overrides {
                if *allowed {
                    permissions.insert(*permission);
                } else {
                    permissions.remove(permission);
                }
            }
        }
        permissions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_add_and_remove_but_never_limit_admins() {
        let overrides = Overrides::from([(Upload, true), (CreateParty, false), (Merge, false)]);
        assert_eq!(
            Role::Listener.effective(&overrides),
            Permissions::from([Upload, DownloadOffline])
        );
        assert_eq!(
            Role::Listener.normalise(overrides.clone()),
            Overrides::from([(Upload, true), (CreateParty, false)])
        );
        assert_eq!(Role::Admin.effective(&overrides), Role::Admin.permissions());
        assert!(Role::Admin.normalise(overrides).is_empty());
    }
}
