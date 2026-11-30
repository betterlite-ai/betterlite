use std::time::SystemTime;

use async_trait::async_trait;
use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::dev_auth_mode::AuthModeFlags;
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_bedrock::embedding_call::Clock;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;

use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::saml_entrypoints::error::internal_error;

// B10175's chain behind a port, so the routes can be tested with fixed credentials and a recorded region
#[async_trait]
pub trait AwsCredentials: Send + Sync {
    async fn credentials(&self, region: Option<&str>) -> Result<Credentials, CredentialError>;
}

#[async_trait]
impl AwsCredentials for AwsCredentialChain {
    async fn credentials(&self, region: Option<&str>) -> Result<Credentials, CredentialError> {
        // the Bedrock route passes no region and the Comprehend route its own, exactly as get_credentials gets them
        self.resolve_with_region(&AwsSettings::default(), region)
            .await
    }
}

// B3603's FilterSettings borrows its parts, so the deps own copies and each request builds one
#[derive(Clone, Default)]
pub struct CallerFilterSettings {
    pub master_key: Option<SecretString>,
    pub auth_mode: AuthModeFlags,
    pub custom_auth_configured: bool,
    pub litellm_key_header_name: Option<String>,
    pub endpoint_headers: Vec<JsonObject>,
}

// the signer takes the time as an argument, so the routes read it from here instead of the wall clock
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

// the key the global auth stage put in the extensions, or LiteLLM's bare UserAPIKeyAuth()
#[must_use]
pub(super) fn request_auth(request: &Request) -> Result<UserAPIKeyAuth, AuthError> {
    let source = request
        .extensions()
        .get::<AuthContext>()
        .and_then(|context| context.principal.source_key.0.clone());
    default_management_auth(source.as_ref())
}

#[must_use]
pub(super) fn caller_failure(error: &AuthError) -> Response {
    tracing::error!(error = %error, "the caller's key could not be read");
    internal_error()
}
