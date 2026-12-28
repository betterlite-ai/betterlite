#![cfg(test)]

use super::super::tests::delete_state;
use super::AzureHttp;
use betterlite_azure::azure_client_secret::transport::{HttpReply, HttpRequest, Transport};
use betterlite_azure::azure_username_password::transport as password;
use betterlite_azure::oidc_exchange::transport as oidc;
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use tokio::runtime::Handle;

use betterlite_azure::azure_client_secret::SecretResolver as _;
use betterlite_config::loader::ConfigLoader;
use tokio::task::JoinSet;

use super::Sources;
use crate::routes::tests::state_in;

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
#[case::password("azure_password", "password-secret", "issued")]
#[case::service("client_secret", "client-secret", "issued")]
#[case::oidc("azure_ad_token", "oidc/fixture", "exchanged")]
#[case::refresh("azure_scope", DEFAULT_SCOPE, "refreshed")]
#[tokio::test]
async fn azure_grants(#[case] field: &str, #[case] value: &str, #[case] bearer: &str) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let (server, _) = gateway("litellm_settings: {enable_azure_ad_token_refresh: true}");
    let mut trusted = TrustedCredentials {
        values: [
            ("tenant_id", "tenant"),
            ("client_id", "client"),
            (field, value),
        ]
        .into_iter()
        .map(|(key, text)| (key.to_owned(), SecretString::from(text)))
        .collect(),
    };
    if field == "azure_password" {
        trusted.values.insert(
            "azure_username".to_owned(),
            SecretString::from("user@example.com"),
        );
    }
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
    let state = delete_state(Arc::clone(&server));
    let sources = Sources {
        state: &state,
        http: Arc::new(Authority),
    };
    let selected: &dyn CredentialSources = if bearer == "issued" {
        &sources
    } else {
        &TestSources
    };
    let opened = open(&server, call, authentication(&params), selected).unwrap();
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
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || {
        let http = Arc::new(AzureHttp {
            runtime: Handle::current(),
            client: server.shared.client.clone(),
        });
        let state = delete_state(server);
        let sources = Sources {
            state: &state,
            http,
        };
        let token = sources.get_secret_str("ASSERTION").unwrap();
        assert_eq!(token.expose_secret(), "identity");
        assert!(sources.get_secret_str("ABSENT").is_none());
        let input = OidcExchangeInput {
            azure_ad_token: SecretString::from("ASSERTION"),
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
    let state = delete_state(server);
    let sources = Sources {
        state: &state,
        http: Arc::new(Authority),
    };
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

struct Authority;

impl Authority {
    fn respond(url: &str, form: &[(String, String)], tenant: &str) -> HttpReply {
        let body = if url.ends_with("/openid-configuration") {
            let root = format!("https://login.microsoftonline.com/{tenant}");
            format!(
                r#"{{"issuer":"{root}/v2.0","authorization_endpoint":"{root}/oauth2/v2.0/authorize","token_endpoint":"{root}/oauth2/v2.0/token"}}"#
            )
        } else if url.contains("/common/userrealm/") {
            "{}".to_owned()
        } else {
            assert!(url.ends_with("/oauth2/v2.0/token"), "{url}");
            let fields = form.iter().cloned().collect::<BTreeMap<_, _>>();
            assert_eq!(fields.get("client_id").unwrap(), "client");
            if tenant == "organizations" {
                assert_eq!(fields.get("grant_type").unwrap(), "password");
                assert_eq!(fields.get("username").unwrap(), "user@example.com");
                assert_eq!(fields.get("password").unwrap(), "password-secret");
            } else {
                assert_eq!(fields.get("grant_type").unwrap(), "client_credentials");
                assert_eq!(fields.get("client_secret").unwrap(), "client-secret");
            }
            r#"{"access_token":"issued","expires_in":3600,"token_type":"Bearer","id_token_claims":{"aud":"client","iss":"https://login.microsoftonline.com/tenant/v2.0","sub":"subject","tid":"tenant","preferred_username":"user@example.com"},"client_info":"eyJ1aWQiOiJ1aWQiLCJ1dGlkIjoidXRpZCJ9"}"#.to_owned()
        };
        HttpReply {
            status: 200,
            body: SecretString::from(body),
        }
    }
}

impl Transport for Authority {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        Ok(Self::respond(&request.url, &request.form, "tenant"))
    }
}
impl password::Transport for Authority {
    fn send(&self, request: &password::HttpRequest) -> io::Result<HttpReply> {
        Ok(Self::respond(&request.url, &request.form, "organizations"))
    }
}
impl oidc::Transport for Authority {
    fn post_form(
        &self,
        _url: &str,
        _form: &[(String, SecretString)],
    ) -> io::Result<oidc::HttpReply> {
        panic!("no OIDC assertion configured")
    }
}
