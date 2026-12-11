use betterlite_auth::jwt_claims::TypedValue;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_management::jwt_auth::result::{BuilderResult, user_api_key_auth};
use secrecy::SecretString;
use serde_json::Value;

use super::input::Input;

const FIELDS: [&str; 10] = [
    "user_role",
    "user_id",
    "user_email",
    "team_id",
    "org_id",
    "end_user_id",
    "agent_id",
    "jwt_claims",
    "user_tpm_limit",
    "user_rpm_limit",
];

// user_api_key_auth_from_result over one scripted builder result, read back as the fields every consumer sees.
pub(crate) fn answer(input: &Input) -> HelperResult {
    let result = builder_result(input)?;
    let key = user_api_key_auth(&result).or_value_error()?;
    let text = serde_json::to_string(&key).or_value_error()?;
    let serialized: Value = serde_json::from_str(&text).or_value_error()?;
    Ok(selected(&serialized))
}

fn builder_result(input: &Input) -> Result<BuilderResult, Box<HelperError>> {
    let claims: TypedValue = serde_json::from_value(input.claims.clone()).or_value_error()?;
    Ok(BuilderResult {
        is_proxy_admin: input.is_proxy_admin,
        team_id: input.team_id.clone(),
        team_object: None,
        user_id: input.user_id.clone(),
        user_email: input.user_email.clone(),
        user_object: None,
        org_id: input.org_id.clone(),
        end_user_id: input.end_user_id.clone(),
        token: SecretString::from(input.token.clone()),
        team_membership: None,
        claims,
        agent_id: input.agent_id.clone(),
        managed: None,
    })
}

fn selected(serialized: &Value) -> Value {
    let mut fields = serde_json::Map::new();
    for name in FIELDS {
        let value = serialized.get(name).cloned().unwrap_or(Value::Null);
        fields.insert(name.to_owned(), value);
    }
    Value::Object(fields)
}
