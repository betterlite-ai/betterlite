use std::borrow::Cow;
use std::collections::BTreeMap;

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::{SourceIdentity, source_identity};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_base::session::session_id_from_request;
use betterlite_logging::spend_metadata::redaction::is_non_secret_key_value;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::sensitive_data_routing::identity::PrincipalIdentity;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;

const CLAIM_DELIMITERS: &AsciiSet = &CONTROLS.add(b':').add(b'|').add(b'%');

// typed accessors skip opaque spans and naive reset timestamps that serializing the whole auth rejects
#[derive(Debug, Default)]
pub(super) struct SessionPrincipal<'auth> {
    pub(super) tenant: Option<Cow<'auth, str>>,
    pub(super) user_id: Option<&'auth str>,
    pub(super) team_id: Option<&'auth str>,
    pub(super) org_id: Option<&'auth str>,
}

impl<'auth> From<&'auth UserAPIKeyAuth> for SessionPrincipal<'auth> {
    fn from(auth: &'auth UserAPIKeyAuth) -> Self {
        let source = source_identity(auth);
        // A token alone does not establish API-key provenance for a keyless caller.
        let tenant = match account_limits(auth).hashed_api_key {
            Some(value) if !value.is_empty() => Some(routing_key_id(auth, &source, value)),
            Some(_) | None => escaped_tenant(&source).map(Cow::Owned),
        };
        Self {
            tenant,
            user_id: source.user_id,
            team_id: source.team_id,
            org_id: source.org_id,
        }
    }
}

impl<'principal> From<&'principal SessionPrincipal<'_>> for PrincipalIdentity<'principal> {
    fn from(principal: &'principal SessionPrincipal<'_>) -> Self {
        Self {
            hashed_api_key: principal.tenant.as_deref(),
            user_id: principal.user_id,
            team_id: principal.team_id,
            org_id: principal.org_id,
        }
    }
}

// Only authenticated virtual keys can vouch for a digest. A presented credential can itself be 64 hex digits.
pub(super) fn routing_key_id<'auth>(
    auth: &'auth UserAPIKeyAuth,
    source: &SourceIdentity<'_>,
    value: &str,
) -> Cow<'auth, str> {
    if source.via_virtual_key
        && let Some(digest) = key_identity(auth).token_hash
        && is_non_secret_key_value(digest, None)
    {
        return Cow::Borrowed(digest);
    }
    let service = match (source.team_id, source.user_id) {
        (Some("litellm-internal-health-check"), _) => Some("litellm-internal-health-check"),
        (Some("litellm-cli"), _) => Some("litellm-cli"),
        (Some("system"), Some("system")) => Some("litellm_internal_jobs"),
        _ => None,
    };
    if let Some(alias) = service
        && bool::from(value.as_bytes().ct_eq(alias.as_bytes()))
    {
        return Cow::Borrowed(alias);
    }
    let fingerprint = Sha256::new()
        .chain_update(b"sensitive-routing-key:")
        .chain_update(value.as_bytes())
        .finalize();
    Cow::Owned(format!("~key:{}", hex::encode(fingerprint)))
}

// A distinct namespace keeps escaped claims separate from literal percent sequences already stored by LiteLLM.
fn escaped_tenant(source: &SourceIdentity<'_>) -> Option<String> {
    let claims = [source.user_id, source.team_id, source.org_id];
    if !claims
        .iter()
        .flatten()
        .any(|value| value.contains([':', '|', '%']))
    {
        return None;
    }
    let [user, team, org] =
        claims.map(|claim| utf8_percent_encode(claim.unwrap_or_default(), CLAIM_DELIMITERS));
    Some(format!("~claims:{user}:{team}:{org}"))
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
