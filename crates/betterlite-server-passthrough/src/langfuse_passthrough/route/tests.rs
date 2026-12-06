#![cfg(test)]

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::Method;
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::http::header::HOST;
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_auth::resolved_key::auth::AuthInput;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ExceptionCode;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_error::proxy_exception::ProxyExceptionInit;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use indexmap::IndexMap;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::langfuse_router;
use crate::langfuse_passthrough::KeyAuthPort;
use crate::langfuse_passthrough::LangfuseDeps;
use crate::langfuse_passthrough::LangfuseRelay;
use crate::langfuse_passthrough::LangfuseRelayCall;
use crate::langfuse_passthrough::LoggingSettingsPort;
use crate::langfuse_passthrough::SecretPort;
use crate::langfuse_passthrough::UrlGuardError;
use crate::langfuse_passthrough::UrlGuardPort;

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorBody,
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(rename = "type")]
    error_type: String,
    code: String,
}

fn caller() -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = BTreeMap::new();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the caller auth constructs")
}

fn proxy_exception(code: ExceptionCode, error_type: &str, message: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: error_type.to_owned(),
        param: None,
        code,
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

fn basic(credential: &str) -> String {
    format!("Basic {}", STANDARD.encode(credential.as_bytes()))
}

fn request(method: Method, uri: &str, authorization: Option<&str>) -> Request {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(value) = authorization {
        builder = builder.header(AUTHORIZATION, value);
    }
    builder.body(Body::empty()).expect("the request builds")
}

async fn call(router: Router, incoming: Request) -> (StatusCode, HeaderMap, String) {
    let response = router.oneshot(incoming).await.expect("the router answers");
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    (
        status,
        headers,
        String::from_utf8(body.to_vec()).expect("the body is text"),
    )
}

#[derive(Default)]
struct FakeKeyAuth {
    failure: Mutex<Option<ProxyException>>,
    bearers: Mutex<Vec<String>>,
}

impl FakeKeyAuth {
    fn fail(&self, exception: ProxyException) {
        self.failure
            .lock()
            .expect("the key auth failure lock")
            .replace(exception);
    }

    fn bearer_calls(&self) -> Vec<String> {
        self.bearers
            .lock()
            .expect("the key auth calls lock")
            .clone()
    }
}

#[async_trait]
impl KeyAuthPort for FakeKeyAuth {
    async fn authenticate(
        &self,
        bearer_key: &str,
        _request: &mut Request,
    ) -> Result<UserAPIKeyAuth, ProxyException> {
        self.bearers
            .lock()
            .expect("the key auth calls lock")
            .push(bearer_key.to_owned());
        let failure = self
            .failure
            .lock()
            .expect("the key auth failure lock")
            .clone();
        if let Some(exception) = failure {
            return Err(exception);
        }
        Ok(caller())
    }
}

#[derive(Default)]
struct FakeLogging {
    vars: Mutex<Option<HashMap<String, String>>>,
}

impl FakeLogging {
    fn set(&self, vars: HashMap<String, String>) {
        self.vars
            .lock()
            .expect("the callback vars lock")
            .replace(vars);
    }
}

impl LoggingSettingsPort for FakeLogging {
    fn callback_vars(&self, _key: &UserAPIKeyAuth) -> Option<HashMap<String, String>> {
        self.vars.lock().expect("the callback vars lock").clone()
    }
}

#[derive(Default)]
struct FakeSecrets {
    values: Mutex<HashMap<String, Option<String>>>,
    failure: Mutex<Option<String>>,
    lookups: Mutex<Vec<String>>,
}

impl FakeSecrets {
    fn set(&self, name: &str, value: Option<&str>) {
        self.values
            .lock()
            .expect("the secret values lock")
            .insert(name.to_owned(), value.map(str::to_owned));
    }

    fn lookup_calls(&self) -> Vec<String> {
        self.lookups
            .lock()
            .expect("the secret lookups lock")
            .clone()
    }

    fn fail_lookup(&self, detail: &str) {
        self.failure
            .lock()
            .expect("the secret failure lock")
            .replace(detail.to_owned());
    }
}

impl SecretPort for FakeSecrets {
    fn get_secret(&self, name: &str) -> Result<Option<String>, SecretLookupError> {
        self.lookups
            .lock()
            .expect("the secret lookups lock")
            .push(name.to_owned());
        let failure = self
            .failure
            .lock()
            .expect("the secret failure lock")
            .clone();
        if let Some(detail) = failure {
            return Err(SecretLookupError::EnvironmentVariableMissing { name: detail });
        }
        Ok(self
            .values
            .lock()
            .expect("the secret values lock")
            .get(name)
            .cloned()
            .flatten())
    }
}

#[derive(Default)]
struct FakeGuard {
    answer: Mutex<Option<Result<(String, String), UrlGuardError>>>,
    calls: Mutex<Vec<String>>,
}

impl FakeGuard {
    fn allow(&self, url: &str, host: &str) {
        self.answer
            .lock()
            .expect("the guard answer lock")
            .replace(Ok((url.to_owned(), host.to_owned())));
    }

    fn refuse(&self, detail: &str) {
        self.answer
            .lock()
            .expect("the guard answer lock")
            .replace(Err(UrlGuardError::Refused {
                message: detail.to_owned(),
            }));
    }

    fn call_log(&self) -> Vec<String> {
        self.calls.lock().expect("the guard calls lock").clone()
    }
}

impl UrlGuardPort for FakeGuard {
    fn validate_url(&self, url: &str) -> Result<(String, String), UrlGuardError> {
        self.calls
            .lock()
            .expect("the guard calls lock")
            .push(url.to_owned());
        self.answer
            .lock()
            .expect("the guard answer lock")
            .clone()
            .unwrap_or_else(|| {
                Err(UrlGuardError::Refused {
                    message: "the guard was not expected".to_owned(),
                })
            })
    }
}

#[derive(Clone)]
struct RelayRecord {
    endpoint: String,
    target: String,
    headers: HeaderMap,
    query_params: IndexMap<String, String>,
    auth: String,
}

#[derive(Default)]
struct FakeRelay {
    failure: Mutex<Option<ProxyException>>,
    calls: Mutex<Vec<RelayRecord>>,
}

impl FakeRelay {
    fn fail(&self, exception: ProxyException) {
        self.failure
            .lock()
            .expect("the relay failure lock")
            .replace(exception);
    }

    fn relay_calls(&self) -> Vec<RelayRecord> {
        self.calls.lock().expect("the relay calls lock").clone()
    }
}

#[async_trait]
impl LangfuseRelay for FakeRelay {
    async fn relay(&self, call: LangfuseRelayCall<'_>) -> Result<Response, Box<ProxyException>> {
        self.calls
            .lock()
            .expect("the relay calls lock")
            .push(RelayRecord {
                endpoint: call.endpoint.to_owned(),
                target: call.target.to_owned(),
                headers: call.custom_headers,
                query_params: call.query_params,
                auth: serde_json::to_string(call.auth).expect("the caller auth serializes"),
            });
        let failure = self.failure.lock().expect("the relay failure lock").clone();
        if let Some(exception) = failure {
            return Err(Box::new(exception));
        }
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header("x-relayed", "yes")
            .body(Body::from("relayed"))
            .expect("the relay answer builds"))
    }
}

#[derive(Default)]
struct Harness {
    key_auth: Arc<FakeKeyAuth>,
    logging: Arc<FakeLogging>,
    secrets: Arc<FakeSecrets>,
    guard: Arc<FakeGuard>,
    relay: Arc<FakeRelay>,
    environment: BTreeMap<String, String>,
    user_url_validation: bool,
}

impl Harness {
    fn router(&self) -> Router {
        let environment: Arc<dyn EnvironmentLookup> = Arc::new(self.environment.clone());
        let key_auth_handle: Arc<FakeKeyAuth> = Arc::clone(&self.key_auth);
        let key_auth: Arc<dyn KeyAuthPort> = key_auth_handle;
        let logging_handle: Arc<FakeLogging> = Arc::clone(&self.logging);
        let logging_settings: Arc<dyn LoggingSettingsPort> = logging_handle;
        let secrets_handle: Arc<FakeSecrets> = Arc::clone(&self.secrets);
        let secrets: Arc<dyn SecretPort> = secrets_handle;
        let guard_handle: Arc<FakeGuard> = Arc::clone(&self.guard);
        let url_guard: Arc<dyn UrlGuardPort> = guard_handle;
        let relay_handle: Arc<FakeRelay> = Arc::clone(&self.relay);
        let relay: Arc<dyn LangfuseRelay> = relay_handle;
        langfuse_router(LangfuseDeps {
            relay,
            user_url_validation: self.user_url_validation,
            environment,
            key_auth,
            logging_settings,
            secrets,
            url_guard,
        })
    }
}

fn build_harness(environment: BTreeMap<String, String>, user_url_validation: bool) -> Harness {
    Harness {
        key_auth: Arc::default(),
        logging: Arc::default(),
        secrets: Arc::default(),
        guard: Arc::default(),
        relay: Arc::default(),
        environment,
        user_url_validation,
    }
}

fn environment_harness(environment: BTreeMap<String, String>) -> Harness {
    build_harness(environment, false)
}

fn dynamic_harness() -> Harness {
    let harness = build_harness(BTreeMap::new(), true);
    harness
        .guard
        .allow("http://10.0.0.7/api/public/projects", "langfuse.internal");
    harness.logging.set(HashMap::from([
        (
            "langfuse_host".to_owned(),
            "http://langfuse.internal".to_owned(),
        ),
        ("langfuse_public_key".to_owned(), "dpk".to_owned()),
        ("langfuse_secret_key".to_owned(), "dsk".to_owned()),
    ]));
    harness
}

fn only_record(harness: &Harness) -> RelayRecord {
    let calls = harness.relay.relay_calls();
    assert_eq!(calls.len(), 1);
    calls.first().cloned().expect("the relay was called")
}

fn header_text(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .expect("the header is set")
        .to_str()
        .expect("the header is text")
        .to_owned()
}

#[rstest]
#[case::get(Method::GET, "relayed")]
#[case::post(Method::POST, "relayed")]
#[case::put(Method::PUT, "relayed")]
#[case::delete(Method::DELETE, "relayed")]
#[case::patch(Method::PATCH, "relayed")]
#[case::head(Method::HEAD, "")]
#[tokio::test]
async fn route_serves_a_langfuse_method(#[case] method: Method, #[case] expected_body: &str) {
    let harness = Harness::default();
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            method,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, expected_body);
    assert_eq!(harness.relay.relay_calls().len(), 1);
}

#[tokio::test]
async fn route_answers_method_not_allowed_for_another_method() {
    let harness = Harness::default();
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::OPTIONS,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(body.is_empty());
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_authenticates_the_piece_after_the_first_colon() {
    let harness = Harness::default();
    let authorization = basic("pk-lf:sk-lf-123");
    let (status, _, _) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        harness.key_auth.bearer_calls(),
        vec!["Bearer sk-lf-123".to_owned()]
    );
}

#[tokio::test]
async fn route_returns_the_relay_answer() {
    let harness = Harness::default();
    let authorization = basic("pk-lf:sk-lf");
    let (status, headers, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get("x-relayed")
            .expect("the relay header is kept")
            .to_str()
            .expect("the relay header is text"),
        "yes"
    );
    assert_eq!(body, "relayed");
}

const DYNAMIC_URI: &str = "/langfuse/api/public/projects%20v2?page=2&page=3&tag=a+b";

#[tokio::test]
async fn route_relays_the_raw_endpoint_and_the_query() {
    let harness = dynamic_harness();
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, _) = call(
        harness.router(),
        request(Method::GET, DYNAMIC_URI, Some(&authorization)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let record = only_record(&harness);
    assert_eq!(record.endpoint, "api/public/projects v2");
    assert_eq!(record.target, "http://10.0.0.7/api/public/projects");
    assert_eq!(
        record.query_params,
        IndexMap::from([
            ("page".to_owned(), "3".to_owned()),
            ("tag".to_owned(), "a b".to_owned()),
        ])
    );
}

#[tokio::test]
async fn route_sets_the_dynamic_credentials_and_the_host_header() {
    let harness = dynamic_harness();
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, _) = call(
        harness.router(),
        request(Method::GET, DYNAMIC_URI, Some(&authorization)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let record = only_record(&harness);
    assert_eq!(header_text(&record.headers, "host"), "langfuse.internal");
    let expected = format!("Basic {}", STANDARD.encode("dpk:dsk"));
    assert_eq!(header_text(&record.headers, "authorization"), expected);
    assert_eq!(
        harness.guard.call_log(),
        vec!["http://langfuse.internal/api/public/projects%20v2".to_owned()]
    );
}

#[tokio::test]
async fn route_uses_the_environment_host() {
    let harness = environment_harness(BTreeMap::from([(
        "LANGFUSE_HOST".to_owned(),
        "https://cloud.langfuse.com".to_owned(),
    )]));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, _) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects?page=2",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let record = only_record(&harness);
    assert_eq!(record.endpoint, "api/public/projects");
    assert_eq!(
        record.target,
        "https://cloud.langfuse.com/api/public/projects"
    );
    assert!(record.headers.get(HOST).is_none());
    assert_eq!(
        record.query_params,
        IndexMap::from([("page".to_owned(), "2".to_owned())])
    );
}

#[tokio::test]
async fn route_uses_the_secret_credentials() {
    let harness = Harness::default();
    harness
        .secrets
        .set("LANGFUSE_PUBLIC_KEY", Some("pk-lf-oracle"));
    harness
        .secrets
        .set("LANGFUSE_SECRET_KEY", Some("sk-lf-oracle"));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, _) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let record = only_record(&harness);
    assert_eq!(
        header_text(&record.headers, "authorization"),
        "Basic cGstbGYtb3JhY2xlOnNrLWxmLW9yYWNsZQ=="
    );
    assert_eq!(
        harness.secrets.lookup_calls(),
        vec![
            "LANGFUSE_PUBLIC_KEY".to_owned(),
            "LANGFUSE_SECRET_KEY".to_owned()
        ]
    );
}

#[tokio::test]
async fn route_writes_a_missing_secret_as_none() {
    let harness = Harness::default();
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, _) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let calls = harness.relay.relay_calls();
    let record = calls.first().expect("the relay was called");
    let expected = format!("Basic {}", STANDARD.encode("None:None"));
    assert_eq!(
        record
            .headers
            .get(AUTHORIZATION)
            .expect("the authorization header is set")
            .to_str()
            .expect("the authorization header is text"),
        expected.as_str()
    );
    assert!(record.query_params.is_empty());
}

#[tokio::test]
async fn route_answers_500_for_a_secret_lookup_error() {
    let harness = Harness::default();
    harness.secrets.fail_lookup("the secret store is down");
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        "{\"error\":{\"message\":\"Internal server error\",\"type\":\"internal_server_error\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_500_for_an_unusable_host_header() {
    let harness = dynamic_harness();
    harness
        .guard
        .allow("http://10.0.0.7/api/public/projects", "bad\nhost");
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        "{\"error\":{\"message\":\"Internal server error\",\"type\":\"internal_server_error\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_400_for_a_dynamic_host_without_credentials() {
    let harness = Harness::default();
    harness.logging.set(HashMap::from([(
        "langfuse_host".to_owned(),
        "http://langfuse.internal".to_owned(),
    )]));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        "{\"detail\":{\"error\":\"Dynamic Langfuse hosts must include dynamic Langfuse credentials\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_treats_an_empty_dynamic_host_as_supplied() {
    let harness = Harness::default();
    harness
        .logging
        .set(HashMap::from([("langfuse_host".to_owned(), String::new())]));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        "{\"detail\":{\"error\":\"Dynamic Langfuse hosts must include dynamic Langfuse credentials\"}}"
    );
}

#[tokio::test]
async fn route_answers_400_for_a_path_that_is_not_utf8() {
    let harness = Harness::default();
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, _) = call(
        harness.router(),
        request(Method::GET, "/langfuse/api/%ff", Some(&authorization)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(harness.key_auth.bearer_calls().is_empty());
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_400_for_an_unsafe_path() {
    let harness = Harness::default();
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/%2e%2e/secret",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        "{\"detail\":{\"error\":\"Invalid Langfuse endpoint path\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_400_for_a_guard_refusal() {
    let harness = dynamic_harness();
    harness.guard.refuse("the address is blocked");
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        "{\"detail\":{\"error\":\"Invalid Langfuse host: the address is blocked\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_400_for_an_invalid_host() {
    let harness = environment_harness(BTreeMap::from([(
        "LANGFUSE_HOST".to_owned(),
        "https://user:pass@langfuse.internal".to_owned(),
    )]));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        "{\"detail\":{\"error\":\"Langfuse host must not include credentials\"}}"
    );
}

#[tokio::test]
async fn route_answers_400_for_a_host_that_does_not_parse() {
    let harness = environment_harness(BTreeMap::from([(
        "LANGFUSE_HOST".to_owned(),
        "http://[".to_owned(),
    )]));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.starts_with("{\"detail\":{\"error\":\"Invalid Langfuse host: "));
}

#[tokio::test]
async fn route_answers_500_without_an_authorization_header() {
    let harness = Harness::default();
    let (status, _, body) = call(
        harness.router(),
        request(Method::GET, "/langfuse/api/public/projects", None),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        "{\"error\":{\"message\":\"Internal server error\",\"type\":\"internal_server_error\"}}"
    );
    assert!(harness.key_auth.bearer_calls().is_empty());
}

#[tokio::test]
async fn route_answers_500_for_a_key_that_is_not_base64() {
    let harness = Harness::default();
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some("Basic not base64!"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        "{\"error\":{\"message\":\"Internal server error\",\"type\":\"internal_server_error\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_500_for_a_key_without_a_colon() {
    let harness = Harness::default();
    let authorization = basic("pk-lf-only");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        "{\"error\":{\"message\":\"Internal server error\",\"type\":\"internal_server_error\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_the_key_check_error() {
    let harness = Harness::default();
    harness.key_auth.fail(proxy_exception(
        ExceptionCode::Status(401),
        "auth_error",
        "the key is not valid",
    ));
    let authorization = basic("pk-lf:wrong");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let parsed: ErrorEnvelope = serde_json::from_str(&body).expect("the error body is JSON");
    assert_eq!(parsed.error.error_type, "auth_error");
    assert_eq!(parsed.error.code, "401");
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_copies_the_key_check_error_headers() {
    let harness = Harness::default();
    let mut exception =
        proxy_exception(ExceptionCode::Status(429), "rate_limit_error", "slow down");
    exception
        .headers
        .insert("retry-after".to_owned(), "7".to_owned());
    exception
        .headers
        .insert("x bad name".to_owned(), "value".to_owned());
    exception
        .headers
        .insert("x-bad-value".to_owned(), "line\nbreak".to_owned());
    harness.key_auth.fail(exception);
    let authorization = basic("pk-lf:sk-lf");
    let (status, headers, _) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        headers
            .get("retry-after")
            .expect("the header is copied")
            .to_str()
            .expect("the header is text"),
        "7"
    );
    assert!(headers.get("x bad name").is_none());
    assert!(headers.get("x-bad-value").is_none());
}

#[tokio::test]
async fn route_answers_the_relay_error() {
    let harness = Harness::default();
    harness.relay.fail(proxy_exception(
        ExceptionCode::Status(502),
        "api_error",
        "the upstream is down",
    ));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let parsed: ErrorEnvelope = serde_json::from_str(&body).expect("the error body is JSON");
    assert_eq!(parsed.error.code, "502");
}

#[tokio::test]
async fn route_answers_500_for_an_error_code_that_is_not_a_status() {
    let harness = Harness::default();
    harness.key_auth.fail(proxy_exception(
        ExceptionCode::Absent,
        "auth_error",
        "no code",
    ));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let parsed: ErrorEnvelope = serde_json::from_str(&body).expect("the error body is JSON");
    assert_eq!(parsed.error.code, "None");
}

#[tokio::test]
async fn route_relays_with_the_authenticated_key() {
    let harness = Harness::default();
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, _) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let calls = harness.relay.relay_calls();
    let record = calls.first().expect("the relay was called");
    assert_eq!(
        record.auth,
        serde_json::to_string(&caller()).expect("the caller auth serializes")
    );
}
