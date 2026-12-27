use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::{SourceIdentity, source_identity};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::responses_tool_results::caller_store::{
    ToolCallCaller, ToolCallIdentity, ToolCallStore,
};
use betterlite_guardrails::guardrail_base::session::session_id_from_request;
use betterlite_logging::spend_metadata::redaction::is_non_secret_key_value;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::sensitive_data_routing::identity::PrincipalIdentity;
use betterlite_server_guardrails::guardrail_dispatch::ports::CallerToolCalls;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;

use crate::state::ServerState;

const CLAIM_DELIMITERS: &AsciiSet = &CONTROLS.add(b':').add(b'|').add(b'%');

// typed accessors skip opaque spans and naive reset timestamps that serializing the whole auth rejects
#[derive(Debug, Default)]
pub(crate) struct SessionPrincipal<'auth> {
    pub(super) tenant: Option<Cow<'auth, str>>,
    pub(super) user_id: Option<Cow<'auth, str>>,
    pub(super) team_id: Option<Cow<'auth, str>>,
    pub(super) org_id: Option<Cow<'auth, str>>,
}

impl<'auth> From<&'auth UserAPIKeyAuth> for SessionPrincipal<'auth> {
    fn from(auth: &'auth UserAPIKeyAuth) -> Self {
        let source = source_identity(auth);
        // construct normalizes both fields together. Only constructed_identity restores the raw API key.
        let credential = account_limits(auth).hashed_api_key.map(|value| {
            if let Some((scheme, key)) = value.split_once(' ')
                && scheme.eq_ignore_ascii_case("bearer")
                && let Some(normalized) = key_identity(auth).token_hash
                && !bool::from(normalized.as_bytes().ct_eq(value.as_bytes()))
            {
                key
            } else {
                value
            }
        });
        let tenant = credential
            .filter(|value| !value.is_empty())
            .map(|value| routing_key_id(auth, &source, value));
        // Escape each claim before the router joins labels with colons and pipes.
        let [user_id, team_id, org_id] =
            [source.user_id, source.team_id, source.org_id].map(|claim| {
                claim.map(|value| Cow::from(utf8_percent_encode(value, CLAIM_DELIMITERS)))
            });
        Self {
            tenant,
            user_id,
            team_id,
            org_id,
        }
    }
}

impl<'principal> From<&'principal SessionPrincipal<'_>> for PrincipalIdentity<'principal> {
    fn from(principal: &'principal SessionPrincipal<'_>) -> Self {
        Self {
            hashed_api_key: principal.tenant.as_deref(),
            user_id: principal.user_id.as_deref(),
            team_id: principal.team_id.as_deref(),
            org_id: principal.org_id.as_deref(),
        }
    }
}

impl<'caller> From<&'caller SessionPrincipal<'_>> for ToolCallIdentity<'caller> {
    fn from(principal: &'caller SessionPrincipal<'_>) -> Self {
        Self {
            tenant: principal.tenant.as_deref(),
            user_id: principal.user_id.as_deref(),
            team_id: principal.team_id.as_deref(),
        }
    }
}

pub(crate) fn caller_tool_calls(
    store: &ToolCallStore,
    master_key: bool,
    auth: Option<&UserAPIKeyAuth>,
) -> Arc<DualLocalCache> {
    let principal = auth.map(SessionPrincipal::from).unwrap_or_default();
    let identity = ToolCallIdentity::from(&principal);
    let identified = [identity.tenant, identity.user_id, identity.team_id]
        .into_iter()
        .flatten()
        .any(|value| !value.is_empty());
    let caller = if identified || master_key {
        ToolCallCaller::Authenticated(identity)
    } else {
        ToolCallCaller::Unauthenticated
    };
    store.for_caller(&caller)
}

pub struct CallerToolCallStore {
    pub store: Arc<ToolCallStore>,
    pub master_key: bool,
}

impl CallerToolCallStore {
    // the server's one store, scoped by whether general_settings names a master key
    #[must_use]
    pub fn of_server(state: &ServerState) -> Self {
        Self {
            store: Arc::clone(&state.shared.tool_calls),
            master_key: state.config.general_settings.master_key.is_some(),
        }
    }
}

impl CallerToolCalls for CallerToolCallStore {
    fn for_key(&self, auth: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache> {
        caller_tool_calls(&self.store, self.master_key, auth)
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
    Cow::Owned(format!("key:{}", hex::encode(fingerprint)))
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
