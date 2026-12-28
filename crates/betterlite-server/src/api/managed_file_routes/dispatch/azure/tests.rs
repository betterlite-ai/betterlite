#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, ProviderFailure, SourceFailure, TokenReply,
};
use betterlite_azure::oidc_exchange::OidcExchangeInput;
use betterlite_config::sections::azure_credentials::DEFAULT_SCOPE;
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_http::client_kind::ClientKind;
use betterlite_models::controls::call_params::TrustedCredentials;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::super::tests::{OK, gateway};
use super::{DeleteParams, Operation, ProviderCall, Reply, authentication, azure_files, open};
use crate::api::batch_create_route::tests::{seen_lines, upstream};

struct TestSources;

struct Token(&'static str);

impl CallableTokenProvider for Token {
    fn token(&self) -> Result<TokenReply, ProviderFailure> {
        Ok(TokenReply::Text(SecretString::from(self.0)))
    }
}

impl CredentialSources for TestSources {
    fn client_secret<'source>(
        &'source self,
        record: &ClientSecretRecord,
    ) -> Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure> {
        assert_eq!(record.tenant_id, "tenant");
        assert_eq!(record.client_id, "client");
        assert_eq!(record.client_secret.expose_secret(), "confidential");
        assert_eq!(record.scope, DEFAULT_SCOPE);
        Ok(Arc::new(Token("granted")))
    }
    fn username_password<'source>(
        &'source self,
        _record: &UsernamePasswordRecord,
    ) -> Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure> {
        panic!("no username is configured")
    }
    fn sdk_refresh<'source>(
        &'source self,
        scope: &str,
    ) -> Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure> {
        assert_eq!(scope, DEFAULT_SCOPE);
        Ok(Arc::new(Token("refreshed")))
    }
    fn default_credential<'source>(
        &'source self,
        _scope: &'source str,
    ) -> Option<Arc<dyn CallableTokenProvider + 'source>> {
        panic!("no fallback is needed")
    }
    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        assert_eq!(input.azure_client_id.as_deref(), Some("client"));
        assert_eq!(input.azure_tenant_id.as_deref(), Some("tenant"));
        assert_eq!(input.azure_ad_token.expose_secret(), "oidc/fixture");
        assert_eq!(input.scope.as_deref(), Some(DEFAULT_SCOPE));
        Ok(SecretString::from("exchanged"))
    }
}

#[rstest]
#[case::client_secret("client_secret", "confidential", "granted")]
#[case::oidc("azure_ad_token", "oidc/fixture", "exchanged")]
#[case::refresh("azure_scope", DEFAULT_SCOPE, "refreshed")]
#[tokio::test]
async fn azure_grants(#[case] field: &str, #[case] value: &str, #[case] bearer: &str) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let (server, _) = gateway("litellm_settings: {enable_azure_ad_token_refresh: true}");
    let trusted = TrustedCredentials {
        values: [
            ("tenant_id", "tenant"),
            ("client_id", "client"),
            (field, value),
        ]
        .into_iter()
        .map(|(key, text)| (key.to_owned(), SecretString::from(text)))
        .collect(),
    };
    let params = DeleteParams {
        credentials: Some(&trusted),
        api_key: None,
        api_base: None,
    };
    let call = ProviderCall {
        api_base: Some(base.trim_end_matches("/v1").to_owned()),
        api_version: Some("2024-02-01".to_owned()),
        api_key: None,
        mode: ClientKind::Asynchronous,
        organization: None,
        timeout: FineTuningTimeout::Seconds(10.0),
        max_retries: None,
    };
    let opened = open(&server, call, authentication(&params), &TestSources).unwrap();
    let result = azure_files::call(&opened, &server.shared.client, Operation::Delete("f"))
        .await
        .unwrap();
    assert!(matches!(result, Reply::Deleted(_)));
    assert_eq!(
        seen_lines(&seen),
        [format!("DELETE /openai/files/f Bearer {bearer}")]
    );
}
