use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Function {
    BindingProof,
    PrincipalsMatch,
    CredentialBindingMatches,
    Enforce,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum ModeInput {
    Disabled,
    Audit,
    Enforce,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CallerFieldInput {
    UserEmail,
    UserId,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BindingInput {
    pub(super) mode: ModeInput,
    pub(super) issuer: String,
    pub(super) jwks_url: Option<String>,
    pub(super) audiences: Vec<String>,
    pub(super) principal_claim: String,
    pub(super) caller_field: CallerFieldInput,
    pub(super) require_email_verified: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum OwnershipInput {
    Proven,
    Presented { token: String },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CredentialInput {
    pub(super) refresh_token: Option<String>,
    pub(super) identity_binding_proof: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(super) function: Function,
    pub(super) binding: Option<BindingInput>,
    pub(super) server_id: String,
    pub(super) user_id: Option<String>,
    pub(super) principal: Option<String>,
    pub(super) upstream: Option<String>,
    pub(super) caller: Option<String>,
    pub(super) stored_proof: Option<String>,
    pub(super) caller_email: Option<String>,
    pub(super) jwks: Option<Vec<Value>>,
    pub(super) jwks_error: Option<String>,
    pub(super) token_response: Option<BTreeMap<String, Value>>,
    pub(super) grant_type: Option<String>,
    pub(super) ownership: Option<OwnershipInput>,
    pub(super) expected_nonce: Option<String>,
    pub(super) stored_credential: Option<CredentialInput>,
}
