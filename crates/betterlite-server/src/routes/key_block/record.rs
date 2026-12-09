use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_server_management::key_block::error::KeyBlockError;
use betterlite_server_management::key_block::ports::UpdatedToken;

// unblock_key carries no return annotation, so FastAPI serializes the raw Prisma record: the
// relations ride along as null, the column keeps its organization_id name and policies stays.
// litellm_budget_table and object_permission already sit in the token model as null.
const PRISMA_TOKEN_RELATIONS: [&str; 3] = [
    "litellm_organization_table",
    "litellm_project_table",
    "jwt_key_mappings",
];

pub(super) fn prisma_record(updated: &UpdatedToken) -> Result<JsonData, KeyBlockError> {
    let serialized = serde_json::to_value(&updated.token).map_err(KeyBlockError::Encode)?;
    let JsonData::Object(mut fields) =
        serde_json::from_value::<JsonData>(serialized).map_err(KeyBlockError::Encode)?
    else {
        return Err(KeyBlockError::Decode(TokenDecodeError::NotAnObject));
    };
    let organization_id = fields.remove("org_id").unwrap_or(JsonData::Null);
    fields.insert(String::from("organization_id"), organization_id);
    fields.insert(
        String::from("policies"),
        JsonData::Array(updated.policies.clone()),
    );
    for relation in PRISMA_TOKEN_RELATIONS {
        fields.insert(String::from(relation), JsonData::Null);
    }
    Ok(JsonData::Object(fields))
}
