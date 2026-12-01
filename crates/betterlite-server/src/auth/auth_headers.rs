use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request};
use betterlite_auth::auth_errors::conversion::other_message_exception;
use betterlite_auth::auth_headers::credential::{self, CredentialError, Selection};
use betterlite_auth::auth_headers::decode::{
    DecodeError, TypedValue, auth_error, decode_auth_headers, encode_auth_headers,
};
use betterlite_auth::auth_headers::mode;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::dev_auth_mode::AuthModeFlags;
use betterlite_config::sections::auth_headers::Settings;
use betterlite_config::sections::jwt_settings::records::RoutingOverride;
use betterlite_server_base::auth_context::master_key_context;
use betterlite_server_base::key_fields::shared::hash_token_if_needed;
use secrecy::{ExposeSecret as _, SecretString};

use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::auth_key_lookup::ConfiguredMasterKey;
use crate::auth::route_match::decoded_route_path;
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;

mod tests;

const MASTER_KEY_SUBJECT: &str = "master_key";
// the server's own message for an empty selection, as LiteLLM raises it when the master key is configured
const MALFORMED_KEY_MESSAGE: &str = "Malformed API Key passed in. Ensure Key has `Bearer ` prefix.";

#[derive(Clone, Debug)]
pub struct AuthHeadersStageInput {
    pub context: AuthContext,
    pub document: TypedValue,
    pub flags: AuthModeFlags,
    pub routing_overrides: Option<Vec<RoutingOverride>>,
}

// The request becomes the credential document this stage decodes; the configured values come from the B732 slot.
// The credential check is synchronous, so the stage performs it while its input is built and hands the accepted
// context back through the authenticated input every later stage already reads.
pub(crate) fn stage_input(
    request: &Request<Body>,
    authenticated: Option<&AuthContext>,
) -> Result<StageInput, StageFailure> {
    let context = authenticated
        .cloned()
        .ok_or(AuthenticationFailure::Missing)?;
    let slot = request
        .extensions()
        .get::<Arc<ServerState>>()
        .map(|state| state.auth_headers.clone());
    let fallback = Settings::default();
    let settings = slot
        .as_ref()
        .map_or(&fallback, |entry| entry.settings.as_ref());
    let document = TypedValue {
        route: decoded_route_path(request.uri().path())
            .unwrap_or_else(|| request.uri().path().to_owned()),
        headers: lowercased_headers(request.headers()),
        query_key: query_key(request.uri().query()),
        custom_key_header_name: settings.custom_key_header_name.clone(),
        pass_through_endpoints: settings.pass_through_endpoints.clone(),
        server_root_path: slot
            .as_ref()
            .map_or_else(String::new, |entry| entry.server_root_path.clone()),
        require_auth_for_metrics_endpoint: settings.require_auth_for_metrics_endpoint,
    };
    let stage = AuthHeadersStageInput {
        context,
        document,
        flags: mode::flags(settings),
        routing_overrides: slot.and_then(|entry| entry.routing_overrides.clone()),
    };
    let master_key = request
        .extensions()
        .get::<ConfiguredMasterKey>()
        .map(|configured| configured.0.clone());
    let accepted = run_stage(&stage, master_key.as_ref())?;
    Ok(StageInput::Authenticated(Box::new(accepted)))
}

// The selected credential must be the one the earlier key stages authenticated, and the chosen validator is only
// recorded: an unverified token selector never becomes a grant here.
fn run_stage(
    stage: &AuthHeadersStageInput,
    master_key: Option<&SecretString>,
) -> Result<AuthContext, StageFailure> {
    let bytes = encode_auth_headers(&stage.document).map_err(|error| decode_failure(&error))?;
    let document = decode_auth_headers(&bytes).map_err(|error| decode_failure(&error))?;
    let selection = credential::select(&document.credential_input())
        .map_err(|error| credential_failure(&error))?;
    match selection {
        Selection::Disabled => Ok(stage.context.clone()),
        Selection::Credential(selected) => {
            let selected = selected.unwrap_or_else(|| SecretString::from(String::new()));
            agreement(&stage.context.principal, &selected, master_key)?;
            let validator = mode::select_mode(
                selected.expose_secret(),
                &document.route,
                stage.flags,
                stage.routing_overrides.as_deref(),
            );
            tracing::debug!(
                ?validator,
                "the auth header stage recorded the selected validator"
            );
            Ok(stage.context.clone())
        }
    }
}

// Starlette lowercases header names and keeps the first value of a repeated header, which B003's extraction reads.
fn lowercased_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for (name, value) in headers {
        let text: String = value
            .as_bytes()
            .iter()
            .map(|byte| char::from(*byte))
            .collect();
        values.entry(name.as_str().to_owned()).or_insert(text);
    }
    values
}

fn query_key(query: Option<&str>) -> Option<String> {
    form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .find(|(name, _value)| name == "key")
        .map(|(_name, value)| value.into_owned())
}

// Betterlite authenticated with the credential B003 extracted; when this task's selector names a different
// credential, LiteLLM would have looked up a key this proxy never saw, so the request fails closed.
fn agreement(
    principal: &Principal,
    selected: &SecretString,
    master_key: Option<&SecretString>,
) -> Result<(), StageFailure> {
    if principal.auth_method != AuthMethod::ApiKey {
        return Ok(());
    }
    let selected_text = selected.expose_secret();
    if selected_text.is_empty() {
        return Err(StageFailure::AuthHeaders(Box::new(
            other_message_exception(MALFORMED_KEY_MESSAGE),
        )));
    }
    let matched = if principal.subject == MASTER_KEY_SUBJECT {
        master_key.is_some_and(|configured| {
            master_key_context(Some(selected), configured)
                .ok()
                .flatten()
                .is_some()
        })
    } else {
        principal.credential_ref.token_id.as_deref()
            == Some(hash_token_if_needed(selected_text).as_str())
    };
    if matched {
        return Ok(());
    }
    Err(StageFailure::AuthHeaders(Box::new(
        other_message_exception(
            "the credential headers select a key other than the authenticated key",
        ),
    )))
}

fn decode_failure(error: &DecodeError) -> StageFailure {
    StageFailure::AuthHeaders(Box::new(auth_error(error)))
}

fn credential_failure(error: &CredentialError) -> StageFailure {
    StageFailure::AuthHeaders(Box::new(other_message_exception(&error.to_string())))
}
