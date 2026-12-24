use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("POST", "/scim/v2/Users", "create_user"),
    ("PUT", "/scim/v2/Users/{user_id}", "update_user"),
    ("DELETE", "/scim/v2/Users/{user_id}", "delete_user"),
    ("POST", "/scim/v2/Groups", "create_group"),
    ("PUT", "/scim/v2/Groups/{group_id}", "update_group"),
    ("DELETE", "/scim/v2/Groups/{group_id}", "delete_group"),
    ("GET", "/scim/v2/Users", "get_users"),
    ("GET", "/scim/v2/Users/{user_id}", "get_user"),
    ("GET", "/scim/v2/Groups", "get_groups"),
    ("GET", "/scim/v2/Groups/{group_id}", "get_group"),
    ("GET", "/scim/v2", "get_scim_base"),
    ("GET", "/scim/v2/", "get_scim_base"),
    ("GET", "/scim/v2/ResourceTypes", "get_resource_types"),
    (
        "GET",
        "/scim/v2/ResourceTypes/{resource_type_id}",
        "get_resource_type",
    ),
    ("GET", "/scim/v2/Schemas", "get_schemas"),
    ("GET", "/scim/v2/Schemas/{*schema_id}", "get_schema"),
    (
        "GET",
        "/scim/v2/ServiceProviderConfig",
        "get_service_provider_config",
    ),
    ("GET", "/scim/v2/placeholders", "list_placeholders"),
    (
        "POST",
        "/scim/v2/placeholders/{user_id}/merge",
        "merge_placeholder",
    ),
];
