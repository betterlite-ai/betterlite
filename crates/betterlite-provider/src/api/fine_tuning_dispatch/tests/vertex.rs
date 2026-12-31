#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::future::{Future, ready};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::api::fine_tuning_create::{
    FineTuningCreateDispatch as _, FineTuningCreateTarget, VertexCreateCall,
};
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::fine_tuning::job::JobStatus;
use betterlite_test_ports::refused_port::RefusedPort;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::endpoint_target::error::EndpointTargetError;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::key::CredentialKey;
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use betterlite_vertex::token_cache::state::TokenState;
use betterlite_vertex::vertex_fine_tuning::execution::TuningExecutionError;
use http::Method;
use http::header::{HeaderMap, HeaderValue};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;
use time::OffsetDateTime;
use url::Url;

use super::super::cookies::RedirectCookies;
use super::super::failure::{ClassResponse, FailureView, dispatch_view};
use super::super::provider_error::{masked_content, provider_error, response_headers};
use super::super::requests::{WireCall, request_for};
use super::super::transport::HopClient;
use super::dispatch::{client, request_header};
use super::{body_of, data, field, openai_create, openai_timeout};
use crate::api::fine_tuning_dispatch::error::{
    FineTuningDispatchError, ResponseOrigin, WireResponse,
};
use crate::api::fine_tuning_dispatch::send::{CreateDispatch, WireDispatch};
use crate::api::fine_tuning_dispatch::vertex::{VertexTuning, adapter_size};

const TUNING_URL: &str =
    "https://us-central1-aiplatform.googleapis.com/v1/projects/p1/locations/us-central1/tuningJobs";
const VERTEX_JOB: &str = r#"{"name":"projects/p1/locations/us-central1/tuningJobs/12345","tunedModelDisplayName":"trial","baseModel":"gemini-1.5-pro","supervisedTuningSpec":{"trainingDatasetUri":"gs://bucket/train.jsonl","hyperParameters":{"epoch_count":2}},"state":"JOB_STATE_PENDING","createTime":"2024-01-01T00:00:00.000000Z"}"#;

struct Epoch;

impl CredentialClock for Epoch {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

// a named token answers every load for the project asked, and no token fails the load
struct Minted {
    token: Option<&'static str>,
}

impl CredentialExecutor for Minted {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow ConfiguredCredentials>,
        project: Option<&'borrow str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<LoadedCredential, CredentialCacheError>> + Send + 'borrow>,
    > {
        let Some(token) = self.token else {
            return Box::pin(ready(Err(CredentialCacheError::MissingCredentials)));
        };
        let snapshot = CredentialSnapshot {
            token: Some(SecretString::from(token)),
            state: Some(TokenState::Fresh),
            expires_at: None,
            expired: None,
            valid: None,
            quota_project_id: None,
            project_id: None,
        };
        Box::pin(ready(Ok(LoadedCredential {
            credential: Some(Arc::new(snapshot)),
            project: Some(project.unwrap_or("p1").to_owned()),
        })))
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow CredentialSnapshot,
    ) -> Pin<
        Box<dyn Future<Output = Result<CredentialSnapshot, CredentialCacheError>> + Send + 'borrow>,
    > {
        Box::pin(ready(Err(CredentialCacheError::MissingToken)))
    }
}

pub(super) fn tuning(token: Option<&'static str>) -> VertexTuning {
    VertexTuning {
        cache: Arc::new(CredentialCache::new(
            Arc::new(Epoch),
            Arc::new(Minted { token }),
        )),
        catalog: Arc::new(ModelCatalog::default()),
    }
}

// As in the SDK oracle, only the fixture transport can redirect the regional POST to localhost.
struct Regional {
    origin: Url,
    sent: AtomicBool,
}

impl Regional {
    fn new(address: SocketAddr) -> Self {
        let origin = Url::parse(&format!("http://{address}")).unwrap();
        Self {
            origin,
            sent: AtomicBool::new(false),
        }
    }
}

impl HopClient for Regional {
    fn body_limit(&self) -> usize {
        TransportLimits::DEFAULT.body_bytes
    }

    async fn hop(&self, mut request: OutboundRequest) -> Result<StreamResponse, TransportError> {
        if self.sent.swap(true, Ordering::Relaxed) {
            assert_ne!(request.url.as_str(), TUNING_URL);
        } else {
            assert_eq!(request.url.as_str(), TUNING_URL);
        }
        assert_eq!(request.deadline, Duration::from_secs(600));
        let mut local = self.origin.clone();
        local.set_path(request.url.path());
        local.set_query(request.url.query());
        request.url = local;
        client().send(request).await
    }
}

fn fixture(status: &str, body: &str) -> (Regional, Serving) {
    let headers = [
        ("content-type", "application/json"),
        ("x-request-id", "vertex-42"),
        ("set-cookie", "session=private-cookie"),
        ("x-debug", "one"),
        ("x-debug", "two"),
    ];
    let upstream = serve(reply(status, &headers, body), Duration::ZERO).unwrap();
    let transport = Regional::new(upstream.address);
    (transport, upstream)
}

fn vertex_call(adapter: Option<Json>) -> VertexCreateCall {
    let mut original = Extra::new();
    if let Some(value) = adapter {
        original.insert("adapter_size".to_owned(), value);
    }
    VertexCreateCall {
        is_async: true,
        data: data(),
        original_hyperparameters: original,
        api_base: "http://127.0.0.1:9".to_owned(),
        vertex_project: Some("p1".to_owned()),
        vertex_location: Some("us-central1".to_owned()),
        vertex_credentials: None,
        timeout: openai_timeout(),
    }
}

#[tokio::test]
async fn vertex_create_posts_once_with_the_cached_token() {
    let (transport, upstream) = fixture("200 OK", VERTEX_JOB);
    let mut call = vertex_call(Some(Json::Text("4".to_owned())));
    call.api_base = transport.origin.to_string();
    call.data.validation_file = Some("gs://valid".to_owned());
    call.vertex_credentials = Some(SecretString::from("credentials.json"));
    let vertex = tuning(Some("vertex-token"));
    let job = vertex.create(&transport, &call).await.unwrap();
    let key = CredentialKey {
        credential: call.vertex_credentials,
        project: call.vertex_project,
    };
    assert!(vertex.cache.cached_record(&key).is_some());
    assert_eq!(job.id, "projects/p1/locations/us-central1/tuningJobs/12345");
    assert_eq!(job.model, "gemini-1.5-pro");
    assert_eq!(job.training_file, "gs://bucket/train.jsonl");
    assert_eq!(job.fine_tuned_model.as_deref(), Some("trial"));
    assert_eq!(job.status, JobStatus::Queued);
    assert_eq!(job.created_at, 1_704_067_200);
    let request = upstream.finish().unwrap();
    assert_eq!(
        request.line,
        "POST /v1/projects/p1/locations/us-central1/tuningJobs HTTP/1.1"
    );
    assert_eq!(
        request_header(&request, "authorization"),
        Some("Bearer vertex-token")
    );
    assert_eq!(
        request_header(&request, "content-type"),
        Some("application/json")
    );
    let expected = r#"{"baseModel":"gpt-4o-mini","supervisedTuningSpec":{"training_dataset_uri":"file-abc","validation_dataset":"gs://valid","hyperParameters":{"epoch_count":2,"adapter_size":"4"}},"tunedModelDisplayName":"trial"}"#;
    assert_eq!(
        body_of(request.body.as_bytes()),
        body_of(expected.as_bytes())
    );
}

#[rstest]
#[case::empty_text(Some(Json::Text(String::new())), None)]
#[case::zero(Some(Json::Number(Number::from(0_u8))), None)]
#[case::null(Some(Json::Null), None)]
#[case::absent(None, None)]
#[case::boolean(Some(Json::Bool(true)), None)]
#[case::text(Some(Json::Text("4".to_owned())), Some("4"))]
#[case::number(Some(Json::Number(Number::from(8_u8))), Some("8"))]
#[case::fraction(Some(Json::Number("0.25".parse().unwrap())), Some("0.25"))]
#[case::negative_zero(Some(Json::Number("-0.00e-2".parse().unwrap())), None)]
#[case::nonzero(Some(Json::Number("1e-500".parse().unwrap())), Some("1e-500"))]
#[tokio::test]
async fn vertex_adapter_size_follows_python_truthiness(
    #[case] value: Option<Json>,
    #[case] expected: Option<&str>,
) {
    let (transport, upstream) = fixture("200 OK", VERTEX_JOB);
    let mut call = vertex_call(value);
    call.api_base.clear();
    call.vertex_project = None;
    assert_eq!(
        adapter_size(&call.original_hyperparameters).as_deref(),
        expected
    );
    tuning(Some("vertex-token"))
        .create(&transport, &call)
        .await
        .unwrap();
    let request = upstream.finish().unwrap();
    let body = body_of(request.body.as_bytes());
    let spec = field(&body, "supervisedTuningSpec");
    let Json::Object(fields) = field(spec, "hyperParameters") else {
        panic!("the hyperparameters are an object");
    };
    assert_eq!(
        fields.get("adapter_size").cloned(),
        expected.map(|text| Json::Text(text.to_owned()))
    );
}

#[tokio::test]
async fn vertex_a_falsy_adapter_size_is_not_sent() {
    let (transport, upstream) = fixture("200 OK", VERTEX_JOB);
    let mut call = vertex_call(Some(Json::Number(Number::from(0_u8))));
    call.data.hyperparameters = None;
    tuning(Some("vertex-token"))
        .create(&transport, &call)
        .await
        .unwrap();
    let request = upstream.finish().unwrap();
    let body = body_of(request.body.as_bytes());
    let Json::Object(spec) = field(&body, "supervisedTuningSpec") else {
        panic!("the training spec is an object");
    };
    assert!(!spec.contains_key("hyperParameters"));
}

#[rstest]
#[case::bad_request("400 Bad Request", 400)]
#[case::unavailable("503 Service Unavailable", 503)]
#[case::redirect("300 Multiple Choices", 300)]
#[tokio::test]
async fn vertex_provider_error_preserves_status_body_and_headers(
    #[case] status_line: &str,
    #[case] expected: u16,
) {
    let body_text = r#"{"error":{"message":"bad dataset"}}"#;
    let (transport, upstream) = fixture(status_line, body_text);
    let error = tuning(Some("vertex-token"))
        .create(&transport, &vertex_call(None))
        .await
        .unwrap_err();
    assert!(!format!("{error:?}").contains("private-cookie"));
    let FineTuningDispatchError::Provider {
        origin: ResponseOrigin::Vertex,
        status,
        body,
        headers,
        wire,
    } = error
    else {
        panic!("a failed POST must preserve the provider response");
    };
    assert_eq!(status, expected);
    assert_eq!(wire.url, TUNING_URL);
    assert_eq!(wire.method, "POST");
    assert_eq!(headers.get("set-cookie").unwrap(), "REDACTED");
    assert_eq!(headers.get("x-debug").unwrap(), "one, two");
    assert_eq!(body, body_of(body_text.as_bytes()));
    assert_eq!(headers.get("x-request-id").unwrap(), "vertex-42");
    upstream.finish().unwrap();
}

#[tokio::test]
async fn vertex_a_failed_create_keeps_the_status_in_its_text() {
    let (transport, upstream) = fixture("201 Created", "bad dataset?key=private-value");
    let error = tuning(Some("vertex-token"))
        .create(&transport, &vertex_call(None))
        .await
        .expect_err("only a 200 is accepted");
    let FineTuningDispatchError::VertexTuning { source } = error else {
        panic!("a non-error status other than 200 is a tuning protocol error");
    };
    assert!(matches!(
        *source,
        TuningExecutionError::Http { status: 201, .. }
    ));
    assert_eq!(source.status_code(), 500);
    let reason = source.to_string();
    assert!(reason.contains("bad dataset?key=[REDACTED_API_KEY]"));
    upstream.finish().unwrap();
}

#[tokio::test]
async fn vertex_a_cache_failure_sends_nothing() {
    let (transport, upstream) = fixture("200 OK", VERTEX_JOB);
    let error = tuning(None)
        .create(&transport, &vertex_call(None))
        .await
        .expect_err("the token cannot load");
    let FineTuningDispatchError::VertexTuning { source } = error else {
        panic!("the cache failure answers the tuning error");
    };
    assert!(matches!(
        *source,
        TuningExecutionError::Credentials(CredentialCacheError::MissingCredentials)
    ));
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn vertex_the_dispatch_sends_a_vertex_target_to_vertex() {
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let error = dispatch
        .create(FineTuningCreateTarget::Vertex(vertex_call(None)))
        .await
        .expect_err("the token cannot load");
    assert!(matches!(
        error,
        FineTuningDispatchError::VertexTuning { .. }
    ));
}

#[tokio::test]
async fn vertex_prepares_a_nonempty_base_before_posting() {
    let (transport, upstream) = fixture("200 OK", VERTEX_JOB);
    let mut call = vertex_call(None);
    call.api_base = "ftp://invalid".to_owned();
    let error = tuning(Some("vertex-token"))
        .create(&transport, &call)
        .await
        .unwrap_err();
    let FineTuningDispatchError::VertexTuning { source } = error else {
        panic!("an invalid base should fail during target preparation");
    };
    assert!(matches!(
        *source,
        TuningExecutionError::Target(EndpointTargetError::BaseScheme)
    ));
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::prefixed_cookie("llm_provider-set-cookie", "session=private-cookie", false)]
#[case::sensitive("x-private", "sensitive", true)]
#[case::authorization("authorization", "Bearer secret", false)]
fn vertex_headers_decode_all_values_and_mask_secrets(
    #[case] name: &'static str,
    #[case] value: &'static str,
    #[case] sensitive: bool,
) {
    let mut raw = HeaderMap::new();
    raw.append("x-note", HeaderValue::from_bytes(b"\xc3\xa9").unwrap());
    raw.append("x-note", HeaderValue::from_static("again"));
    let mut secret = HeaderValue::from_static(value);
    secret.set_sensitive(sensitive);
    raw.insert(name, secret);
    let headers = response_headers(&raw);
    assert_eq!(headers.get(name).unwrap(), "REDACTED");
    assert_eq!(headers.get("x-note").unwrap(), "\u{e9}, again");
    raw.append("x-note", HeaderValue::from_bytes(b"\xff").unwrap());
    let latin = response_headers(&raw);
    assert_eq!(latin.get("x-note").unwrap(), "\u{c3}\u{a9}, again, \u{ff}");
}

#[test]
fn vertex_sdk_fields_keep_flat_bodies_and_ignore_non_objects() {
    let fields = body_of(br#"{"message":"try later"}"#);
    let mut response = ClassResponse {
        body: fields.clone(),
        provider: Some((ResponseOrigin::Vertex, Box::default())),
        headers: BTreeMap::new(),
        llm_provider: Some("vertex_ai".to_owned()),
        model: None,
    };
    assert_eq!(response.sdk_fields(), None);
    response.provider = Some((ResponseOrigin::Sdk, Box::default()));
    assert_eq!(Json::Object(response.sdk_fields().unwrap().clone()), fields);
    response.body = body_of(br#"{"error":"slow down","param":"ignored"}"#);
    assert_eq!(response.sdk_fields(), None);
    response.body = Json::Text("try later".to_owned());
    assert_eq!(response.sdk_fields(), None);
}

#[rstest]
#[case::text("https://vertex.test/?key=private-value&retry=1")]
#[case::quoted(r#"https://vertex.test/?key="private-value"&retry=1"#)]
#[case::escaped(r#"{"error":{"message":"https://vertex.test/?key=\"private-value\"&retry=1"},"links":["?key\u003dprivate-value"]}"#)]
#[case::json(r#"{"error":{"message":"https://vertex.test/?key=private-value&retry=1"},"links":["?key=private-value"]}"#)]
fn vertex_http_error_masks_keys_before_dispatch(#[case] text: &str) {
    let response = UpstreamResponse {
        status: 503,
        body: text.as_bytes().to_vec(),
        headers: HeaderMap::new(),
    };
    let error = provider_error(&response, ResponseOrigin::Vertex, WireResponse::default());
    assert!(!format!("{error:?}").contains("private-value"));
    let FailureView::Class(raised) = dispatch_view(&error) else {
        panic!("a Vertex HTTP error carries a status");
    };
    assert_eq!(
        raised.message,
        "https://vertex.test/?key=[REDACTED_API_KEY]&retry=1"
    );
    assert_eq!(raised.status, Some(503));
    let Some((ResponseOrigin::Vertex, wire)) = raised.response.unwrap().provider else {
        panic!("the Vertex response lost its origin");
    };
    let bytes = wire.bytes;
    assert!(!String::from_utf8(bytes).unwrap().contains("private-value"));
}

#[test]
fn vertex_wire_request_omits_userinfo_fragment_and_sensitive_query_values() {
    let request = OutboundRequest {
        method: Method::POST,
        url: Url::parse("https://user:pass@vertex.test:8443/path?key=first&retry=1&key=second&access%5Ftoken=token-value#private").unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Empty,
        deadline: Duration::ZERO,
    };
    let wire = WireResponse::from(&request);
    assert_eq!(
        wire.url,
        "https://vertex.test:8443/path?key=[REDACTED_API_KEY]&retry=1&key=[REDACTED_API_KEY]&access%5Ftoken=*****"
    );
}

#[test]
fn vertex_unmodified_error_content_keeps_binary_data() {
    let body = b"invalid byte: \xff";
    assert_eq!(masked_content(body).as_slice(), body);
}

#[rstest]
#[case::camel_case("apiKey")]
#[case::access("accessToken")]
#[case::bearer("bearerToken")]
#[case::encoded_access("access%54%6F%6B%65%6E")]
#[case::identity("idToken")]
#[case::custom("deploymentSessionToken")]
#[case::signature("Signature")]
#[case::short_signature("sig")]
#[case::encoded_signature("s%69G")]
#[case::encoded_key("api%4Bey")]
fn vertex_masks_query_credentials_in_debug_and_request_url(#[case] name: &str) {
    let url = format!("https://example.test/jobs?{name}=private-value&retry=1");
    let request = OutboundRequest {
        method: Method::POST,
        url: Url::parse(&url).unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Empty,
        deadline: Duration::ZERO,
    };
    let wire = WireResponse::from(&request);
    assert!(!format!("{wire:?}").contains("private-value"));
    assert_eq!(
        wire.url,
        format!("https://example.test/jobs?{name}=*****&retry=1")
    );
}

#[rstest]
#[case::member(
    r#"{"?key=private-value":"denied"}"#,
    r#"{"?key=[REDACTED_API_KEY]":"denied"}"#
)]
#[case::duplicate(
    r#"{"message":"key=private-value","message":"denied"}"#,
    r#"{"message":"key=[REDACTED_API_KEY]","message":"denied"}"#
)]
#[case::escaped_member(
    r#"{"\u003fkey\u003dprivate-value":[0,true,"\u0041"]}"#,
    r#"{"?key=[REDACTED_API_KEY]":[0,true,"\u0041"]}"#
)]
#[case::escaped_value(
    r#" [ "key\u003dprivate-value", "key=private-value" ] "#,
    r#" [ "key=[REDACTED_API_KEY]", "key=[REDACTED_API_KEY]" ] "#
)]
fn vertex_masks_every_json_string_before_collecting_fields(
    #[case] body: &str,
    #[case] expected: &str,
) {
    assert_eq!(masked_content(body.as_bytes()), expected.as_bytes());
}

#[rstest]
#[case::moved("301 Moved Permanently", "GET")]
#[case::found("302 Found", "GET")]
#[case::see_other("303 See Other", "GET")]
#[case::temporary("307 Temporary Redirect", "POST")]
#[case::permanent("308 Permanent Redirect", "POST")]
#[tokio::test]
async fn vertex_failure_reports_the_final_redirect_request(
    #[case] status: &str,
    #[case] method: &str,
) {
    let path = "/errors/provider?signature=private-value&retry=1";
    let fields = [("location", path), ("set-cookie", "route=job; Path=/")];
    let upstream = serve_each(vec![
        reply(status, &fields, ""),
        reply("403 Forbidden", &[], "denied"),
    ])
    .unwrap();
    let transport = Regional::new(upstream.address);
    let error = tuning(Some("vertex-token"))
        .create(&transport, &vertex_call(None))
        .await
        .unwrap_err();
    assert!(!format!("{error:?}").contains("private-value"));
    let FineTuningDispatchError::Provider {
        status: 403, wire, ..
    } = error
    else {
        panic!("the provider rejection should survive the redirect");
    };
    assert_eq!(wire.method, method);
    assert_eq!(
        wire.url,
        "https://us-central1-aiplatform.googleapis.com/errors/provider?signature=*****&retry=1"
    );
    let requests = upstream.finish().unwrap();
    let [first, last] = requests.as_slice() else {
        panic!("expected the POST and one redirect");
    };
    assert_eq!(last.line, format!("{method} {path} HTTP/1.1"));
    assert_eq!(request_header(last, "cookie"), None);
    let authorization = request_header(last, "authorization");
    assert_eq!(authorization, Some("Bearer vertex-token"));
    if method == "GET" {
        assert!(last.body.is_empty());
    } else {
        assert_eq!(last.body, first.body);
    }
}

#[rstest]
#[case::downgrade("http://vertex.test/error", "HTTPS request to HTTP")]
#[case::userinfo("https://user:pass@vertex.test/error", "user name or password")]
#[case::scheme("ftp://vertex.test/error", "not http or https")]
#[tokio::test]
async fn vertex_forbids_unsafe_redirect_targets(#[case] location: &str, #[case] reason: &str) {
    let upstream = serve(
        reply("303 See Other", &[("location", location)], ""),
        Duration::ZERO,
    )
    .unwrap();
    let transport = Regional::new(upstream.address);
    let error = tuning(Some("vertex-token"))
        .create(&transport, &vertex_call(None))
        .await
        .unwrap_err();
    assert!(error.to_string().contains(reason), "{error}");
    upstream.finish().unwrap();
}

async fn sdk_rejection(dispatch: &CreateDispatch, base: String) -> FineTuningDispatchError {
    let mut call = openai_create();
    call.api_base = base;
    dispatch
        .create(FineTuningCreateTarget::OpenAi(call))
        .await
        .unwrap_err()
}

#[tokio::test]
async fn vertex_shared_transport_strips_signed_urls_from_failed_hops() {
    let refused = RefusedPort::bind().unwrap();
    let next = format!("http://{}/errors?sig=private-value", refused.address);
    let upstream = serve(
        reply("303 See Other", &[("location", &next)], ""),
        Duration::ZERO,
    )
    .unwrap();
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let error = sdk_rejection(&dispatch, format!("http://{}/v1", upstream.address)).await;
    assert!(!error.to_string().contains("private-value"));
    assert!(!format!("{error:?}").contains("private-value"));
    let FineTuningDispatchError::Transport { source } = error else {
        panic!("the redirect should have reached a refused port");
    };
    let TransportError::Connect(cause) = *source else {
        panic!("the typed connection failure should be preserved");
    };
    assert!(cause.is_connect());
    assert_eq!(cause.url(), None);
    upstream.finish().unwrap();
}

#[rstest]
#[case::identity(
    r#"{"error":{"idToken":"private-value"}}"#,
    r#"{"error":{"idToken":"REDACTED"}}"#
)]
#[case::bearer(
    r#"{"error":{"bearerToken":"private-value"}}"#,
    r#"{"error":{"bearerToken":"REDACTED"}}"#
)]
#[case::compound(
    r#"{"nested":[{"serviceAccount\u0054\u006f\u006b\u0065\u006e":"private-value","requestId":"ok"}]}"#,
    r#"{"nested":[{"serviceAccount\u0054\u006f\u006b\u0065\u006e":"REDACTED","requestId":"ok"}]}"#
)]
#[case::nested(
    r#"{"error":{"api_key":"private-value","message":"bad"}}"#,
    r#"{"error":{"api_key":"REDACTED","message":"bad"}}"#
)]
#[case::duplicate(
    r#"{"api_key":"private-value","api_key":"private-value"}"#,
    r#"{"api_key":"REDACTED","api_key":"REDACTED"}"#
)]
#[case::escaped(
    r#"{"errors":[{"api\u005fkey" : "private-value"}]}"#,
    r#"{"errors":[{"api\u005fkey" : "REDACTED"}]}"#
)]
#[case::composite(
    r#"{"credentials":{"bearer":"private-value"},"apiKey":["private-value"],"sig":123,"retry":2}"#,
    r#"{"credentials":"REDACTED","apiKey":"REDACTED","sig":"REDACTED","retry":2}"#
)]
#[case::mixed_case(
    r#"{"Access-Token":"private-value","message":"api_key"}"#,
    r#"{"Access-Token":"REDACTED","message":"api_key"}"#
)]
fn vertex_masks_sensitive_members_in_dispatch_errors(#[case] input: &str, #[case] expected: &str) {
    let response = UpstreamResponse {
        status: 503,
        body: input.as_bytes().to_vec(),
        headers: HeaderMap::new(),
    };
    let error = provider_error(&response, ResponseOrigin::Vertex, WireResponse::default());
    assert!(!format!("{error:?}").contains("private-value"));
    let FineTuningDispatchError::Provider { wire, body, .. } = error else {
        panic!("the provider rejection must retain its response");
    };
    assert_eq!(wire.bytes, expected.as_bytes());
    assert_eq!(body, body_of(expected.as_bytes()));
}

#[test]
fn vertex_replays_the_vertex_error_content_corpus() {
    let count = fs::read_dir("fuzz/corpus/vertex_error_content")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .inspect(|path| {
            let input = fs::read(path).unwrap();
            let sanitized = masked_content(&input);
            assert!(!String::from_utf8_lossy(&sanitized).contains("private-value"));
        })
        .count();
    assert!(count >= 3_usize);
}

#[test]
fn vertex_plain_text_with_a_prefix_still_masks_a_quoted_key() {
    assert_eq!(
        masked_content(br#"[busy] key="private-value"&retry=1"#),
        b"[busy] key=[REDACTED_API_KEY]&retry=1"
    );
}

#[rstest]
#[case::signature("sig")]
#[case::access("accessToken")]
#[case::id("idToken")]
#[case::bearer("bearerToken")]
#[case::encoded("bearer%54%6F%6B%65%6E")]
fn vertex_shared_error_capture_masks_signed_location_headers(#[case] name: &str) {
    let mut headers = HeaderMap::new();
    let location = format!("/errors?{name}=private-value&next=1");
    headers.insert("location", HeaderValue::try_from(location).unwrap());
    let response = UpstreamResponse {
        status: 503,
        body: Vec::new(),
        headers,
    };
    let error = provider_error(&response, ResponseOrigin::Vertex, WireResponse::default());
    assert!(!format!("{error:?}").contains("private-value"));
    let FineTuningDispatchError::Provider {
        headers: masked, ..
    } = error
    else {
        panic!("expected response headers on the provider error");
    };
    assert_eq!(
        masked.get("location").unwrap(),
        &format!("/errors?{name}=*****&next=1")
    );
}

#[test]
fn vertex_masks_many_repeated_credentials_preserving_each_separator() {
    let count = 20_000_usize;
    let input = "\"api_key\" \t: \n \"private-value\",".repeat(count);
    let expected = "\"api_key\" \t: \n \"REDACTED\",".repeat(count);
    let body = format!(r#"{{{input}"keep":1}}"#);
    let result = format!(r#"{{{expected}"keep":1}}"#);
    assert_eq!(masked_content(body.as_bytes()), result.as_bytes());
}

#[test]
fn vertex_shared_transport_takes_configured_sdk_basic_auth_out_of_the_url() {
    let mut call = openai_create();
    call.api_base = "https://u%73er:p%61ss@provider.test/v1".to_owned();
    let (request, _) = request_for(WireCall::OpenAiCreate(&call), None).unwrap();
    let authorization = request.headers.get("authorization").unwrap();
    assert!(authorization.is_sensitive());
    assert_eq!(authorization, "Basic dXNlcjpwYXNz");
    assert_eq!(
        request.url.as_str(),
        "https://provider.test/v1/fine_tuning/jobs"
    );
    assert!(!format!("{request:?}").contains("dXNlcjpwYXNz"));
}

#[test]
fn vertex_shared_transport_rejects_invalid_configured_credentials() {
    let mut call = openai_create();
    call.api_base = "https://user:%FF@provider.test/v1".to_owned();
    let error = request_for(WireCall::OpenAiCreate(&call), None).unwrap_err();
    assert!(!format!("{error:?}").contains("%FF"));
    assert!(matches!(dispatch_view(&error), FailureView::ValueError(_)));
}

#[tokio::test]
async fn vertex_shared_transport_follows_relative_sdk_redirects_with_basic_auth() {
    let upstream = serve_each(vec![
        reply("303 See Other", &[("location", "/errors/provider")], ""),
        reply("403 Forbidden", &[], "denied"),
    ])
    .unwrap();
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let base = format!("http://user:pass@{}/v1", upstream.address);
    let error = sdk_rejection(&dispatch, base).await;
    assert!(!format!("{error:?}").contains("user:pass"));
    let FineTuningDispatchError::Provider {
        status: 403, wire, ..
    } = error
    else {
        panic!("a relative redirect must reach the provider");
    };
    assert_eq!(
        wire.url,
        format!("http://{}/errors/provider", upstream.address)
    );
    assert_eq!(wire.method, "GET");
    let requests = upstream.finish().unwrap();
    let [first, last] = requests.as_slice() else {
        panic!("expected one redirect");
    };
    let basic = Some("Basic dXNlcjpwYXNz");
    assert_eq!(request_header(first, "authorization"), basic);
    assert_eq!(request_header(last, "authorization"), basic);
    assert_eq!(last.line, "GET /errors/provider HTTP/1.1");
}

#[tokio::test]
async fn vertex_shared_transport_limits_sdk_redirect_cookies_to_one_call() {
    let path = "/errors/provider";
    let fields = [("location", path), ("set-cookie", "route=job; Path=/")];
    let upstream = serve_each(vec![
        reply("303 See Other", &fields, ""),
        reply("403 Forbidden", &[], "denied"),
        reply("303 See Other", &[("location", path)], ""),
        reply("403 Forbidden", &[], "denied"),
    ])
    .unwrap();
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let base = format!("http://{}/v1", upstream.address);
    let first = sdk_rejection(&dispatch, base.clone()).await;
    let second = sdk_rejection(&dispatch, base).await;
    assert!(!format!("{first:?} {second:?}").contains("route=job"));
    let requests = upstream.finish().unwrap();
    let [post, get, retry, redirected] = requests.as_slice() else {
        panic!("expected two POST and GET pairs");
    };
    assert_eq!(request_header(post, "cookie"), None);
    assert_eq!(get.line, "GET /errors/provider HTTP/1.1");
    assert_eq!(request_header(get, "cookie"), Some("route=job"));
    assert_eq!(request_header(retry, "cookie"), None);
    assert_eq!(request_header(redirected, "cookie"), None);
}

#[tokio::test]
async fn vertex_shared_transport_never_sends_sdk_cookies_to_a_different_port() {
    let second = serve(reply("403 Forbidden", &[], "denied"), Duration::ZERO).unwrap();
    let next = format!("http://{}/errors", second.address);
    let fields = [
        ("location", next.as_str()),
        ("set-cookie", "route=job; Path=/"),
    ];
    let first = serve(reply("303 See Other", &fields, ""), Duration::ZERO).unwrap();
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let base = format!("http://user:pass@{}/v1", first.address);
    let error = sdk_rejection(&dispatch, base).await;
    assert!(matches!(
        error,
        FineTuningDispatchError::Provider { status: 403, .. }
    ));
    let post = first.finish().unwrap();
    assert_eq!(
        request_header(&post, "authorization"),
        Some("Basic dXNlcjpwYXNz")
    );
    let redirected = second.finish().unwrap();
    assert_eq!(request_header(&redirected, "cookie"), None);
    assert_eq!(request_header(&redirected, "authorization"), None);
}

#[tokio::test]
async fn vertex_shared_transport_selects_sdk_cookies_by_scope_and_expiry() {
    let first = [
        ("location", "/errors/provider"),
        ("set-cookie", "base=yes; Path=/"),
        ("set-cookie", "secure=hidden; Path=/; Secure"),
        ("set-cookie", "other=hidden; Path=/error"),
        ("set-cookie", "route=job; Path=/errors"),
        ("set-cookie", "wrong=hidden; Domain=example.com; Path=/"),
        ("set-cookie", "port=hidden; Path=/; Port=1"),
    ];
    let second = [
        ("location", "/errors/done"),
        ("set-cookie", "base=no; Path=/; Max-Age=0"),
        ("set-cookie", "route=done; Path=/errors"),
    ];
    let upstream = serve_each(vec![
        reply("303 See Other", &first, ""),
        reply("307 Temporary Redirect", &second, ""),
        reply("403 Forbidden", &[], "denied"),
    ])
    .unwrap();
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let error = sdk_rejection(&dispatch, format!("http://{}/v1", upstream.address)).await;
    assert!(!format!("{error:?}").contains("route="));
    let requests = upstream.finish().unwrap();
    let [_, get, next] = requests.as_slice() else {
        panic!("expected two redirects");
    };
    assert_eq!(request_header(get, "cookie"), Some("route=job; base=yes"));
    assert_eq!(request_header(next, "cookie"), Some("route=done"));
}

#[rstest]
#[case::https(
    "https://provider.test:8443",
    "route=secret; Secure; Port=80,8443; Path=/",
    true
)]
#[case::ipv6("https://[::1]:8443", "route=secret; Port=80; Path=/", true)]
#[case::invalid_port("http://provider.test", "route=secret; Port=bad,80; Path=/", false)]
#[case::default_path("https://provider.test", "route=secret", false)]
#[case::expired("https://provider.test", "route=secret; Max-Age=0; Path=/", false)]
fn vertex_shared_sdk_cookie_header_is_sensitive_and_respects_port_and_path(
    #[case] origin: &str,
    #[case] field: &'static str,
    #[case] allowed: bool,
) {
    let source = Url::parse(&format!("{origin}/fine_tuning/jobs")).unwrap();
    let mut next = OutboundRequest {
        method: Method::GET,
        url: source.join("/errors").unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Empty,
        deadline: Duration::ZERO,
    };
    let mut cookies = RedirectCookies {
        entries: IndexMap::new(),
        now: || OffsetDateTime::UNIX_EPOCH,
    };
    let mut headers = HeaderMap::new();
    headers.insert("set-cookie", HeaderValue::from_static(field));
    cookies.apply(&headers, &source, &mut next).unwrap();
    let sent = next.headers.get("cookie");
    assert_eq!(sent.is_some_and(HeaderValue::is_sensitive), allowed);
    assert_eq!(
        sent.map(HeaderValue::as_bytes),
        allowed.then_some(b"route=secret".as_slice())
    );
    assert!(!format!("{next:?}").contains("route=secret"));
}
