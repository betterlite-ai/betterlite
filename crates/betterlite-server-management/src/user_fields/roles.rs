use betterlite_auth::user_roles::UserRole;
use indexmap::IndexMap;
use serde::Serialize;

// LitellmUserRoles' description and ui_label properties, as the Admin UI receives them
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RoleChoice {
    pub description: &'static str,
    pub ui_label: &'static str,
}

// ui_get_available_role's subset, in the LitellmUserRoles declaration order
pub const OFFERED_ROLES: [UserRole; 4] = [
    UserRole::ProxyAdmin,
    UserRole::ProxyAdminViewer,
    UserRole::InternalUser,
    UserRole::InternalUserViewer,
];

// ui_get_available_role: org_admin, team and customer are not offered, and the route has no caller argument
#[must_use = "the projection is the endpoint's whole response"]
pub fn available_roles() -> IndexMap<String, RoleChoice> {
    let mut roles = IndexMap::new();
    for role in OFFERED_ROLES {
        let (description, ui_label) = role.description_and_ui_label();
        roles.insert(
            role.to_string(),
            RoleChoice {
                description,
                ui_label,
            },
        );
    }
    roles
}
