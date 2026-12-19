#![cfg(test)]

use super::{DebugFlow as _, LoginProvider};
use crate::admin_setup::ProxyAvailability;
use crate::microsoft_group_sync::error::GraphSyncError;
use crate::microsoft_group_sync::teams::SsoTeamService;
use crate::sso_login_entry::state::{GoogleLogin, SamlLogin, SharedEntropy, SsoLoginEntryState};
use crate::sso_login_entry::verifier::{VerifierStore, VerifierStoreError, VerifierStores};
use crate::sso_pkce::verifier_cache::{CacheRead, PkceCacheKind, VerifierCache};
use crate::sso_status_debug::backend::Backend;
use crate::sso_status_debug::projection::render;
use crate::team_request_contracts::create::NewTeamRequest;
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::Request;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::saml_provider::error::SamlProviderError;
use betterlite_auth::saml_provider::provider::{LoginRedirect, ProviderUrls};
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::generic_sso_callback::GenericSsoCallbackSettings;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::microsoft_group_sync::load_graph_settings;
use betterlite_config::microsoft_login::load_microsoft_settings;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::settings::{Section, SettingsStore};
use betterlite_config::sso_claims::load_claim_attributes;
use betterlite_config::sso_login_entry::{LoginEntrySettings, load_login_entry_settings};
use betterlite_config::types::ProxyTrust;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_server_base::custom_url::CustomUrls;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

struct Ports;
#[async_trait]
impl SamlLogin for Ports {
    async fn login(&self, _: &ProviderUrls, _: &str) -> Result<LoginRedirect, SamlProviderError> {
        panic!("debug must not log in through SAML")
    }
}
#[async_trait]
impl SsoSettingsRows for Ports {
    async fn stored_sso_settings(&self) -> Result<Option<String>, TableError> {
        Ok(None)
    }
}
#[async_trait]
impl VerifierStore for Ports {
    async fn store(&self, _: &str, _: &SecretString) -> Result<(), VerifierStoreError> {
        panic!("PKCE was not enabled")
    }
}
#[async_trait]
impl VerifierCache for Ports {
    fn kind(&self) -> PkceCacheKind {
        PkceCacheKind::UserCache
    }
    async fn read(&self, _: &str) -> CacheRead {
        panic!("PKCE was not enabled")
    }
    async fn delete(&self, _: &str) {
        panic!("PKCE was not enabled")
    }
}
#[async_trait]
impl SsoTeamService for Ports {
    fn has_database(&self) -> bool {
        false
    }
    async fn team_exists(&self, _: &str) -> Result<bool, GraphSyncError> {
        panic!("no assigned teams")
    }
    async fn create_team(
        &self,
        _: &NewTeamRequest,
        _: &UserAPIKeyAuth,
    ) -> Result<(), GraphSyncError> {
        panic!("no assigned teams")
    }
}

fn backend(env: &BTreeMap<String, String>, endpoint: &str) -> Backend<Ports, Ports, Ports> {
    let config = ConfigLoader {
        lookup: env.clone(),
    }
    .load("general_settings: {ui_access_mode: {sso_group_jwt_field: groups}}")
    .unwrap();
    let settings =
        load_login_entry_settings(&config, &SettingsStore::from(Section::GeneralSettings), env)
            .unwrap();
    let login = login(settings, endpoint);
    Backend {
        login,
        rows: Ports,
        redis: None,
        user: Ports,
        callback_settings: GenericSsoCallbackSettings::default(),
        attributes: load_claim_attributes(env),
        jwt: JwtHandler::default(),
        groups: config.sections.sso_callback_input.clone(),
        microsoft: load_microsoft_settings(env),
        graph: load_graph_settings("{}", env).unwrap(),
        teams: Arc::new(Ports),
    }
}

fn login(settings: LoginEntrySettings, endpoint: &str) -> SsoLoginEntryState {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    SsoLoginEntryState {
        settings: Arc::new(settings),
        availability: ProxyAvailability {
            has_master_key: false,
            has_database: false,
        },
        saml: Arc::new(Ports),
        custom_urls: CustomUrls {
            proxy_base_url: None,
        },
        trusted_network: TrustedNetworkSettings::default(),
        transport: Arc::new(ProxiedClient::outbound(&Arc::new(policy)).unwrap()),
        verifiers: VerifierStores {
            redis: None,
            user: Arc::new(Ports),
        },
        entropy: SharedEntropy::default(),
        google: GoogleLogin {
            discovery_url: Some(endpoint.to_owned()),
            allow_insecure_http: true,
        },
    }
}

#[rstest]
#[case::google(LoginProvider::Google, "GOOGLE")]
#[case::microsoft(LoginProvider::Microsoft, "MICROSOFT")]
#[case::generic(LoginProvider::Generic, "GENERIC")]
#[tokio::test]
async fn real_authorization(#[case] provider: LoginProvider, #[case] prefix: &str) {
    let mut env: BTreeMap<String, String> =
        serde_json::from_str(include_str!("../fixtures/authorization.json")).unwrap();
    env.insert(format!("{prefix}_CLIENT_ID"), "client".to_owned());
    env.insert(format!("{prefix}_CLIENT_SECRET"), "secret".to_owned());
    let fixture = serve(reply("200 OK", &[("content-type", "application/json")], r#"{"authorization_endpoint":"https://idp.test/authorize","token_endpoint":"https://idp.test/token","userinfo_endpoint":"https://idp.test/userinfo"}"#), Duration::ZERO).unwrap();
    let service = backend(&env, &format!("http://{}", fixture.address));
    let request = Request::builder()
        .uri("https://proxy.test/sso/debug/login")
        .body(Body::empty())
        .unwrap();
    let result = service
        .authorize(request, provider, "https://proxy.test/sso/debug/callback")
        .await;
    assert_eq!(result.status().as_u16(), 303);
    assert!(
        result.headers()["location"]
            .to_str()
            .unwrap()
            .contains("redirect_uri=https%3A%2F%2Fproxy.test%2Fsso%2Fdebug%2Fcallback")
    );
    assert!(
        result.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .starts_with("sso_state=")
    );
    let _finished = fixture.finish();
}

fn server(document: &str) -> Serving {
    serve(
        reply("200 OK", &[("content-type", "application/json")], document),
        Duration::ZERO,
    )
    .unwrap()
}

#[rstest]
#[case::google(LoginProvider::Google, "GOOGLE")]
#[case::microsoft(LoginProvider::Microsoft, "MICROSOFT")]
#[case::generic(LoginProvider::Generic, "GENERIC")]
#[tokio::test]
async fn real_provider_callbacks(#[case] provider: LoginProvider, #[case] prefix: &str) {
    let token = server(
        r#"{"access_token":"eyJhbGciOiJub25lIn0.eyJncm91cHMiOlsiZyJdLCJyZWZyZXNoX3Rva2VuIjoic2VjcmV0LXJlZnJlc2gifQ.","id_token":"secret-id"}"#,
    );
    let info = server(
        r#"{"preferred_username":"user","email":"user@example.test","sub":"subject","custom":"raw-only","id_token":"secret-id"}"#,
    );
    let graph = server(r#"{"value":[]}"#);
    let discovery = server(&format!(
        r#"{{"authorization_endpoint":"https://idp.test/authorize","token_endpoint":"http://{}","userinfo_endpoint":"http://{}"}}"#,
        token.address, info.address
    ));
    let env = callback_env(
        prefix,
        &format!("http://{}", token.address),
        &format!("http://{}", info.address),
        &format!("http://{}", graph.address),
    );
    let service = backend(&env, &format!("http://{}", discovery.address));
    let request = Request::builder()
        .uri("https://proxy.test/sso/debug/callback?code=code&state=state")
        .header("cookie", "sso_state=old; sso_state=state")
        .body(Body::empty())
        .unwrap();
    let claims = service
        .callback(request, provider, "https://proxy.test/sso/debug/callback")
        .await
        .unwrap()
        .unwrap();
    assert_provider_claims(claims, provider);
    token.finish().unwrap();
    info.finish().unwrap();
    let _graph_finished = graph.finish();
    let _discovery_finished = discovery.finish();
}

fn callback_env(prefix: &str, token: &str, info: &str, graph: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (format!("{prefix}_CLIENT_ID"), "client".to_owned()),
        (format!("{prefix}_CLIENT_SECRET"), "secret".to_owned()),
        (
            format!("{prefix}_AUTHORIZATION_ENDPOINT"),
            "https://idp.test/authorize".to_owned(),
        ),
        (format!("{prefix}_TOKEN_ENDPOINT"), token.to_owned()),
        (format!("{prefix}_USERINFO_ENDPOINT"), info.to_owned()),
        ("MICROSOFT_TENANT".to_owned(), "tenant".to_owned()),
        ("MICROSOFT_GRAPH_ENDPOINT".to_owned(), graph.to_owned()),
    ])
}

#[tokio::test]
async fn regular_callback_is_preserved() {
    use crate::sso_login_entry::oauth::login as oauth_login;
    let env = BTreeMap::from([
        ("MICROSOFT_CLIENT_ID".to_owned(), "id".to_owned()),
        ("MICROSOFT_CLIENT_SECRET".to_owned(), "secret".to_owned()),
    ]);
    let service = backend(&env, "unused");
    let request = Request::builder()
        .uri("https://proxy.test/sso/key/generate")
        .body(Body::empty())
        .unwrap();
    let response = oauth_login(&service.login, request, LoginProvider::Microsoft, None).await;
    assert_eq!(response.status().as_u16(), 303);
    assert!(
        response.headers()["location"]
            .to_str()
            .unwrap()
            .contains("redirect_uri=https%3A%2F%2Fproxy.test%2Fsso%2Fcallback")
    );
}

fn assert_provider_claims(claims: super::Claims, provider: LoginProvider) {
    let html = render(claims).unwrap();
    assert!(html.contains("user@example.test"));
    assert!(html.contains("raw-only"));
    assert!(!html.contains("secret-id"));
    assert!(!html.contains("secret-refresh"));
    if matches!(provider, LoginProvider::Generic) {
        assert!(html.contains("['g']"));
    }
}
