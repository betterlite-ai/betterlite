#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::saml_assertion::binding::SamlReplayCache;
use betterlite_auth::saml_assertion::decode::MAX_POST_BYTES;
use betterlite_auth::saml_provider::cache::SamlCache;
use betterlite_auth::saml_provider::error::UNAVAILABLE_DETAIL;
use betterlite_auth::saml_provider::fetch::{MetadataFetchError, MetadataFetcher};
use betterlite_auth::saml_provider::idp_metadata::IdpSettings;
use betterlite_auth::saml_provider::provider::SamlProvider;
use betterlite_auth::saml_provider::settings::MergedSettings;
use betterlite_auth::saml_provider::verify::{
    SamlResponseVerifier, SamlVerificationError, UnavailableSamlVerifier, VerifiedAssertion,
    VerifiedAttribute, VerifiedResponse, VerifyRequest,
};
use betterlite_auth::saml_signature::rejection::ResponseRejection;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::saml_assertion::load_saml_assertion_policy;
use betterlite_config::saml_provider::load_saml_provider_settings;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_base::middleware::request_root_paths::RequestRootPath;
use futures_util::stream;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;
use url::form_urlencoded::Serializer;

use super::{AcsState, routes};
use crate::oauth_callback::tests::ports::Database;
use crate::oauth_callback::tests::providers::Ports;
use crate::oauth_callback::tests::{MASTER, TestServices, check_session, services};
use crate::saml_entrypoints::state::SamlEntrypointsState;
use crate::saml_entrypoints::tests::IDP_XML;

const NOW: i64 = 1_796_000_000;
const BOUND: &str = "litellm_saml_authn=ONELOGIN_bound";
const SUCCESS: &str = "https://app.test/proxy/ui/?login=success";

// B10228 owns the real toolkit; this one answers per document, so these tests exercise the handler's own steps
struct Toolkit;

#[async_trait]
impl SamlResponseVerifier for Toolkit {
    async fn verify(
        &self,
        request: &VerifyRequest<'_>,
        _settings: &MergedSettings,
        now: i64,
    ) -> Result<VerifiedResponse, SamlVerificationError> {
        assert_eq!(now, NOW);
        let document = std::str::from_utf8(request.response_xml)?;
        let (in_response_to, assertion_id, subject, email) = match document {
            "solicited" => (
                Some("ONELOGIN_bound"),
                "_fresh",
                "saml-subject",
                "user@example.org",
            ),
            "replayed" => (
                Some("ONELOGIN_bound"),
                "_replayed",
                "saml-subject",
                "user@example.org",
            ),
            "stale" => (
                Some("ONELOGIN_stale"),
                "_fresh",
                "saml-subject",
                "user@example.org",
            ),
            "unsolicited" => (None, "_fresh", "saml-subject", "user@example.org"),
            "no-email" => (Some("ONELOGIN_bound"), "_fresh", "saml-subject", ""),
            "special-use-email" => (
                Some("ONELOGIN_bound"),
                "_fresh",
                "saml-subject",
                "user@example.test",
            ),
            _ => {
                return Err(SamlVerificationError::Rejected(
                    ResponseRejection::WrongAudience,
                ));
            }
        };
        Ok(VerifiedResponse {
            in_response_to: in_response_to.map(str::to_owned),
            issuer: Some("https://idp.example/metadata".to_owned()),
            destination: Some("https://app.test/proxy/sso/saml/callback".to_owned()),
            assertions: vec![VerifiedAssertion {
                assertion_id: Some(assertion_id.to_owned()),
                subject: Some(subject.to_owned()),
                name_id_format: None,
                session_index: None,
                issuer: Some("https://idp.example/metadata".to_owned()),
                audience: Vec::new(),
                in_response_to: None,
                not_on_or_after: Some(NOW + 300),
                attributes: vec![VerifiedAttribute {
                    name: "email".to_owned(),
                    values: vec![email.to_owned()],
                }],
                signed_assertion: true,
                signed_response: false,
            }],
            signed_response: false,
        })
    }
}

#[async_trait]
impl SamlCache for Toolkit {
    async fn get_idp_settings(&self, _: &str) -> Result<Option<IdpSettings>, AuthCacheError> {
        Ok(None)
    }

    async fn put_idp_settings(
        &self,
        _: &str,
        _: &IdpSettings,
        _: f64,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }

    async fn put_authn_request(&self, _: &str, _: f64) -> Result<(), AuthCacheError> {
        panic!("the callback never starts a login")
    }
}

#[async_trait]
impl MetadataFetcher for Toolkit {
    async fn fetch(&self, _: &str, _: bool) -> Result<Vec<u8>, MetadataFetchError> {
        panic!("inline metadata is never fetched")
    }
}

// the user api key cache holds the bound login request, and only the replayed assertion was counted before
#[async_trait]
impl SamlReplayCache for Ports {
    async fn has_authn_request(&self, cache_key: &str) -> bool {
        cache_key == "saml_authn_request:ONELOGIN_bound"
    }

    async fn consume_assertion(&self, cache_key: &str, ttl_seconds: u32) -> Option<f64> {
        assert_eq!(ttl_seconds, 3600);
        if cache_key == "saml_consumed_assertion:_replayed" {
            return Some(2.0_f64);
        }
        Some(1.0_f64)
    }

    fn shared(&self) -> bool {
        false
    }
}

fn saml_environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut variables = BTreeMap::from([("SAML_IDP_METADATA_XML".to_owned(), IDP_XML.to_owned())]);
    variables.extend(
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    variables
}

fn acs(
    environment: BTreeMap<String, String>,
    snapshot: Option<Arc<TestServices>>,
    verifier: Arc<dyn SamlResponseVerifier>,
) -> AcsState<Ports, Ports, Ports, Database> {
    let provider = SamlProvider {
        settings: load_saml_provider_settings(&environment).unwrap(),
        cache: Arc::new(Toolkit),
        fetcher: Arc::new(Toolkit),
        verifier,
        clock: Arc::new(|| NOW),
        backend_available: true,
    };
    AcsState {
        policy: load_saml_assertion_policy(&environment).unwrap(),
        entry: SamlEntrypointsState {
            provider: Arc::new(provider),
            custom_urls: CustomUrls::default(),
            trusted_network: TrustedNetworkSettings::default(),
            environment,
        },
        services: snapshot,
    }
}

fn signed_in(
    config: &str,
    pairs: &[(&str, &str)],
) -> (Arc<TestServices>, AcsState<Ports, Ports, Ports, Database>) {
    let variables = saml_environment(pairs);
    let service = Arc::new(services(config, &variables));
    let state = acs(variables, Some(Arc::clone(&service)), Arc::new(Toolkit));
    (service, state)
}

fn form(document: &str, relay_state: Option<&str>) -> String {
    let mut encoded = Serializer::new(String::new());
    encoded.append_pair("SAMLResponse", &STANDARD.encode(document));
    if let Some(target) = relay_state {
        encoded.append_pair("RelayState", target);
    }
    encoded.finish()
}

async fn post(
    state: AcsState<Ports, Ports, Ports, Database>,
    body: Body,
    cookie: Option<&str>,
) -> Response {
    let mut builder = Request::builder()
        .method("POST")
        .uri("https://app.test/sso/saml/callback")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .extension(RequestRootPath("/proxy".to_owned()));
    if let Some(value) = cookie {
        builder = builder.header(header::COOKIE, value);
    }
    routes(state)
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap()
}

#[derive(Deserialize)]
struct Detail {
    detail: String,
}

async fn detail_of(response: Response) -> (StatusCode, String) {
    let status = response.status();
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let body = to_bytes(response.into_body(), 1 << 16).await.unwrap();
    (
        status,
        serde_json::from_slice::<Detail>(&body).unwrap().detail,
    )
}

// LiteLLM refuses an SSO login once the database holds more users than its free tier; no user count is read here
#[tokio::test]
async fn saml_callback_signs_in_a_bound_assertion_without_a_user_count() {
    let (service, state) = signed_in(MASTER, &[]);

    let response = post(state, Body::from(form("solicited", None)), Some(BOUND)).await;

    check_session(&response, SUCCESS, "internal_user_viewer");
    let events = service.dashboard.events.lock().unwrap().clone();
    assert_eq!(events.first().map(String::as_str), Some("saml-subject"));
    assert_eq!(events.last().map(String::as_str), Some("litellm-dashboard"));
}

#[rstest]
#[case::toolkit_rejection("tampered", Some(BOUND), &[], "SAML authentication failed: the response addresses another audience")]
#[case::other_browser("solicited", Some("litellm_saml_authn=ONELOGIN_other"), &[], "SAML response is not bound to this browser's login request.")]
#[case::no_browser_cookie("solicited", None, &[], "SAML response is not bound to this browser's login request.")]
#[case::unknown_request("stale", Some("litellm_saml_authn=ONELOGIN_stale"), &[], "SAML response references an unknown or already-used login request.")]
#[case::replayed("replayed", Some(BOUND), &[], "SAML assertion has already been used (replay detected).")]
#[case::unsolicited_disabled("unsolicited", None, &[], "Unsolicited (IdP-initiated) SAML responses are disabled.")]
#[case::unsolicited_with_a_cookie("unsolicited", Some(BOUND), &[("SAML_ALLOW_UNSOLICITED", "true")], "SAML response is not bound to this browser's login request.")]
#[case::unsolicited_without_redis("unsolicited", None, &[("SAML_ALLOW_UNSOLICITED", "true")], "Unsolicited (IdP-initiated) SAML responses require a shared Redis cache so the replay guard is enforced across every worker.")]
#[case::email_domains_need_an_email("no-email", Some(BOUND), &[("ALLOWED_EMAIL_DOMAINS", "")], "SAML assertion did not contain an email address, but ALLOWED_EMAIL_DOMAINS restricts sign-in by email domain.")]
#[case::refused_email("special-use-email", Some(BOUND), &[], "SAML assertion contained an invalid subject or email: Pydantic's EmailStr refuses this address")]
#[tokio::test]
async fn saml_callback_refuses_before_any_session_write(
    #[case] document: &str,
    #[case] cookie: Option<&str>,
    #[case] pairs: &[(&str, &str)],
    #[case] expected: &str,
) {
    let (service, state) = signed_in(MASTER, pairs);

    let response = post(state, Body::from(form(document, None)), cookie).await;

    assert_eq!(
        detail_of(response).await,
        (StatusCode::UNAUTHORIZED, expected.to_owned())
    );
    assert!(service.dashboard.events.lock().unwrap().is_empty());
}

#[rstest]
#[case::dangling_symbol(
    "SAMLResponse=c29saWNpdGVk%3D%3D%3D%3DA",
    "Could not process SAML response: the SAMLResponse is not valid base64"
)]
#[case::non_ascii(
    "SAMLResponse=c29saWNpdGVk%C3%A9",
    "Could not process SAML response: the SAMLResponse is not valid base64"
)]
#[case::invalid_utf8_document(
    "SAMLResponse=%2F%2F79",
    "Could not process SAML response: the SAML response is not UTF-8"
)]
#[tokio::test]
async fn saml_callback_refuses_an_unreadable_response(
    #[case] body: &'static str,
    #[case] expected: &str,
) {
    let (_service, state) = signed_in(MASTER, &[]);

    let response = post(state, Body::from(body), Some(BOUND)).await;

    assert_eq!(
        detail_of(response).await,
        (StatusCode::UNAUTHORIZED, expected.to_owned())
    );
}

#[rstest]
#[case::no_fields("RelayState=%2Fui")]
#[case::blank_response_is_dropped("SAMLResponse=&RelayState=%2Fui")]
#[case::empty_body("")]
#[tokio::test]
async fn saml_callback_needs_a_saml_response(#[case] body: &'static str) {
    let (_service, state) = signed_in(MASTER, &[]);

    let response = post(state, Body::from(body), Some(BOUND)).await;

    assert_eq!(
        detail_of(response).await,
        (
            StatusCode::BAD_REQUEST,
            "Missing SAMLResponse in callback request.".to_owned()
        )
    );
}

#[tokio::test]
async fn saml_callback_refuses_a_declared_length_over_the_cap_unread() {
    let (_service, state) = signed_in(MASTER, &[]);
    let request = Request::builder()
        .method("POST")
        .uri("https://app.test/sso/saml/callback")
        .header(header::CONTENT_LENGTH, (MAX_POST_BYTES + 1).to_string())
        .body(Body::from(form("solicited", None)))
        .unwrap();

    let response = routes(state).oneshot(request).await.unwrap();

    assert_eq!(
        detail_of(response).await,
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            "SAML response exceeds the maximum allowed size.".to_owned()
        )
    );
}

#[rstest]
#[case::one_byte_over(MAX_POST_BYTES, StatusCode::PAYLOAD_TOO_LARGE)]
#[case::at_the_cap(MAX_POST_BYTES - 1, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn saml_callback_counts_streamed_chunks_against_the_cap(
    #[case] first: usize,
    #[case] status: StatusCode,
) {
    let (_service, state) = signed_in(MASTER, &[]);
    // the second chunk of one byte is what crosses the cap
    let chunks: Vec<Result<Bytes, Infallible>> = vec![
        Ok(Bytes::from(vec![b'a'; first])),
        Ok(Bytes::from_static(b"a")),
    ];

    let response = post(state, Body::from_stream(stream::iter(chunks)), Some(BOUND)).await;

    assert_eq!(detail_of(response).await.0, status);
}

#[tokio::test]
async fn saml_callback_honors_the_admin_ui_switch_first() {
    let state = acs(
        saml_environment(&[("DISABLE_ADMIN_UI", " TRUE ")]),
        None,
        Arc::new(Toolkit),
    );

    let response = post(
        state,
        Body::from(vec![b'a'; MAX_POST_BYTES + 1]),
        Some(BOUND),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let page = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    assert!(
        String::from_utf8(page.to_vec())
            .unwrap()
            .contains("Admin UI is Disabled")
    );
}

#[tokio::test]
async fn saml_callback_needs_a_database_before_the_form() {
    let state = acs(saml_environment(&[]), None, Arc::new(Toolkit));

    let response = post(
        state,
        Body::from(vec![b'a'; MAX_POST_BYTES + 1]),
        Some(BOUND),
    )
    .await;

    assert_eq!(
        detail_of(response).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            CommonProxyErrors::DbNotConnectedError.as_str().to_owned()
        )
    );
}

#[tokio::test]
async fn saml_callback_needs_a_master_key_before_the_form() {
    let (_service, state) = signed_in("general_settings: {}", &[]);

    let response = post(
        state,
        Body::from(vec![b'a'; MAX_POST_BYTES + 1]),
        Some(BOUND),
    )
    .await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), 1 << 16).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains(r#""param":"master_key""#));
    assert!(text.contains("Master Key not set for Proxy."));
}

#[tokio::test]
async fn saml_callback_answers_501_without_the_signature_backend() {
    let variables = saml_environment(&[]);
    let service = Arc::new(services(MASTER, &variables));
    let state = acs(variables, Some(service), Arc::new(UnavailableSamlVerifier));

    let response = post(state, Body::from(form("solicited", None)), Some(BOUND)).await;

    assert_eq!(
        detail_of(response).await,
        (StatusCode::NOT_IMPLEMENTED, UNAVAILABLE_DETAIL.to_owned())
    );
}

#[rstest]
#[case::absolute_without_control_plane(MASTER, "https://control.test/next")]
#[case::relative_without_control_plane(MASTER, "/proxy/ui/next")]
#[tokio::test]
async fn saml_callback_ignores_a_relay_state_without_a_control_plane(
    #[case] config: &str,
    #[case] relay_state: &str,
) {
    let (_service, state) = signed_in(config, &[]);

    let response = post(
        state,
        Body::from(form("solicited", Some(relay_state))),
        Some(BOUND),
    )
    .await;

    check_session(&response, SUCCESS, "internal_user_viewer");
}

#[rstest]
#[case::relative("/proxy/ui/next")]
#[case::other_origin("https://other.test/next")]
#[tokio::test]
async fn saml_callback_refuses_a_relay_state_off_the_control_plane(#[case] relay_state: &str) {
    let config =
        "general_settings: {master_key: master, control_plane_url: 'https://control.test'}";
    let (service, state) = signed_in(config, &[]);

    let response = post(
        state,
        Body::from(form("solicited", Some(relay_state))),
        Some(BOUND),
    )
    .await;

    assert_eq!(
        detail_of(response).await,
        (
            StatusCode::BAD_REQUEST,
            "return_to does not match the configured control_plane_url".to_owned()
        )
    );
    assert!(service.dashboard.events.lock().unwrap().is_empty());
}
