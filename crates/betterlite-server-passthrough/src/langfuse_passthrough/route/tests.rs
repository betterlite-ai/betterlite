#![cfg(test)]

mod answers;

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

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
use betterlite_core::api::request_setup_options::error::RequestSetupOptionsError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ExceptionCode;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_error::proxy_exception::ProxyExceptionInit;
use betterlite_http::user_url::error::SsrfError;
use betterlite_http::user_url::error::UserUrlError;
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
use crate::langfuse_passthrough::LoggingSettingsError;
use crate::langfuse_passthrough::LoggingSettingsPort;
use crate::langfuse_passthrough::SecretPort;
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
    failure: Mutex<Option<String>>,
}

impl FakeLogging {
    fn set(&self, vars: HashMap<String, String>) {
        self.vars
            .lock()
            .expect("the callback vars lock")
            .replace(vars);
    }

    fn fail(&self, name: &str) {
        self.failure
            .lock()
            .expect("the callback failure lock")
            .replace(name.to_owned());
    }
}

impl LoggingSettingsPort for FakeLogging {
    fn callback_vars(
        &self,
        _key: &UserAPIKeyAuth,
    ) -> Result<Option<HashMap<String, String>>, LoggingSettingsError> {
        let failure = self
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(name) = failure {
            return Err(LoggingSettingsError::Setup(
                RequestSetupOptionsError::CallbackSettingsVariable { name },
            ));
        }
        Ok(self
            .vars
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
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
            .unwrap_or_else(PoisonError::into_inner)
            .push(name.to_owned());
        let failure = self
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(detail) = failure {
            return Err(SecretLookupError::EnvironmentVariableMissing { name: detail });
        }
        Ok(self
            .values
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
            .flatten())
    }
}

#[derive(Clone)]
enum GuardAnswer {
    Allow(String, String),
    RefuseBlockedAddress,
}

#[derive(Default)]
struct FakeGuard {
    answer: Mutex<Option<GuardAnswer>>,
    calls: Mutex<Vec<String>>,
}

impl FakeGuard {
    fn allow(&self, url: &str, host: &str) {
        self.answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(GuardAnswer::Allow(url.to_owned(), host.to_owned()));
    }

    fn refuse(&self) {
        self.answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(GuardAnswer::RefuseBlockedAddress);
    }

    fn call_log(&self) -> Vec<String> {
        self.calls.lock().expect("the guard calls lock").clone()
    }
}

#[async_trait]
impl UrlGuardPort for FakeGuard {
    async fn validate_url(&self, url: &str) -> Result<(String, String), UserUrlError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(url.to_owned());
        let answer = self
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match answer {
            Some(GuardAnswer::Allow(target, host)) => Ok((target, host)),
            Some(GuardAnswer::RefuseBlockedAddress) => {
                Err(UserUrlError::Ssrf(SsrfError::BlockedAddress {
                    address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                }))
            }
            None => Err(UserUrlError::Ssrf(SsrfError::NoHostname)),
        }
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

#[rstest]
#[case::bare_prefix("/langfuse")]
#[case::trailing_slash("/langfuse/")]
#[tokio::test]
async fn route_answers_404_for_the_empty_prefix(#[case] uri: &str) {
    let harness = Harness::default();
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, _) = call(
        harness.router(),
        request(Method::GET, uri, Some(&authorization)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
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
