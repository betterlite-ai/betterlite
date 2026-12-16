use std::borrow::Cow;
use std::collections::BTreeMap;

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_base::session::session_id_from_request;
use betterlite_logging::spend_metadata::redaction::is_non_secret_key_value;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::sensitive_data_routing::identity::PrincipalIdentity;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use subtle::ConstantTimeEq as _;

const CLAIM_DELIMITERS: &AsciiSet = &CONTROLS.add(b':').add(b'|').add(b'%');

// typed accessors skip opaque spans and naive reset timestamps that serializing the whole auth rejects
#[derive(Debug, Default)]
pub(super) struct SessionPrincipal<'auth> {
    pub(super) hashed_api_key: Option<Cow<'auth, str>>,
    pub(super) user_id: Option<Cow<'auth, str>>,
    pub(super) team_id: Option<Cow<'auth, str>>,
    pub(super) org_id: Option<Cow<'auth, str>>,
}

impl<'auth> From<&'auth UserAPIKeyAuth> for SessionPrincipal<'auth> {
    fn from(auth: &'auth UserAPIKeyAuth) -> Self {
        let key = key_identity(auth);
        let source = source_identity(auth);
        // token-only auth has no api_key, so LiteLLM scopes its routes by the user, team and org claims instead
        let carries_api_key = account_limits(auth).hashed_api_key.is_some();
        let hashed_api_key = key
            .token_hash
            .filter(|value| carries_api_key && !value.is_empty())
            .map(routing_key_id);
        Self {
            hashed_api_key,
            user_id: source.user_id.map(routing_claim),
            team_id: source.team_id.map(routing_claim),
            org_id: source.org_id.map(routing_claim),
        }
    }
}

impl<'principal> From<&'principal SessionPrincipal<'_>> for PrincipalIdentity<'principal> {
    fn from(principal: &'principal SessionPrincipal<'_>) -> Self {
        Self {
            hashed_api_key: principal.hashed_api_key.as_deref(),
            user_id: principal.user_id.as_deref(),
            team_id: principal.team_id.as_deref(),
            org_id: principal.org_id.as_deref(),
        }
    }
}

// The auth digest can still be an opaque provider credential for keys without the sk- prefix.
fn routing_key_id(value: &str) -> Cow<'_, str> {
    let jobs_alias = bool::from(value.as_bytes().ct_eq(b"litellm_internal_jobs"));
    if is_non_secret_key_value(value, None) || jobs_alias {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(hash_token(value))
    }
}

// The handler joins claims with pipes and separates the tenant from the session with a colon.
fn routing_claim(value: &str) -> Cow<'_, str> {
    if value.contains([':', '|', '%']) {
        Cow::from(utf8_percent_encode(value, CLAIM_DELIMITERS))
    } else {
        Cow::Borrowed(value)
    }
}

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
