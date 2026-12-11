use betterlite_db::budget_permission_rows::JsonData;

use crate::key_patch_fields::Row;

// The token relations Prisma's dump carries but the shared key model does not; the update's
// include loads object_permission and leaves litellm_budget_table null.
const TOKEN_RELATIONS: [&str; 3] = [
    "litellm_organization_table",
    "litellm_project_table",
    "jwt_key_mappings",
];

// LiteLLM_ObjectPermissionTable's reverse relations, none of them loaded by the token include
const PERMISSION_RELATIONS: [&str; 7] = [
    "agents_table",
    "end_users",
    "organizations",
    "projects",
    "teams",
    "users",
    "verification_tokens",
];

// update_data answers the Prisma model dump: organization_id, the row's policies and every
// relation, then the include's object_permission with its own unloaded relations.
#[must_use]
pub fn prisma_record(mut fields: Row, policies: Vec<JsonData>) -> Row {
    let organization_id = fields.remove("org_id").unwrap_or(JsonData::Null);
    fields.insert(String::from("organization_id"), organization_id);
    fields.insert(String::from("policies"), JsonData::Array(policies));
    for relation in TOKEN_RELATIONS {
        fields.insert(String::from(relation), JsonData::Null);
    }
    if let Some(JsonData::Object(permission)) = fields.get_mut("object_permission") {
        for relation in PERMISSION_RELATIONS {
            permission.insert(String::from(relation), JsonData::Null);
        }
    }
    fields
}

// The policies column is a text list with a default, so anything but an array reads as empty
#[must_use]
pub fn policies(fields: Option<&Row>) -> Vec<JsonData> {
    match fields.and_then(|stored| stored.get("policies")) {
        Some(JsonData::Array(items)) => items.clone(),
        Some(_) | None => Vec::new(),
    }
}
