#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_azure::azure_client_secret::{SecretResolver as _, SecretSnapshot};
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::credentials::source::CredentialSources as _;
use betterlite_azure::oidc_exchange::OidcExchangeInput;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_ocr::json::Object;
use betterlite_ocr::ocr_auth::{AwsSigningRequest, VertexTokenSource as _};
use betterlite_ocr::ocr_config::connection::{
    OcrConnection, OcrInputSource, OcrTransportConfig, ResolvedOcrCredentials,
};
use betterlite_ocr::ocr_config::{PreparedOcrRequest, Secrets};
use betterlite_ocr::ocr_document::OcrDocument;
use betterlite_ocr::ocr_error::OcrError;
use betterlite_ocr::ocr_provider::OcrConfigKind;
use betterlite_ocr::ocr_settings::OcrSettings;
use betterlite_vertex::token_cache::key::CredentialKey;
use betterlite_vertex::token_cache::record::{CacheRecord, CredentialSnapshot};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::azure::{Grant, Sources};
use super::{Vertex, client};
use crate::api::batch_create_route::tests::{seen_lines, upstream};
use crate::routes::tests::{state_for, state_in};
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;

fn state() -> Arc<ServerState> {
    let yaml = "model_list:\n  - model_name: scan\n    litellm_params: {model: mistral/mistral-ocr-latest, api_key: deployed, azure_ad_token: azure-token, aws_access_key_id: local-id, aws_secret_access_key: local-secret, aws_session_token: session}\nlitellm_settings: {vertex_project: project, vertex_location: europe-west4}\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    state_for(&config)
}

fn prepared(settings: OcrSettings) -> PreparedOcrRequest {
    PreparedOcrRequest {
        model: "scan".to_owned(),
        document: OcrDocument::DocumentUrl {
            document_url: "https://example.org/doc.pdf".to_owned(),
            extra: BTreeMap::new(),
        },
        connection: OcrConnection::new(
            ResolvedOcrCredentials::default(),
            OcrTransportConfig::default(),
            settings,
            Secrets::new(),
        ),
        caller_document: true,
        optional_params: Object::new(),
        input_sources: BTreeMap::new(),
        azure_ad_token_provider: None,
    }
}

#[tokio::test]
async fn client_uses_live_settings() {
    let app = state();
    app.shared
        .live_secrets
        .environment
        .lock()
        .await
        .insert("MISTRAL_API_KEY".to_owned(), "changed".to_owned());
    let ports = client(&app, Some(0), OcrConfigKind::Mistral).await.unwrap();
    assert_eq!(ports.settings.vertex_project.as_deref(), Some("project"));
    assert_eq!(
        ports.settings.vertex_location.as_deref(),
        Some("europe-west4")
    );
    assert_eq!(
        ports
            .secrets
            .secret("MISTRAL_API_KEY")
            .unwrap()
            .unwrap()
            .expose_secret(),
        "changed"
    );
    assert!(ports.secrets.secret("unrelated").unwrap().is_none());
}

#[tokio::test]
async fn selects_azure_deployment() {
    let app = state();
    let ports = client(&app, Some(0), OcrConfigKind::AzureAi).await.unwrap();
    let request = prepared(ports.settings);
    let auth = ports.azure.token(&request).await.unwrap().unwrap();
    assert_eq!(auth.value.expose_secret(), "azure-token");
    assert_eq!(auth.source, OcrInputSource::Deployment);
    let direct = client(&app, None, OcrConfigKind::AzureAi).await.unwrap();
    assert!(direct.azure.token(&request).await.unwrap().is_none());
}

#[tokio::test]
async fn azure_exchanges_an_assertion_from_the_live_environment() {
    let reply = r#"{"access_token":"issued","expires_in":3600}"#;
    let (base, seen, _tasks) = upstream(StatusCode::OK, reply).await;
    let environment = BTreeMap::from([("AZURE_AUTHORITY_HOST".to_owned(), base)]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list:\n  - model_name: scan\n    litellm_params: {model: azure/scan, client_id: client, tenant_id: tenant, azure_ad_token: oidc/env/ASSERTION}\n")
    .unwrap();
    let app = state_in(&config, environment);
    let ports = client(&app, Some(0), OcrConfigKind::AzureAi).await.unwrap();
    app.shared
        .live_secrets
        .environment
        .lock()
        .await
        .insert("ASSERTION".to_owned(), "identity".to_owned());
    let request = prepared(ports.settings);
    let token = ports.azure.token(&request).await.unwrap().unwrap();
    assert_eq!(token.value.expose_secret(), "issued");
    assert_eq!(seen_lines(&seen), ["POST /v1/tenant/oauth2/v2.0/token "]);
}

#[tokio::test]
async fn signs_textract_once() {
    let app = state();
    let ports = client(&app, Some(0), OcrConfigKind::AwsTextract)
        .await
        .unwrap();
    let headers = [(
        "Content-Type".to_owned(),
        "application/x-amz-json-1.1".to_owned(),
    )];
    let request = AwsSigningRequest {
        method: "POST",
        url: "https://textract.us-west-2.amazonaws.com/",
        headers: &headers,
        body: b"{}",
        service: "textract",
        region: "us-west-2",
        optional_params: &Object::new(),
        secrets: &Secrets::new(),
    };
    let signed = ports.aws.sign(&request).await.unwrap();
    assert_eq!(signed.len(), 3);
    let values: BTreeMap<_, _> = signed
        .iter()
        .map(|(key, value)| (key.to_ascii_lowercase(), value.as_str()))
        .collect();
    assert_eq!(values.get("x-amz-security-token"), Some(&"session"));
    let auth = values["authorization"];
    assert!(auth.contains("Credential=local-id/"));
    assert!(auth.contains("/us-west-2/textract/aws4_request"));
    assert!(values.contains_key("x-amz-date"));
}

#[tokio::test]
async fn vertex_cache_returns_project() {
    let app = state();
    let cache = vertex_credential_cache(&app);
    let key = CredentialKey::new(None, Some("project"));
    let credential = Arc::new(CredentialSnapshot {
        token: Some(SecretString::from("vertex-token")),
        state: None,
        expires_at: None,
        expired: Some(false),
        valid: Some(true),
        quota_project_id: None,
        project_id: Some("project".to_owned()),
    });
    cache.store_record(
        key,
        CacheRecord::Paired {
            credential,
            project: Some("project".to_owned()),
        },
    );
    let source = Vertex {
        cache,
        credentials: None,
    };
    let ports = client(&app, Some(0), OcrConfigKind::VertexAi)
        .await
        .unwrap();
    let token = source.token(&prepared(ports.settings)).await.unwrap();
    assert_eq!(token.project.as_deref(), Some("project"));
    assert_eq!(token.token.expose_secret(), "vertex-token");
}

#[rstest]
#[case::configured(Some(0))]
#[case::direct(None)]
#[tokio::test]
async fn vertex_load_failure(#[case] deployment: Option<usize>) {
    let mut app = state();
    let invalid = ConfiguredCredentials::from_text("missing.json".to_owned()).unwrap();
    Arc::get_mut(&mut app)
        .unwrap()
        .config
        .sections
        .vertex_credential_sources
        .credentials = Some(invalid);
    let ports = client(&app, deployment, OcrConfigKind::VertexAi)
        .await
        .unwrap();
    assert!(matches!(
        ports.vertex.token(&prepared(ports.settings)).await,
        Err(OcrError::Auth(_))
    ));
}

#[tokio::test]
async fn azure_secret_and_exchange() {
    let server = state();
    let mut environment = server.shared.live_secrets.environment.lock().await.clone();
    environment.insert("TOKEN".to_owned(), "assertion".to_owned());
    let sources = Sources {
        values: SecretSnapshot::default(),
        server,
        environment,
    };
    assert_eq!(
        sources
            .get_secret_str("TOKEN")
            .await
            .unwrap()
            .expose_secret(),
        "assertion"
    );
    assert!(sources.get_secret_str("ABSENT").await.is_none());
    let missing = OidcExchangeInput {
        azure_ad_token: SecretString::from("ABSENT"),
        azure_client_id: Some("client".to_owned()),
        azure_tenant_id: Some("tenant".to_owned()),
        scope: None,
    };
    assert_eq!(
        sources.oidc(&missing).unwrap_err().class,
        "AzureOpenAIError"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn azure_providers_use_sdk() {
    // An unsupported developer credential stops the production SDK before any network call.
    let server = state();
    let mut environment = server.shared.live_secrets.environment.lock().await.clone();
    environment.insert("AZURE_TOKEN_CREDENTIALS".to_owned(), "dev".to_owned());
    let sources = Sources {
        values: SecretSnapshot::default(),
        server,
        environment,
    };
    let secret = ClientSecretRecord {
        client_id: "client".to_owned(),
        tenant_id: "tenant".to_owned(),
        scope: "scope".to_owned(),
        client_secret: SecretString::from("unused"),
    };
    let password = UsernamePasswordRecord {
        client_id: "client".to_owned(),
        tenant_id: None,
        scope: "scope".to_owned(),
        username: "user".to_owned(),
        password: SecretString::from("unused"),
    };
    let service = sources.client_secret(&secret).unwrap();
    let user = sources.username_password(&password).unwrap();
    let refresh = sources.sdk_refresh("scope").unwrap();
    let default = sources.default_credential("scope").unwrap();
    assert_eq!(
        service.token().unwrap_err().class,
        "ClientAuthenticationError"
    );
    assert_eq!(user.token().unwrap_err().class, "ClientAuthenticationError");
    assert_eq!(
        refresh.token().unwrap_err().class,
        "ClientAuthenticationError"
    );
    assert_eq!(
        default.token().unwrap_err().class,
        "ClientAuthenticationError"
    );
}

#[tokio::test]
async fn azure_grants_are_isolated() {
    let server = state();
    let environment = server.shared.live_secrets.environment.lock().await.clone();
    let sources = Sources {
        values: SecretSnapshot::default(),
        server,
        environment,
    };
    let service = sources.provider(Grant::Client(&ClientSecretRecord {
        client_id: "service".to_owned(),
        tenant_id: "tenant".to_owned(),
        scope: "service-scope".to_owned(),
        client_secret: SecretString::from("service-secret"),
    }));
    let user = sources.provider(Grant::User(&UsernamePasswordRecord {
        client_id: "personal".to_owned(),
        tenant_id: None,
        scope: "user-scope".to_owned(),
        username: "user".to_owned(),
        password: SecretString::from("password"),
    }));
    assert_eq!(service.scope, "service-scope");
    let client = service.tokens.environment;
    assert_eq!(client["AZURE_CREDENTIAL"], "ClientSecretCredential");
    assert_eq!(client["AZURE_CLIENT_ID"], "service");
    assert_eq!(client["AZURE_CLIENT_SECRET"], "service-secret");
    assert_eq!(client["AZURE_TENANT_ID"], "tenant");
    assert!(!client.contains_key("AZURE_PASSWORD"));
    assert_eq!(user.scope, "user-scope");
    let account = user.tokens.environment;
    assert_eq!(account["AZURE_CREDENTIAL"], "UsernamePasswordCredential");
    assert_eq!(account["AZURE_CLIENT_ID"], "personal");
    assert_eq!(account["AZURE_USERNAME"], "user");
    assert_eq!(account["AZURE_PASSWORD"], "password");
    assert!(!account.contains_key("AZURE_CLIENT_SECRET"));
}

#[tokio::test]
async fn azure_refresh_preserves_chain() {
    let server = state();
    let mut environment = server.shared.live_secrets.environment.lock().await.clone();
    environment.insert(
        "AZURE_CREDENTIAL".to_owned(),
        "ManagedIdentityCredential".to_owned(),
    );
    let sources = Sources {
        values: SecretSnapshot::default(),
        server,
        environment,
    };
    let fallback = sources.provider(Grant::Default("fallback"));
    let refresh = sources.provider(Grant::Refresh("refresh"));
    assert_eq!(fallback.scope, "fallback");
    assert_eq!(refresh.scope, "refresh");
    assert_eq!(
        fallback.tokens.environment["AZURE_CREDENTIAL"],
        "DefaultAzureCredential"
    );
    assert_eq!(refresh.tokens.environment, sources.environment);
}
