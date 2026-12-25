use super::field_error;
use crate::api::skills::get_delete::handler::SkillsHandlerError;
use crate::api::skills::wiring::lookup::skill_projection;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::identity_store::principal::principal_from_key;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use std::collections::BTreeMap;

pub(super) fn caller_principal(
    caller: Option<&Json>,
) -> Result<Option<Principal>, SkillsHandlerError> {
    let Some(selected) = caller.filter(|candidate| !matches!(candidate, Json::Null)) else {
        return Ok(None);
    };
    let text =
        serde_json::to_string(selected).map_err(|_error| field_error("user_api_key_auth"))?;
    if let Json::Object(object) = selected
        && object.contains_key("principal_type")
    {
        let parsed: Principal =
            serde_json::from_str(&text).map_err(|_error| field_error("user_api_key_auth"))?;
        return Ok(Some(parsed));
    }
    let entries: BTreeMap<String, JsonData> =
        serde_json::from_str(&text).map_err(|_error| field_error("user_api_key_auth"))?;
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(entries))
        .map_err(|_error| field_error("user_api_key_auth"))?;
    let principal = principal_from_key(&key, skill_projection(&key));
    Ok(Some(principal))
}
