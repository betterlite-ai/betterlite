use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::member_router_writes::body::object;
use betterlite_server_management::member_router_writes::caller::MemberRouterCaller;

// get_metadata_variable_name_from_kwargs: litellm_metadata answers whenever the key exists
pub(super) fn metadata_field(kwargs: &JsonObject) -> Option<&JsonObject> {
    let name = if kwargs.contains_key("litellm_metadata") {
        "litellm_metadata"
    } else {
        "metadata"
    };
    object(kwargs.get(name))
}

// the source's isinstance(actor, UserAPIKeyAuth): request kwargs carry the actor as JSON here
pub(super) fn caller_of(kwargs: &JsonObject) -> Option<MemberRouterCaller> {
    let metadata = metadata_field(kwargs)?;
    let actor = object(metadata.get("user_api_key_auth"))?;
    let encoded = serde_json::to_string(actor).ok()?;
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(&encoded).ok()?;
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).ok()?;
    MemberRouterCaller::read(&auth).ok()
}
