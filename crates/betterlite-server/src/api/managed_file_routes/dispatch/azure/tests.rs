#![cfg(test)]

use super::super::super::tests::{OK, gateway};
use super::ServerState;
use super::Sources;
use super::{AzureHttp, Grants, ProductionClock};
use super::{
    DeleteParams, Operation, ProviderCall, Reply, authentication, azure_files, invalid, open,
};
use crate::api::batch_create_route::tests::{seen_lines, upstream};
use crate::routes::tests::state_in;
use axum::http::StatusCode;
use betterlite_azure::azure_client_secret::{SecretResolver as _, SecretSnapshot};
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, ProviderFailure, SourceFailure, TokenReply,
};
use betterlite_azure::endpoints::identity::client_identity;
use betterlite_azure::endpoints::projection::LiteLlmParams;
use betterlite_azure::oidc_exchange::OidcExchangeInput;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::azure_credentials::DEFAULT_SCOPE;
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_http::client_kind::ClientKind;
use betterlite_models::controls::call_params::TrustedCredentials;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use tokio::runtime::Handle;
use tokio::task::JoinSet;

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
        if record.tenant_id != "tenant"
            || record.client_id != "client"
            || record.client_secret.expose_secret() != "confidential"
        {
            return Err(invalid(io::Error::other("unexpected client-secret record")));
        }
        check_scope(&record.scope)?;
        Ok(Arc::new(Token("granted")))
    }
    fn username_password<'source>(
        &'source self,
        _record: &UsernamePasswordRecord,
    ) -> Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure> {
        Err(invalid(io::Error::other("no username is configured")))
    }
    fn sdk_refresh<'source>(
        &'source self,
        scope: &str,
    ) -> Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure> {
        check_scope(scope)?;
        Ok(Arc::new(Token("refreshed")))
    }
    fn default_credential<'source>(
        &'source self,
        _scope: &'source str,
    ) -> Option<Arc<dyn CallableTokenProvider + 'source>> {
        panic!("no fallback is needed")
    }
    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        if input.azure_client_id.as_deref() != Some("client")
            || input.azure_tenant_id.as_deref() != Some("tenant")
            || input.azure_ad_token.expose_secret() != "oidc/fixture"
            || input.scope.as_deref() != Some(DEFAULT_SCOPE)
        {
            return Err(invalid(io::Error::other("unexpected OIDC exchange input")));
        }
        Ok(SecretString::from("exchanged"))
    }
}

fn check_scope(scope: &str) -> Result<(), SourceFailure> {
    if scope != DEFAULT_SCOPE {
        return Err(invalid(io::Error::other("unexpected Azure grant scope")));
    }
    Ok(())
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

#[tokio::test]
async fn oidc_source_exchange() {
    let reply = r#"{"access_token":"issued","expires_in":3600}"#;
    let (base, seen, _tasks) = upstream(StatusCode::OK, reply).await;
    let environment = BTreeMap::from([
        ("AZURE_AUTHORITY_HOST".to_owned(), base),
        ("ASSERTION".to_owned(), "identity".to_owned()),
    ]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("")
    .unwrap();
    let server = state_in(&config, environment);
    let grants = grants_for(&server);
    let mut sources = test_sources(&server, &grants);
    let token = sources.get_secret_str("ASSERTION").await.unwrap();
    assert_eq!(token.expose_secret(), "identity");
    assert!(sources.get_secret_str("ABSENT").await.is_none());
    let assertion = SecretString::from("oidc/env/ASSERTION");
    sources.values = SecretSnapshot::prepare(&sources, None, Some(&assertion)).await;
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || {
        let input = OidcExchangeInput {
            azure_ad_token: assertion,
            azure_tenant_id: Some("tenant".to_owned()),
            azure_client_id: Some("client".to_owned()),
            scope: None,
        };
        sources.oidc(&input)
    });
    let issued = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(issued.expose_secret(), "issued");
    assert_eq!(seen_lines(&seen), ["POST /v1/tenant/oauth2/v2.0/token "]);
}

#[tokio::test]
async fn entra_sources() {
    let (server, _) = gateway("");
    let grants = grants_for(&server);
    let sources = test_sources(&server, &grants);
    let service = ClientSecretRecord {
        client_id: "service".to_owned(),
        tenant_id: "tenant".to_owned(),
        client_secret: SecretString::from("secret"),
        scope: DEFAULT_SCOPE.to_owned(),
    };
    let user = UsernamePasswordRecord {
        client_id: "user".to_owned(),
        tenant_id: None,
        username: "username".to_owned(),
        password: SecretString::from("password"),
        scope: DEFAULT_SCOPE.to_owned(),
    };
    let client = sources.client_secret(&service).unwrap();
    let password = sources.username_password(&user).unwrap();
    let refresh = sources.sdk_refresh(DEFAULT_SCOPE).unwrap();
    let fallback = sources.default_credential(DEFAULT_SCOPE).unwrap();
    assert!(!Arc::ptr_eq(&client, &password));
    assert!(!Arc::ptr_eq(&refresh, &fallback));
}

fn grants_for(server: &ServerState) -> Arc<Grants> {
    let http = Arc::new(AzureHttp {
        runtime: Handle::current(),
        client: server.shared.client.clone(),
    });
    Grants::new(server, http, Arc::new(ProductionClock)).unwrap()
}

fn test_sources(server: &Arc<ServerState>, grants: &Arc<Grants>) -> Sources {
    let identity = client_identity(None, true, &LiteLlmParams::default(), None);
    Sources {
        server: Arc::clone(server),
        grants: Arc::clone(grants),
        values: SecretSnapshot::default(),
        key: (identity, None, None),
    }
}
