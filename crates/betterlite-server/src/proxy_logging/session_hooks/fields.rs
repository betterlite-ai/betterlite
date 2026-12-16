use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_guardrails::guardrail_base::session::session_id_from_request;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::guardrails::callback_caps::errors::ProxyHookError;

// the auth fields the two hooks read, all taken off the key's serialized form
#[derive(Debug, Default)]
pub(super) struct SessionPrincipal {
    pub(super) hashed_api_key: Option<String>,
    pub(super) user_id: Option<String>,
    pub(super) team_id: Option<String>,
    pub(super) org_id: Option<String>,
    pub(super) agent_id: Option<String>,
}

impl TryFrom<&UserAPIKeyAuth> for SessionPrincipal {
    type Error = serde_json::Error;

    fn try_from(auth: &UserAPIKeyAuth) -> Result<Self, Self::Error> {
        let facts: PrincipalFacts = serde_json::from_value(serde_json::to_value(auth)?)?;
        Ok(Self {
            hashed_api_key: facts.api_key_hash,
            user_id: facts.user_id,
            team_id: facts.team_id,
            org_id: facts.org_id,
            agent_id: facts.agent_id,
        })
    }
}

pub(super) fn key_read_error(error: &serde_json::Error) -> ProxyHookError {
    ProxyHookError::Http {
        status: 500_u16,
        detail: format!("the authenticated key could not be read: {error}"),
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
