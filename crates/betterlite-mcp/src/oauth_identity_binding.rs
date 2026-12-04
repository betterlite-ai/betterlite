pub mod enforce;
pub mod id_token;
pub mod jwks;
pub mod port_types;
pub mod principal;
pub mod proof;
pub mod refresh;

mod tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use betterlite_db::mcp_stored_contracts::JsonValue;
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use thiserror::Error;

use crate::server_record::binding::{BindingMode, CallerField};
use crate::server_record::{MCPOAuthIdentityBinding, MCPServer};

// B10066's three types, named here so every caller imports the binding API from one module.
pub type BindingDenied = port_types::BindingDenied;
pub type RefreshOwnership = port_types::RefreshOwnership;
pub type RejectionCode = port_types::RejectionCode;

// The claims of a verified id_token, and the fields of a token response, in the stored JSON model.
pub type JsonFields = BTreeMap<String, JsonValue>;

// Every expiry, nonce and cache decision reads this clock: B8621 supplies the system clock and tests pin one.
pub type IdentityClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

// LiteLLM's _BindingRejection: the code and description a caller turns into a 403 detail or an audit line.
#[derive(Clone, Debug)]
pub struct Rejection {
    pub code: RejectionCode,
    pub description: String,
}

impl Rejection {
    #[must_use]
    pub const fn binding_failed(description: String) -> Self {
        Self {
            code: RejectionCode::BindingFailed,
            description,
        }
    }
}

// The cause a JsonGet failure carries in its Display text: a non-2xx status or a body that is not JSON.
#[derive(Debug, Error)]
#[error("{message}")]
pub struct JsonGetError {
    pub message: String,
}

// The cause a credential lookup failure carries; the refresh path reads every one as no credential.
#[derive(Debug, Error)]
#[error("{message}")]
pub struct CredentialReadError {
    pub message: String,
}

// LiteLLM's jwks_fetcher: the Oauth2Check pooled GET, whose error Display text is the cause.
pub trait JsonGet: Send + Sync {
    fn get_json(&self, url: &str) -> impl Future<Output = Result<JsonValue, JsonGetError>> + Send;
}

// LiteLLM's caller_principal_loader for the user_email caller field: None for every failure and for no email.
pub trait ActiveUserEmail: Send + Sync {
    fn active_user_email(&self, user_id: &str) -> impl Future<Output = Option<String>> + Send;
}

// LiteLLM's stored_refresh_token_loader: the one stored per-user OAuth credential of a server.
pub trait UserCredentialStore: Send + Sync {
    fn oauth_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<Option<StoredOAuthCredential>, CredentialReadError>> + Send;
}

// The two binding fields of LiteLLM's stored per-user OAuth credential row.
#[derive(Clone, Debug)]
pub struct StoredOAuthCredential {
    pub refresh_token: Option<SecretString>,
    pub identity_binding_proof: Option<String>,
}

// LiteLLM's VerifiedRefreshToken: the stored token that proved ownership and the proof it carried.
#[derive(Clone, Debug)]
pub struct VerifiedRefreshToken {
    pub refresh_token: SecretString,
    pub binding_proof: String,
}

// One validation's arguments, as one value so the trait method stays under the argument limit.
#[derive(Clone, Copy, Debug)]
pub struct BindingRequest<'request> {
    pub server: &'request MCPServer,
    pub id_token: Option<&'request SecretString>,
    pub litellm_user_id: Option<&'request str>,
    pub grant_type: &'request str,
    pub refresh_ownership: Option<&'request RefreshOwnership>,
}

// LiteLLM's BindingValidator Protocol: B4676's authorize path and the refresher validate through it.
pub trait BindingValidator: Send + Sync {
    fn validate(
        &self,
        request: &BindingRequest<'_>,
    ) -> impl Future<Output = Result<Option<String>, BindingDenied>> + Send;
}

// enforce_oauth_identity_binding's arguments plus the authorization_code transaction nonce.
#[derive(Clone, Copy, Debug)]
pub struct EnforceCall<'request> {
    pub server: &'request MCPServer,
    pub id_token: Option<&'request SecretString>,
    pub litellm_user_id: Option<&'request str>,
    pub grant_type: &'request str,
    pub refresh_ownership: Option<&'request RefreshOwnership>,
    pub expected_nonce: Option<&'request str>,
}

// evaluate_refresh_ownership's arguments: the binding, the caller and the presented ownership.
#[derive(Clone, Copy, Debug)]
pub struct RefreshCheck<'request> {
    pub binding: &'request MCPOAuthIdentityBinding,
    pub user_id: Option<&'request str>,
    pub server_id: &'request str,
    pub ownership: Option<&'request RefreshOwnership>,
}

#[must_use]
pub(crate) const fn mode_name(mode: BindingMode) -> &'static str {
    match mode {
        BindingMode::Disabled => "disabled",
        BindingMode::Audit => "audit",
        BindingMode::Enforce => "enforce",
    }
}

#[must_use]
pub(crate) const fn caller_field_name(field: CallerField) -> &'static str {
    match field {
        CallerField::UserEmail => "user_email",
        CallerField::UserId => "user_id",
    }
}
