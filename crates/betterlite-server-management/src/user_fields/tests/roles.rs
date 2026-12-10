use crate::user_fields::roles::{OFFERED_ROLES, available_roles};

#[test]
fn available_role_subset_and_literals() {
    let roles = available_roles();
    assert_eq!(roles.len(), OFFERED_ROLES.len());
    assert!(!roles.contains_key("org_admin"));
    assert!(!roles.contains_key("team"));
    assert!(!roles.contains_key("customer"));

    assert_eq!(
        roles["proxy_admin"].description,
        "admin over litellm proxy, has all permissions"
    );
    assert_eq!(roles["proxy_admin"].ui_label, "Admin (All Permissions)");
    assert_eq!(
        roles["proxy_admin_viewer"].description,
        "view all keys, view all spend"
    );
    assert_eq!(roles["proxy_admin_viewer"].ui_label, "Admin (View Only)");
    assert_eq!(
        roles["internal_user"].description,
        "view/create/delete their own keys, view their own spend"
    );
    assert_eq!(
        roles["internal_user"].ui_label,
        "Internal User (Create/Delete/View)"
    );
    assert_eq!(
        roles["internal_user_viewer"].description,
        "view their own keys, view their own spend"
    );
    assert_eq!(
        roles["internal_user_viewer"].ui_label,
        "Internal User (View Only)"
    );
}

// ui_get_available_role builds the map in the LitellmUserRoles declaration order
#[test]
fn available_roles_in_enum_order() {
    let roles = available_roles();
    let keys: Vec<&str> = roles.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec![
            "proxy_admin",
            "proxy_admin_viewer",
            "internal_user",
            "internal_user_viewer",
        ]
    );
}

// ui_get_available_role takes no caller, so every authorization scheme sees the same body
#[test]
fn available_roles_same_for_callers() {
    let first = available_roles();
    let second = available_roles();
    assert_eq!(first, second);
    assert_eq!(first, available_roles());
}
