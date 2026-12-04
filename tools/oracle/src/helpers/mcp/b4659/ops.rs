use std::future::Future;
use std::sync::Arc;

use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_mcp::oauth_identity_binding::enforce::IdentityBinder;
use betterlite_mcp::oauth_identity_binding::jwks::IssuerJwks;
use betterlite_mcp::oauth_identity_binding::principal::principals_match;
use betterlite_mcp::oauth_identity_binding::proof::{binding_proof, credential_binding_matches};
use betterlite_mcp::oauth_identity_binding::{
    ActiveUserEmail, BindingDenied, CredentialReadError, EnforceCall, IdentityClock, JsonGet,
    JsonGetError, RefreshOwnership, StoredOAuthCredential, UserCredentialStore,
};
use betterlite_mcp::oauth_state::token_rules::response::{TokenText, parse_token_response};
use betterlite_mcp::server_record::binding::{BindingMode, CallerField};
use betterlite_mcp::server_record::{MCPOAuthIdentityBinding, MCPServer};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::HelperResult;
use chrono::DateTime;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::runtime::Builder;

use super::input::{
    BindingInput, CallerFieldInput, CredentialInput, Function, Input, ModeInput, OwnershipInput,
};

const NOW_SECONDS: i64 = 1_800_000_000;

pub(super) fn reports(input: &Input) -> HelperResult {
    match input.function {
        Function::BindingProof => Ok(json!({ "proof": proof_of(input)? })),
        Function::PrincipalsMatch => Ok(json!({ "matched": match_of(input)? })),
        Function::CredentialBindingMatches => Ok(json!({ "matched": stored_match(input)? })),
        Function::Enforce => enforce(input),
    }
}

fn proof_of(input: &Input) -> Result<String, Box<HelperError>> {
    let binding = binding_required(input)?;
    let user_id = required(input.user_id.as_deref(), "user_id")?;
    let principal = required(input.principal.as_deref(), "principal")?;
    Ok(binding_proof(
        &binding,
        user_id,
        &input.server_id,
        principal,
    ))
}

fn match_of(input: &Input) -> Result<bool, Box<HelperError>> {
    let binding = binding_required(input)?;
    let upstream = required(input.upstream.as_deref(), "upstream")?;
    let caller = required(input.caller.as_deref(), "caller")?;
    Ok(principals_match(upstream, caller, &binding))
}

fn stored_match(input: &Input) -> Result<bool, Box<HelperError>> {
    let binding = binding_required(input)?;
    let Some(user_id) = input.user_id.as_deref() else {
        return Err(missing("the case lists no user_id"));
    };
    let users = FixedUsers {
        email: input.caller_email.clone(),
    };
    let runtime = Builder::new_current_thread().build().or_config_error()?;
    Ok(runtime.block_on(credential_binding_matches(
        &users,
        &binding,
        user_id,
        &input.server_id,
        input.stored_proof.as_deref(),
    )))
}

// LiteLLM's enforce_oauth_identity_binding with the three injection points replaced by the case's answers.
fn enforce(input: &Input) -> HelperResult {
    let binding = input.binding.as_ref().map(binding_of);
    let server = server_of(&input.server_id, binding.as_ref())?;
    let response_body = match &input.token_response {
        Some(token_response) => serde_json::to_string(token_response).or_value_error()?,
        None => "{}".to_owned(),
    };
    let token_response = parse_token_response(&response_body).or_value_error()?;
    let id_token = token_response
        .fields
        .as_ref()
        .and_then(|fields| fields.id_token.as_ref())
        .and_then(TokenText::secret_non_empty);
    let grant_type = required(input.grant_type.as_deref(), "grant_type")?;
    let ownership = input.ownership.as_ref().map(ownership_of);
    let call = EnforceCall {
        server: &server,
        id_token,
        litellm_user_id: input.user_id.as_deref(),
        grant_type,
        refresh_ownership: ownership.as_ref(),
        expected_nonce: input.expected_nonce.as_deref(),
    };
    let binder = binder_for(input);
    let runtime = Builder::new_current_thread().build().or_config_error()?;
    match runtime.block_on(binder.enforce_oauth_identity_binding(&call)) {
        Ok(proof) => Ok(json!({ "proof": proof, "denial": null })),
        Err(denied) => Ok(json!({ "proof": null, "denial": denial_json(&denied) })),
    }
}

fn denial_json(denied: &BindingDenied) -> Value {
    let detail = denied.detail();
    json!({
        "status": denied.status().as_u16(),
        "error": detail.error.as_str(),
        "error_description": detail.error_description,
        "server_id": detail.server_id,
        "credential_owner": detail.credential_owner,
        "credential_stored": detail.credential_stored,
    })
}

fn binder_for(input: &Input) -> IdentityBinder<FixedJsonGet, FixedUsers, FixedStore> {
    let json = FixedJsonGet {
        keys: input.jwks.clone().unwrap_or_default(),
        error: input.jwks_error.clone(),
    };
    let users = FixedUsers {
        email: input.caller_email.clone(),
    };
    let store = FixedStore {
        credential: credential_of(input.stored_credential.as_ref()),
    };
    let clock: IdentityClock =
        Arc::new(|| DateTime::from_timestamp(NOW_SECONDS, 0).unwrap_or_default());
    IdentityBinder::new(
        IssuerJwks::new(json, Arc::clone(&clock)),
        users,
        store,
        clock,
    )
}

fn credential_of(input: Option<&CredentialInput>) -> Option<StoredOAuthCredential> {
    let entry = input?;
    Some(StoredOAuthCredential {
        refresh_token: entry.refresh_token.clone().map(SecretString::from),
        identity_binding_proof: entry.identity_binding_proof.clone(),
    })
}

fn ownership_of(input: &OwnershipInput) -> RefreshOwnership {
    match input {
        OwnershipInput::Proven => RefreshOwnership::Proven,
        OwnershipInput::Presented { token } => {
            RefreshOwnership::Presented(SecretString::from(token.clone()))
        }
    }
}

fn server_of(
    server_id: &str,
    binding: Option<&MCPOAuthIdentityBinding>,
) -> Result<MCPServer, Box<HelperError>> {
    let binding_value = match binding {
        Some(configured) => serde_json::to_value(configured).or_value_error()?,
        None => Value::Null,
    };
    let value = json!({
        "server_id": server_id,
        "name": "Server",
        "transport": "http",
        "auth_type": "oauth2",
        "oauth2_flow": "authorization_code",
        "oauth_identity_binding": binding_value,
    });
    serde_json::from_value(value).or_value_error()
}

fn binding_required(input: &Input) -> Result<MCPOAuthIdentityBinding, Box<HelperError>> {
    input
        .binding
        .as_ref()
        .map(binding_of)
        .ok_or_else(|| missing("the case lists no binding"))
}

fn binding_of(input: &BindingInput) -> MCPOAuthIdentityBinding {
    MCPOAuthIdentityBinding {
        mode: mode_of(input.mode),
        issuer: input.issuer.clone(),
        jwks_url: input.jwks_url.clone(),
        audiences: input.audiences.clone(),
        principal_claim: input.principal_claim.clone(),
        caller_field: caller_field_of(input.caller_field),
        require_email_verified: input.require_email_verified,
    }
}

const fn mode_of(mode: ModeInput) -> BindingMode {
    match mode {
        ModeInput::Disabled => BindingMode::Disabled,
        ModeInput::Audit => BindingMode::Audit,
        ModeInput::Enforce => BindingMode::Enforce,
    }
}

const fn caller_field_of(field: CallerFieldInput) -> CallerField {
    match field {
        CallerFieldInput::UserEmail => CallerField::UserEmail,
        CallerFieldInput::UserId => CallerField::UserId,
    }
}

fn required<'value>(
    value: Option<&'value str>,
    field: &str,
) -> Result<&'value str, Box<HelperError>> {
    let Some(text) = value else {
        return Err(missing(&format!("the case lists no {field}")));
    };
    Ok(text)
}

fn missing(message: &str) -> Box<HelperError> {
    Box::new(HelperError {
        class: "ValueError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: message.to_owned(),
    })
}

// The JWKS fetcher: the case's key list, and its error for every URL; a discovery URL answers with a jwks_uri.
#[derive(Clone, Default)]
struct FixedJsonGet {
    keys: Vec<Value>,
    error: Option<String>,
}

impl JsonGet for FixedJsonGet {
    fn get_json(&self, url: &str) -> impl Future<Output = Result<JsonValue, JsonGetError>> + Send {
        let result = self.error.as_ref().map_or_else(
            || document(url, &self.keys),
            |message| {
                Err(JsonGetError {
                    message: message.clone(),
                })
            },
        );
        async move { result }
    }
}

fn document(url: &str, keys: &[Value]) -> Result<JsonValue, JsonGetError> {
    let value = if url.ends_with("/.well-known/openid-configuration") {
        json!({ "jwks_uri": "https://issuer.example/jwks" })
    } else {
        json!({ "keys": keys })
    };
    serde_json::from_value(value).map_err(|error| JsonGetError {
        message: error.to_string(),
    })
}

// The active-user lookup: the case's caller email for the user_email caller field.
struct FixedUsers {
    email: Option<String>,
}

impl ActiveUserEmail for FixedUsers {
    fn active_user_email(&self, _user_id: &str) -> impl Future<Output = Option<String>> + Send {
        let email = self.email.clone();
        async move { email }
    }
}

// The stored credential lookup: the case's one row for the server.
struct FixedStore {
    credential: Option<StoredOAuthCredential>,
}

impl UserCredentialStore for FixedStore {
    fn oauth_credential(
        &self,
        _user_id: &str,
        _server_id: &str,
    ) -> impl Future<Output = Result<Option<StoredOAuthCredential>, CredentialReadError>> + Send
    {
        let credential = self.credential.clone();
        async move { Ok(credential) }
    }
}
