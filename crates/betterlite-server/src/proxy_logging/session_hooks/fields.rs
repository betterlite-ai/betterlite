use std::collections::BTreeMap;

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_base::session::session_id_from_request;
use betterlite_openai::openai_base_config::Object as JsonMap;

// typed accessors skip opaque spans and naive reset timestamps that serializing the whole auth rejects
#[derive(Debug, Default)]
pub(super) struct SessionPrincipal {
    pub(super) hashed_api_key: Option<String>,
    pub(super) user_id: Option<String>,
    pub(super) team_id: Option<String>,
    pub(super) org_id: Option<String>,
    pub(super) agent_id: Option<String>,
}

impl From<&UserAPIKeyAuth> for SessionPrincipal {
    fn from(auth: &UserAPIKeyAuth) -> Self {
        let key = key_identity(auth);
        let source = source_identity(auth);
        Self {
            hashed_api_key: key.token_hash.map(str::to_owned),
            user_id: source.user_id.map(str::to_owned),
            team_id: source.team_id.map(str::to_owned),
            org_id: source.org_id.map(str::to_owned),
            agent_id: source.agent_id.map(str::to_owned),
        }
    }
}

// get_session_id_from_request_data over the three places the request can carry the id
pub(super) fn routing_session_id(data: &JsonMap) -> Option<String> {
    let mut source = JsonMap::new();
    if let Some(value) = data.get("litellm_session_id") {
        let _previous_top = source.insert("litellm_session_id".to_owned(), value.clone());
    }
    for bucket_name in ["metadata", "litellm_metadata"] {
        let Some(JsonValue::Object(bucket)) = data.get(bucket_name) else {
            continue;
        };
        let Some(session_id) = bucket.get("session_id") else {
            continue;
        };
        let mut copy = JsonMap::new();
        let _previous_session = copy.insert("session_id".to_owned(), session_id.clone());
        let _previous_bucket = source.insert(bucket_name.to_owned(), JsonValue::Object(copy));
    }
    let body: BTreeMap<String, GuardrailValue> =
        serde_json::from_value(JsonValue::Object(source)).ok()?;
    session_id_from_request(&body)
}
