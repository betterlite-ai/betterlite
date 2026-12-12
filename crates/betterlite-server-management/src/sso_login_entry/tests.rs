#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderName, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use betterlite_auth::saml_provider::error::{SamlProviderError, UNAVAILABLE_DETAIL};
use betterlite_auth::saml_provider::provider::{LoginRedirect, ProviderUrls};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::google_sso::GoogleSsoSettings;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::saml_provider::SamlProviderSettings;
use betterlite_config::sections::login_form;
use betterlite_config::sections::login_return;
use betterlite_config::sections::microsoft_sso;
use betterlite_config::sso_identity_bridge::SsoIdentityBridgeSettings;
use betterlite_config::sso_login_entry::LoginEntrySettings;
use betterlite_config::sso_mappings::SsoMappingSources;
use betterlite_config::sso_pkce::PkceSettings;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use sha2::{Digest as _, Sha256};
use tower::ServiceExt as _;

use super::LOGIN_PATH;
use super::cookie::{
    OAUTH_STATE_COOKIE, OAUTH_STATE_MAX_AGE_SECONDS, SSO_STATE_COOKIE, state_cookie,
};
use super::query::decode_sso_login_query;
use super::routes;
use super::state::{GoogleLogin, SamlLogin, SharedEntropy, SsoLoginEntryState};
use super::verifier::{VerifierPayload, VerifierStore, VerifierStoreError, VerifierStores};
use crate::admin_setup::ProxyAvailability;
use crate::cli_login_flow::cache::{Local, Stores};
use crate::cli_login_flow::{Login, decode_cli_flow};
use crate::sso_pkce::VerifierEntropy;
use crate::sso_return_targets::cookie::quoted_cookie_value;
use betterlite_config::cli_login_flow::Settings;
use betterlite_server_base::custom_url::CustomUrls;

const CALLBACK_ENCODED: &str = "https%3A%2F%2Fproxy.test%2Fsso%2Fcallback";
const GENERIC_AUTHORIZATION: &str = "https://idp.test/authorize";
const SAML_CALLBACK: &str = "https://proxy.test/sso/saml/callback";
const SAML_METADATA: &str = "https://proxy.test/sso/saml/metadata";
const SSO_STATE_ONE: &str = "sso_state=state-one; HttpOnly; Path=/; SameSite=lax";
const INTERNAL_ERROR_BODY: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;
const DISCOVERY_DOCUMENT: &str = concat!(
    r#"{"authorization_endpoint":"https://accounts.example/authorize","#,
    r#""token_endpoint":"https://accounts.example/token","#,
    r#""userinfo_endpoint":"https://accounts.example/userinfo"}"#
);
const BROKEN_DISCOVERY_DOCUMENT: &str = concat!(
    r#"{"authorization_endpoint":"not-a-url","#,
    r#""token_endpoint":"https://accounts.example/token","#,
    r#""userinfo_endpoint":"https://accounts.example/userinfo"}"#
);

#[derive(Default)]
struct RecordingStore {
    writes: Mutex<Vec<(String, String)>>,
    fails: AtomicBool,
}

impl RecordingStore {
    fn failing() -> Self {
        let store = Self::default();
        store.fails.store(true, Ordering::Relaxed);
        store
    }

    fn writes(&self) -> Vec<(String, String)> {
        self.writes.lock().unwrap().clone()
    }
}

#[async_trait]
impl VerifierStore for RecordingStore {
    async fn store(&self, key: &str, verifier: &SecretString) -> Result<(), VerifierStoreError> {
        if self.fails.load(Ordering::Relaxed) {
            return Err(VerifierStoreError::Write);
        }
        let entry = (key.to_owned(), verifier.expose_secret().to_owned());
        self.writes.lock().unwrap().push(entry);
        Ok(())
    }
}

struct SequenceEntropy;

impl VerifierEntropy for SequenceEntropy {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), getrandom::Error> {
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::try_from(index).unwrap_or_default();
        }
        Ok(())
    }
}

struct BrokenEntropy;

impl VerifierEntropy for BrokenEntropy {
    fn fill(&self, _bytes: &mut [u8]) -> Result<(), getrandom::Error> {
        Err(getrandom::Error::UNSUPPORTED)
    }
}

fn sequence_bytes(length: usize) -> Vec<u8> {
    (0..length)
        .map(|index| u8::try_from(index).unwrap_or_default())
        .collect()
}

enum SamlReply {
    Redirect,
    Unavailable,
}

struct SamlCall {
    metadata_url: String,
    acs_url: String,
    relay_state: String,
}

struct FakeSaml {
    reply: SamlReply,
    calls: Mutex<Vec<SamlCall>>,
}

impl FakeSaml {
    fn answering(reply: SamlReply) -> Self {
        Self {
            reply,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, String, String)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|call| {
                (
                    call.metadata_url.clone(),
                    call.acs_url.clone(),
                    call.relay_state.clone(),
                )
            })
            .collect()
    }
}

#[async_trait]
impl SamlLogin for FakeSaml {
    async fn login(
        &self,
        urls: &ProviderUrls,
        relay_state: &str,
    ) -> Result<LoginRedirect, SamlProviderError> {
        let call = SamlCall {
            metadata_url: urls.metadata_url.clone(),
            acs_url: urls.acs_url.clone(),
            relay_state: relay_state.to_owned(),
        };
        self.calls.lock().unwrap().push(call);
        match self.reply {
            SamlReply::Redirect => Ok(LoginRedirect {
                location: "https://idp.example/sso/redirect?SAMLRequest=abc".to_owned(),
                request_id: "request-1".to_owned(),
            }),
            SamlReply::Unavailable => Err(SamlProviderError::Unavailable),
        }
    }
}

struct Built {
    state: SsoLoginEntryState,
    user: Arc<RecordingStore>,
    saml: Arc<FakeSaml>,
}

fn build(settings: LoginEntrySettings) -> Built {
    let user = Arc::new(RecordingStore::default());
    let saml = Arc::new(FakeSaml::answering(SamlReply::Redirect));
    let user_port: Arc<dyn VerifierStore> = Arc::<RecordingStore>::clone(&user);
    let saml_port: Arc<dyn SamlLogin> = Arc::<FakeSaml>::clone(&saml);
    Built {
        state: SsoLoginEntryState {
            settings: Arc::new(settings),
            availability: ProxyAvailability {
                has_master_key: true,
                has_database: true,
            },
            saml: saml_port,
            custom_urls: CustomUrls {
                proxy_base_url: Some("https://proxy.test".to_owned()),
            },
            trusted_network: TrustedNetworkSettings::default(),
            transport: Arc::new(transport()),
            verifiers: VerifierStores {
                redis: None,
                user: user_port,
            },
            entropy: SharedEntropy(Arc::new(SequenceEntropy)),
            google: GoogleLogin::default(),
        },
        user,
        saml,
    }
}

fn transport() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

fn google_settings(secret: Option<&str>) -> LoginEntrySettings {
    let mut settings = LoginEntrySettings::default();
    settings.providers.google_client_id = Some("google-id".to_owned());
    settings.google.client_secret = secret.map(SecretString::from);
    settings
}

fn microsoft_settings(secret: Option<&str>) -> LoginEntrySettings {
    let mut settings = LoginEntrySettings::default();
    settings.providers.microsoft_client_id = Some("microsoft-id".to_owned());
    settings.microsoft.client_secret = secret.map(SecretString::from);
    settings
}

fn generic_settings() -> LoginEntrySettings {
    let mut settings = LoginEntrySettings::default();
    settings.providers.generic_client_id = Some("generic-id".to_owned());
    settings.mappings = SsoMappingSources {
        client_secret: Some(SecretString::from("generic-secret")),
        scope: None,
        authorization_endpoint: Some(GENERIC_AUTHORIZATION.to_owned()),
        token_endpoint: Some("https://idp.test/token".to_owned()),
        userinfo_endpoint: Some("https://idp.test/userinfo".to_owned()),
        include_client_id: false,
        role_mappings_roles: None,
        role_mappings_group_claim: None,
        role_mappings_default_role: None,
        sso_headers: None,
    };
    settings.pkce = PkceSettings {
        use_pkce: false,
        strict_cache_miss: false,
        generic_client_state: Some("state-one".to_owned()),
    };
    settings
}

fn saml_settings() -> LoginEntrySettings {
    let mut settings = LoginEntrySettings::default();
    settings.saml.idp_metadata_url = Some("https://idp.example/metadata".to_owned());
    settings
}

fn discovery_fixture() -> Serving {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        DISCOVERY_DOCUMENT,
    );
    serve(answer, Duration::ZERO).unwrap()
}

async fn get(state: SsoLoginEntryState, uri: &str) -> Response {
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let cli = cli_login(&state);
    routes(state, cli).oneshot(request).await.unwrap()
}

fn cli_login(state: &SsoLoginEntryState) -> Login {
    let local = Local::new(Arc::new(|| 1.0_f64)).unwrap();
    Login {
        stores: Stores {
            local: Some(Arc::new(local)),
            redis: None,
        },
        settings: Settings::default(),
        urls: state.custom_urls.clone(),
        entropy: state.entropy.clone(),
    }
}

fn cookies(response: &Response) -> Vec<String> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.to_str().unwrap().to_owned())
        .collect()
}

fn header_value(response: &Response, name: HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .map(|value| value.to_str().unwrap().to_owned())
}

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn disables_the_ui_before_the_missing_env_page_and_the_cli_answer() {
    let mut settings = google_settings(Some("google-secret"));
    settings.disable_admin_ui = true;
    let mut built = build(settings);
    built.state.availability = ProxyAvailability {
        has_master_key: false,
        has_database: false,
    };
    let response = get(built.state, &format!("{LOGIN_PATH}?source=litellm-cli")).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(cookies(&response).is_empty());
    assert!(body_text(response).await.contains("Admin UI is Disabled"));
}

#[tokio::test]
async fn shows_the_missing_env_page_before_the_cli_answer() {
    let mut built = build(LoginEntrySettings::default());
    built.state.availability = ProxyAvailability {
        has_master_key: false,
        has_database: true,
    };
    let response = get(built.state, &format!("{LOGIN_PATH}?source=litellm-cli")).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(body_text(response).await.contains("LITELLM_MASTER_KEY"));
}

#[tokio::test]
async fn checks_cli_before_google() {
    let built = build(google_settings(Some("google-secret")));
    let uri = format!("{LOGIN_PATH}?source=litellm-cli&key=login-1");
    let response = get(built.state, &uri).await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":"Invalid CLI login session id"}"#
    );
}

#[tokio::test]
async fn answers_a_configured_custom_sign_in_handler_with_the_generic_500() {
    let settings = LoginEntrySettings {
        disable_admin_ui: false,
        custom_ui_sso_sign_in_handler: true,
        providers: SsoIdentityBridgeSettings::default(),
        google: GoogleSsoSettings::default(),
        microsoft: microsoft_sso::Settings::default(),
        mappings: SsoMappingSources::default(),
        saml: SamlProviderSettings::default(),
        pkce: PkceSettings::default(),
        login_form: login_form::Settings::default(),
        login_return: login_return::Settings::default(),
    };
    let response = get(build(settings).state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body_text(response).await, INTERNAL_ERROR_BODY);
}

#[tokio::test]
async fn falls_back_to_the_password_form_with_the_return_cookie() {
    let uri = format!("{LOGIN_PATH}?return_to=/dashboard");
    let response = get(build(LoginEntrySettings::default()).state, &uri).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_value(&response, header::CONTENT_TYPE).as_deref(),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        cookies(&response),
        vec![
            r#"litellm_cp_return_to="/dashboard"; HttpOnly; Max-Age=600; Path=/; SameSite=lax"#
                .to_owned()
        ]
    );
    assert!(body_text(response).await.contains(r#"action="/login""#));
}

#[tokio::test]
async fn keeps_the_password_form_when_the_return_target_is_another_origin() {
    let mut settings = LoginEntrySettings::default();
    settings.login_return.control_plane_url = Some("https://control.example".to_owned());
    let uri = format!("{LOGIN_PATH}?return_to=https://elsewhere.example/dashboard");
    let response = get(build(settings).state, &uri).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(cookies(&response).is_empty());
    assert!(body_text(response).await.contains(r#"action="/login""#));
}

#[tokio::test]
async fn answers_a_malformed_return_target_with_a_400_detail() {
    let mut settings = LoginEntrySettings::default();
    settings.login_return.control_plane_url = Some("https://control.example".to_owned());
    let uri = format!("{LOGIN_PATH}?return_to=https://control.example:notaport/dashboard");
    let response = get(build(settings).state, &uri).await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(cookies(&response).is_empty());
    assert!(
        body_text(response)
            .await
            .contains("return_to is not a valid URL")
    );
}

#[tokio::test]
async fn serves_the_google_branch_without_a_user_count_gate_and_its_missing_secret() {
    let response = get(build(google_settings(None)).state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_text(response).await,
        concat!(
            r#"{"error":{"message":"GOOGLE_CLIENT_SECRET not set. Set it in .env file","#,
            r#""type":"auth_error","param":"GOOGLE_CLIENT_SECRET","code":"500"}}"#
        )
    );
}

#[tokio::test]
async fn answers_a_microsoft_login_without_a_secret_with_its_auth_error() {
    let response = get(build(microsoft_settings(None)).state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_text(response).await,
        concat!(
            r#"{"error":{"message":"MICROSOFT_CLIENT_SECRET not set. Set it in .env file","#,
            r#""type":"auth_error","param":"MICROSOFT_CLIENT_SECRET","code":"500"}}"#
        )
    );
}

#[tokio::test]
async fn redirects_to_google_with_a_bound_state_cookie() {
    let fixture = discovery_fixture();
    let mut built = build(google_settings(Some("google-secret")));
    built.state.google = GoogleLogin {
        discovery_url: Some(format!("http://{}/discovery", fixture.address)),
        allow_insecure_http: true,
    };
    let uri = format!("{LOGIN_PATH}?existing_key=stale&return_to=/dashboard");
    let response = get(built.state, &uri).await;
    let state = URL_SAFE.encode(sequence_bytes(48));

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        header_value(&response, header::LOCATION).unwrap(),
        format!(
            "https://accounts.example/authorize?response_type=code&client_id=google-id&redirect_uri={CALLBACK_ENCODED}&scope=openid+email+profile&state={state}"
        )
    );
    assert_eq!(
        cookies(&response),
        vec![
            format!("sso_state={state}; HttpOnly; Path=/; SameSite=lax"),
            r#"litellm_cp_return_to="/dashboard"; HttpOnly; Max-Age=600; Path=/; SameSite=lax"#
                .to_owned(),
        ]
    );
    assert_eq!(fixture.finish().unwrap().line, "GET /discovery HTTP/1.1");
}

#[tokio::test]
async fn answers_a_failed_google_discovery_with_the_provider_unavailable_error() {
    let fixture = serve(reply("404 Not Found", &[], ""), Duration::ZERO).unwrap();
    let mut built = build(google_settings(Some("google-secret")));
    built.state.google = GoogleLogin {
        discovery_url: Some(format!("http://{}/discovery", fixture.address)),
        allow_insecure_http: true,
    };
    let response = get(built.state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(cookies(&response).is_empty());
    let body = body_text(response).await;
    assert!(body.contains(r#""type":"auth_provider_unavailable""#));
    assert_eq!(fixture.finish().unwrap().line, "GET /discovery HTTP/1.1");
}

#[tokio::test]
async fn answers_a_google_authorization_endpoint_that_is_not_a_url_with_the_provider_unavailable_error()
 {
    let fixture = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            BROKEN_DISCOVERY_DOCUMENT,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let mut built = build(google_settings(Some("google-secret")));
    built.state.google = GoogleLogin {
        discovery_url: Some(format!("http://{}/discovery", fixture.address)),
        allow_insecure_http: true,
    };
    let response = get(built.state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(cookies(&response).is_empty());
    let body = body_text(response).await;
    assert!(body.contains("is not a URL"));
    assert!(body.contains(r#""type":"auth_provider_unavailable""#));
    assert_eq!(fixture.finish().unwrap().line, "GET /discovery HTTP/1.1");
}

#[tokio::test]
async fn answers_a_microsoft_authorization_endpoint_that_is_not_a_url_with_the_provider_unavailable_error()
 {
    let mut settings = microsoft_settings(Some("microsoft-secret"));
    settings.microsoft.authorization_endpoint = Some("not-a-url".to_owned());
    let response = get(build(settings).state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(cookies(&response).is_empty());
    let body = body_text(response).await;
    assert!(body.contains("is not a URL"));
    assert!(body.contains(r#""type":"auth_provider_unavailable""#));
}

#[tokio::test]
async fn redirects_to_microsoft_with_the_common_tenant() {
    let response = get(
        build(microsoft_settings(Some("microsoft-secret"))).state,
        LOGIN_PATH,
    )
    .await;
    let state = URL_SAFE.encode(sequence_bytes(48));

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        header_value(&response, header::LOCATION).unwrap(),
        format!(
            "https://login.microsoftonline.com/common/oauth2/v2.0/authorize?response_type=code&client_id=microsoft-id&redirect_uri={CALLBACK_ENCODED}&scope=openid+User.Read+email&state={state}"
        )
    );
    assert_eq!(
        cookies(&response),
        vec![format!("sso_state={state}; HttpOnly; Path=/; SameSite=lax")]
    );
}

#[tokio::test]
async fn answers_a_broken_entropy_on_microsoft_with_the_generic_500() {
    let mut built = build(microsoft_settings(Some("microsoft-secret")));
    built.state.entropy = SharedEntropy(Arc::new(BrokenEntropy));
    let response = get(built.state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(cookies(&response).is_empty());
    assert_eq!(body_text(response).await, INTERNAL_ERROR_BODY);
}

#[tokio::test]
async fn redirects_to_the_generic_provider_without_pkce() {
    let built = build(generic_settings());
    let response = get(built.state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        header_value(&response, header::LOCATION).unwrap(),
        format!(
            "{GENERIC_AUTHORIZATION}?response_type=code&client_id=generic-id&redirect_uri={CALLBACK_ENCODED}&scope=openid+email+profile&state=state-one"
        )
    );
    assert_eq!(cookies(&response), vec![SSO_STATE_ONE.to_owned()]);
    assert!(built.user.writes().is_empty());
}

#[tokio::test]
async fn escapes_a_control_character_in_the_generic_state_cookie() {
    let mut settings = generic_settings();
    settings.pkce.generic_client_state = Some("state\tone".to_owned());
    let response = get(build(settings).state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        cookies(&response),
        vec![r#"sso_state="state\011one"; HttpOnly; Path=/; SameSite=lax"#.to_owned()]
    );
}

#[tokio::test]
async fn answers_a_generic_authorization_endpoint_that_is_not_a_url_with_the_provider_unavailable_error()
 {
    let mut settings = generic_settings();
    settings.mappings.authorization_endpoint = Some("not-a-url".to_owned());
    let response = get(build(settings).state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(cookies(&response).is_empty());
    let body = body_text(response).await;
    assert!(body.contains("is not a URL"));
    assert!(body.contains(r#""type":"auth_provider_unavailable""#));
}

#[tokio::test]
async fn redirects_to_the_generic_provider_with_pkce_and_stores_the_verifier() {
    let mut settings = generic_settings();
    settings.pkce.use_pkce = true;
    let mut built = build(settings);
    let redis = Arc::new(RecordingStore::default());
    built.state.verifiers.redis = Some(Arc::<RecordingStore>::clone(&redis));
    let response = get(built.state, LOGIN_PATH).await;
    let verifier = URL_SAFE_NO_PAD.encode(sequence_bytes(32));
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        header_value(&response, header::LOCATION).unwrap(),
        format!(
            "{GENERIC_AUTHORIZATION}?response_type=code&client_id=generic-id&redirect_uri={CALLBACK_ENCODED}&scope=openid+email+profile&state=state-one&code_challenge={challenge}&code_challenge_method=S256"
        )
    );
    assert_eq!(
        cookies(&response),
        vec![
            SSO_STATE_ONE.to_owned(),
            "litellm_oauth_state=state-one; HttpOnly; Max-Age=600; Path=/; SameSite=lax".to_owned(),
        ]
    );
    assert_eq!(
        redis.writes(),
        vec![("pkce_verifier:state-one".to_owned(), verifier)]
    );
    assert!(built.user.writes().is_empty());
}

#[tokio::test]
async fn keeps_the_oauth_state_cookie_secure_behind_an_https_base_url() {
    let mut settings = generic_settings();
    settings.pkce.use_pkce = true;
    let mut built = build(settings);
    built.state.trusted_network = TrustedNetworkSettings {
        proxy_base_url: "https://proxy.test".to_owned(),
        use_x_forwarded_for: false,
        trusted_proxy_ranges: None,
        mcp_trusted_proxy_ranges: None,
        mcp_xff_num_trusted_hops: None,
    };
    let response = get(built.state, LOGIN_PATH).await;

    assert_eq!(
        cookies(&response),
        vec![
            SSO_STATE_ONE.to_owned(),
            "litellm_oauth_state=state-one; HttpOnly; Max-Age=600; Path=/; SameSite=lax; Secure"
                .to_owned(),
        ]
    );
}

#[tokio::test]
async fn rewrites_the_authorization_query_like_parse_qs() {
    let mut settings = generic_settings();
    settings.pkce.use_pkce = true;
    settings.mappings.authorization_endpoint = Some(
        "https://idp.test/authorize?tenant=a&tenant=b&blank=&code_challenge=old&code_challenge_method=plain&flag"
            .to_owned(),
    );
    let mut built = build(settings);
    let redis = Arc::new(RecordingStore::default());
    built.state.verifiers.redis = Some(Arc::<RecordingStore>::clone(&redis));
    let response = get(built.state, LOGIN_PATH).await;
    let verifier = URL_SAFE_NO_PAD.encode(sequence_bytes(32));
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

    assert_eq!(
        header_value(&response, header::LOCATION).unwrap(),
        format!(
            "https://idp.test/authorize?tenant=a&tenant=b&code_challenge={challenge}&code_challenge_method=S256&response_type=code&client_id=generic-id&redirect_uri={CALLBACK_ENCODED}&scope=openid+email+profile&state=state-one"
        )
    );
}

#[tokio::test]
async fn answers_a_failed_verifier_write_without_a_redirect() {
    let mut settings = generic_settings();
    settings.pkce.use_pkce = true;
    let mut built = build(settings);
    built.state.verifiers.user = Arc::new(RecordingStore::failing());
    let response = get(built.state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(header_value(&response, header::LOCATION).is_none());
    assert!(cookies(&response).is_empty());
    assert_eq!(body_text(response).await, INTERNAL_ERROR_BODY);
}

#[tokio::test]
async fn answers_a_missing_generic_secret_with_its_param() {
    let mut settings = generic_settings();
    settings.mappings.client_secret = None;
    let response = get(build(settings).state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_text(response).await,
        concat!(
            r#"{"error":{"message":"GENERIC_CLIENT_SECRET not set. Set it in .env file","#,
            r#""type":"auth_error","param":"GENERIC_CLIENT_SECRET","code":"500"}}"#
        )
    );
}

#[tokio::test]
async fn answers_a_missing_generic_token_endpoint_with_its_param() {
    let mut settings = generic_settings();
    settings.mappings.token_endpoint = None;
    let response = get(build(settings).state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_text(response).await,
        concat!(
            r#"{"error":{"message":"GENERIC_TOKEN_ENDPOINT not set. Set it in .env file","#,
            r#""type":"auth_error","param":"GENERIC_TOKEN_ENDPOINT","code":"500"}}"#
        )
    );
}

#[tokio::test]
async fn answers_a_broken_entropy_with_the_generic_500() {
    let mut settings = generic_settings();
    settings.pkce.use_pkce = true;
    let mut built = build(settings);
    built.state.entropy = SharedEntropy(Arc::new(BrokenEntropy));
    let response = get(built.state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(cookies(&response).is_empty());
    assert_eq!(body_text(response).await, INTERNAL_ERROR_BODY);
}

#[tokio::test]
async fn delegates_to_saml_with_the_return_target_as_relay_state() {
    let built = build(saml_settings());
    let uri = format!("{LOGIN_PATH}?return_to=/dashboard");
    let response = get(built.state, &uri).await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        header_value(&response, header::LOCATION).unwrap(),
        "https://idp.example/sso/redirect?SAMLRequest=abc"
    );
    assert_eq!(
        cookies(&response),
        vec![
            "litellm_saml_authn=request-1; HttpOnly; Max-Age=600; Path=/; SameSite=lax".to_owned()
        ]
    );
    assert_eq!(
        built.saml.calls(),
        vec![(
            SAML_METADATA.to_owned(),
            SAML_CALLBACK.to_owned(),
            "/dashboard".to_owned()
        )]
    );
}

#[tokio::test]
async fn binds_the_saml_state_cookie_secure_behind_an_https_base_url() {
    let mut built = build(saml_settings());
    built.state.trusted_network = TrustedNetworkSettings {
        proxy_base_url: "https://proxy.test".to_owned(),
        use_x_forwarded_for: false,
        trusted_proxy_ranges: None,
        mcp_trusted_proxy_ranges: None,
        mcp_xff_num_trusted_hops: None,
    };
    let response = get(built.state, LOGIN_PATH).await;

    assert_eq!(
        cookies(&response),
        vec![
            "litellm_saml_authn=request-1; HttpOnly; Max-Age=600; Path=/; SameSite=none; Secure"
                .to_owned()
        ]
    );
    assert_eq!(
        built.saml.calls(),
        vec![(
            SAML_METADATA.to_owned(),
            SAML_CALLBACK.to_owned(),
            String::new()
        )]
    );
}

#[tokio::test]
async fn answers_a_saml_failure_with_its_provider_response() {
    let mut built = build(saml_settings());
    built.state.saml = Arc::new(FakeSaml::answering(SamlReply::Unavailable));
    let response = get(built.state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        body_text(response).await,
        format!(r#"{{"detail":"{UNAVAILABLE_DETAIL}"}}"#)
    );
}

#[tokio::test]
async fn returns_the_cli_answer_before_the_saml_branch() {
    let built = build(saml_settings());
    let uri = format!("{LOGIN_PATH}?source=litellm-cli");
    let response = get(built.state, &uri).await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":"Invalid CLI login session id"}"#
    );
    assert!(built.saml.calls().is_empty());
}

#[tokio::test]
async fn prefers_a_configured_oauth_client_over_saml() {
    let mut settings = google_settings(None);
    settings.saml = saml_settings().saml;
    let response = get(build(settings).state, LOGIN_PATH).await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body_text(response).await.contains("GOOGLE_CLIENT_SECRET"));
}

#[tokio::test]
async fn prefers_google_over_microsoft_and_microsoft_over_generic() {
    let mut google_case = google_settings(None);
    google_case.providers.microsoft_client_id = Some("microsoft-id".to_owned());
    google_case.microsoft.client_secret = Some(SecretString::from("microsoft-secret"));
    let google_response = get(build(google_case).state, LOGIN_PATH).await;

    assert_eq!(google_response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        body_text(google_response)
            .await
            .contains("GOOGLE_CLIENT_SECRET")
    );

    let mut microsoft_case = microsoft_settings(None);
    microsoft_case.providers.generic_client_id = Some("generic-id".to_owned());
    microsoft_case.mappings = generic_settings().mappings;
    let microsoft_response = get(build(microsoft_case).state, LOGIN_PATH).await;

    assert_eq!(
        microsoft_response.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(
        body_text(microsoft_response)
            .await
            .contains("MICROSOFT_CLIENT_SECRET")
    );
}

#[test]
fn decodes_the_login_query_bytes() {
    let query = decode_sso_login_query(
        b"source=litellm%2Dcli&key=first&key=second&return_to=%FF&existing_key=a+b&user_code=&unknown=x",
    );
    assert_eq!(query.source.as_deref(), Some("litellm-cli"));
    assert_eq!(query.key.as_deref(), Some("second"));
    assert_eq!(query.return_to.as_deref(), Some("\u{fffd}"));
    assert_eq!(query.existing_key.as_deref(), Some("a b"));
    assert_eq!(query.user_code.as_deref(), Some(""));

    let bare = decode_sso_login_query(b"return_to=\xFF");
    assert_eq!(bare.return_to.as_deref(), Some("\u{ff}"));
}

#[rstest]
#[case("state-one", "state-one")]
#[case("a b", "\"a b\"")]
#[case("a\"b", "\"a\\\"b\"")]
#[case("a\\b", "\"a\\\\b\"")]
#[case("a\tb", "\"a\\011b\"")]
#[case("", "\"\"")]
#[case("\u{e9}", "\"\\351\"")]
#[case("\u{20ac}", "\"\u{20ac}\"")]
fn quotes_cookie_values_like_simple_cookie(#[case] value: &str, #[case] expected: &str) {
    assert_eq!(quoted_cookie_value(value), expected);
}

#[test]
fn keeps_the_state_cookies_secure_only_when_asked() {
    assert_eq!(
        state_cookie(SSO_STATE_COOKIE, "s", None, true),
        "sso_state=s; HttpOnly; Path=/; SameSite=lax; Secure"
    );
    assert_eq!(
        state_cookie(SSO_STATE_COOKIE, "s", None, false),
        "sso_state=s; HttpOnly; Path=/; SameSite=lax"
    );
    assert_eq!(
        state_cookie(OAUTH_STATE_COOKIE, "s", Some(600), true),
        "litellm_oauth_state=s; HttpOnly; Max-Age=600; Path=/; SameSite=lax; Secure"
    );
    assert_eq!(
        state_cookie(OAUTH_STATE_COOKIE, "s", Some(600), false),
        "litellm_oauth_state=s; HttpOnly; Max-Age=600; Path=/; SameSite=lax"
    );
    assert_eq!(
        state_cookie(
            OAUTH_STATE_COOKIE,
            "s",
            Some(OAUTH_STATE_MAX_AGE_SECONDS),
            false
        ),
        "litellm_oauth_state=s; HttpOnly; Max-Age=600; Path=/; SameSite=lax"
    );
}

#[test]
fn serializes_the_verifier_payload_like_litellm() {
    let verifier = SecretString::from("verifier-text");
    let serialized = serde_json::to_string(&VerifierPayload {
        code_verifier: verifier.expose_secret(),
    })
    .unwrap();

    assert_eq!(serialized, r#"{"code_verifier":"verifier-text"}"#);
}

// this corpus replay runs under the gate's replays_the_sso_login_query_corpus filter
#[rstest]
fn replays_the_sso_login_query_corpus(#[files("fuzz/corpus/sso_login_query/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    drop(decode_sso_login_query(&bytes));
}

#[rstest]
#[case::generic(generic_settings(), true, "%3AABCD-2345")]
#[case::microsoft(microsoft_settings(Some("secret")), false, "")]
#[tokio::test]
async fn cli_state_reaches_provider(
    #[case] settings: LoginEntrySettings,
    #[case] enabled: bool,
    #[case] suffix: &str,
) {
    let built = build(settings);
    let mut cli = cli_login(&built.state);
    cli.settings.complete_uri = enabled;
    let flow = decode_cli_flow(br#"{"poll_secret_hash":"x"}"#).unwrap();
    cli.stores.save("cli-123456789012", &flow).await.unwrap();
    let request=Request::builder().uri("/sso/key/generate?source=litellm-cli&key=cli-123456789012&user_code=ABCD-2345&existing_key=ignored").body(Body::empty()).unwrap();
    let response = routes(built.state, cli).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = header_value(&response, header::LOCATION).unwrap();
    assert!(location.ends_with(&format!(
        "state=litellm-session-token%3Acli-123456789012{suffix}"
    )));
    assert!(!location.contains("ignored"));
    assert!(
        cookies(&response)
            .first()
            .unwrap()
            .contains("litellm-session-token:cli-123456789012")
    );
}
