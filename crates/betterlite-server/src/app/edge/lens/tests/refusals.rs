use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_identity::errors::AuthError;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::lens_repository::repository::LensRepository;
use betterlite_logging::clickhouse::clickhouse_logging::context::LensAnalysis;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::LENS_TABLES;
use betterlite_server_mcp::lens_access::state::LensRoutesState;
use betterlite_server_mcp::lens_billing::completion::{BillingError, ChatRunner as _};
use betterlite_server_mcp::lens_billing::internal_request::CHAT_PATH;
use betterlite_server_mcp::lens_billing::key_validation::{KeyResolver, LensKey};
use betterlite_server_mcp::lens_worker_routes::{self, WorkerRoutesState};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::settlement::Ledger;
use super::{ANALYSIS, PEER, analysis_request, identity};
use crate::app::edge::lens::billing::{Identities, refusal};
use crate::app::edge::lens::chat::{COST_HEADER, LoopbackChat};
use crate::app::edge::lens::database::PoolDatabase;
use crate::app::edge::lens::inference;
use crate::app::edge::lens::ports::{RandomIds, SystemClock};
use crate::proxy_router::tests::router_from_config;
use crate::routes::chat::call_hooks::failure::exception_response;
use crate::routes::chat::call_hooks::message_logging::inherited_privacy;
use crate::routes::tests::{empty_config, state_for};

const SLOW_DOWN: &str = r#"{"error":{"message":"slow down","type":"rate_limit_error","param":"model","code":"429","provider_specific_fields":{"retry":{"seconds":7}}}}"#;
const OVER_BUDGET: &str = r#"{"error":{"message":"over the team budget","type":"budget_exceeded","param":null,"code":"400"}}"#;
const BUDGET_DETAIL: &str =
    r#"{"detail":"The analysis key or its owner has reached a budget limit"}"#;
// the sha256 of the worker bearer worker_auth looks up
const WORKER_TOKEN: &str = "worker-token";
const WORKER_DIGEST: &str = "dedd02022dba76562722a9463558e4124c82c5e6a09e925e6b11eec9a7042bf7";
const SETTINGS: &str = r#"{"name":"Nightly","model":"lens-model","context":"Watch the checkout flow","monthly_budget":1000}"#;
const PRICED_CONFIG: &str = "general_settings:\n  master_key: sk-lens-master\nmodel_list:\n  - model_name: lens-model\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: sk-test\n      input_cost_per_token: 0.000001\n      output_cost_per_token: 0.000002\n";

fn refused_reply(status: StatusCode, body: &'static str) -> Response {
    let mut reply = (status, body).into_response();
    let headers = reply.headers_mut();
    headers.insert(header::RETRY_AFTER, "7".parse().unwrap());
    headers.insert("x-litellm-call-id", "call-1".parse().unwrap());
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    headers.insert(header::SET_COOKIE, "unsafe".parse().unwrap());
    reply
}

#[tokio::test]
async fn lens_refusal_keeps_the_proxy_error_and_its_headers() {
    let refused = refusal(refused_reply(StatusCode::TOO_MANY_REQUESTS, SLOW_DOWN)).await;
    assert_eq!(refused.status(), 429);
    assert_eq!(refused.detail(), "slow down");
    let BillingError::Proxy {
        status, exception, ..
    } = refused
    else {
        panic!("a proxy error: {refused:?}");
    };
    assert_eq!(status, 429);
    assert_eq!(exception.message, "slow down");
    assert_eq!(exception.error_type, "rate_limit_error");
    assert_eq!(exception.param.as_deref(), Some("model"));
    assert_eq!(exception.code, "429");
    let retry = exception.provider_specific_fields.get("retry").unwrap();
    assert_eq!(retry.get("seconds").unwrap(), 7_u64);
    let expected = BTreeMap::from([
        ("retry-after".to_owned(), "7".to_owned()),
        ("x-litellm-call-id".to_owned(), "call-1".to_owned()),
    ]);
    assert_eq!(exception.headers, expected);
}

#[rstest]
#[case::code_as_sent(
    r#"{"error":{"message":"m","type":"t","code":"rate_limited"}}"#,
    "rate_limited",
    "t"
)]
#[case::no_code(r#"{"error":{"message":"m","type":"t"}}"#, "503", "t")]
#[case::no_type(r#"{"error":{"message":"m","code":"503"}}"#, "503", "")]
#[tokio::test]
async fn lens_refusal_reads_the_envelope_fields_as_sent(
    #[case] body: &'static str,
    #[case] code: &str,
    #[case] error_type: &str,
) {
    let refused = refusal((StatusCode::SERVICE_UNAVAILABLE, body).into_response()).await;
    let BillingError::Proxy {
        status, exception, ..
    } = refused
    else {
        panic!("a proxy error: {refused:?}");
    };
    assert_eq!(status, 503);
    assert_eq!(exception.code, code);
    assert_eq!(exception.error_type, error_type);
    assert_eq!(exception.param, None);
}

#[tokio::test]
async fn lens_refusal_keeps_a_reply_without_an_envelope_as_text() {
    let refused = refusal((StatusCode::BAD_GATEWAY, "upstream down").into_response()).await;
    assert!(
        matches!(&refused, BillingError::Http { status: 502, detail } if detail == "upstream down"),
        "{refused:?}"
    );
    let unreadable =
        refusal((StatusCode::BAD_GATEWAY, vec![0_u8; 0x0100_0001]).into_response()).await;
    assert_eq!(unreadable.status(), 500);
    assert_eq!(
        unreadable.detail(),
        "the chat response body could not be read"
    );
    assert!(matches!(unreadable, BillingError::Read(_)));
    let invalid = refusal((StatusCode::BAD_GATEWAY, vec![0xff_u8]).into_response()).await;
    assert_eq!(invalid.status(), 500);
    assert_eq!(invalid.detail(), "the chat error body is not UTF-8");
    assert!(matches!(invalid, BillingError::Encoding(_)));
}

async fn chat_refusal(status: StatusCode, body: &'static str) -> BillingError {
    let identities = Arc::new(Identities::default());
    let chat = Router::new().route(
        CHAT_PATH,
        post(move || async move { refused_reply(status, body) }),
    );
    let runner = LoopbackChat {
        chat,
        server: state_for(&empty_config()),
        identities: Arc::clone(&identities),
    };
    let request = analysis_request();
    identities.park(&request, identity("analysis-key"));
    match runner.run(&request, &ANALYSIS).await {
        Ok(_) => panic!("expected the analysis chat to fail"),
        Err(error) => error,
    }
}

#[rstest]
#[case::plain_text(StatusCode::BAD_GATEWAY, "upstream down", 502, "upstream down")]
#[case::not_a_completion(
    StatusCode::OK,
    r#"{"id":1}"#,
    500,
    "the chat response is not a valid completion"
)]
#[tokio::test]
async fn lens_loopback_chat_maps_a_refused_call(
    #[case] status: StatusCode,
    #[case] reply: &'static str,
    #[case] expected_status: u16,
    #[case] expected_detail: &str,
) {
    let refused = chat_refusal(status, reply).await;
    assert_eq!(refused.status(), expected_status);
    assert_eq!(refused.detail(), expected_detail);
    if status.is_success() {
        assert!(matches!(refused, BillingError::Completion(_)));
    } else {
        assert!(matches!(refused, BillingError::Http { .. }));
    }
}

// billing.py turns every chat failure into a ProxyException before its except BudgetExceededError, so no 402 here
#[rstest]
#[case::rate_limited(StatusCode::TOO_MANY_REQUESTS, SLOW_DOWN, 429, "rate_limit_error")]
#[case::over_budget(StatusCode::BAD_REQUEST, OVER_BUDGET, 400, "budget_exceeded")]
#[tokio::test]
async fn lens_loopback_chat_hands_a_refused_call_back_as_the_proxy_error(
    #[case] status: StatusCode,
    #[case] body: &'static str,
    #[case] expected_status: u16,
    #[case] expected_type: &str,
) {
    let refused = chat_refusal(status, body).await;
    let BillingError::Proxy {
        status: mapped,
        exception,
        ..
    } = refused
    else {
        panic!("a proxy error: {refused:?}");
    };
    assert_eq!(mapped, expected_status);
    assert_eq!(exception.error_type, expected_type);
    assert_eq!(
        exception.headers.get("retry-after").map(String::as_str),
        Some("7")
    );
}

struct ActiveKey;

#[async_trait]
impl KeyResolver for ActiveKey {
    async fn resolve(&self, _hashed_token: &str) -> Result<LensKey, AuthError> {
        Ok(LensKey {
            blocked: false,
            is_session_token: false,
            team_id: None,
        })
    }
}

pub(super) struct StoredKey(pub(super) Result<UserAPIKeyAuth, AuthFailure>);

#[async_trait]
impl MasterKeyResolver for StoredKey {
    async fn resolve(&self, _hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        self.0.clone()
    }
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

// the lens and worker rows as JSON, since the server crate does not depend on the Lens model crate
fn stored_lens() -> String {
    let job = format!(
        r#"{{"id":"j1","status":"running","created_at":"2026-01-01T00:00:00Z","start":"2026-01-01T00:00:00Z","end":"2026-01-02T00:00:00Z","settings":{SETTINGS},"revision":1,"worker_id":"w1","lease_until":"2999-01-01T00:00:00Z"}}"#
    );
    format!(
        r#"{{"id":"l1","scope":{{"all_teams":true}},"settings":{SETTINGS},"created_at":"2026-01-01T00:00:00Z","next_run_at":"2026-01-01T00:00:00Z","budget_month":"2026-01","jobs":[{job}]}}"#
    )
}

fn stored_worker() -> String {
    let key_id = "a".repeat(64);
    format!(
        r#"{{"id":"w1","name":"Lens worker","scope":{{"all_teams":true}},"last_seen":"1970-01-01T00:00:00Z","analysis_key_id":"{key_id}"}}"#
    )
}

async fn stored_repository() -> (PostgresFixture, LensRepository<PoolDatabase>) {
    let url = Environment::parse_from(["lens-refusals"])
        .url
        .map(SecretString::from);
    let fixture =
        PostgresFixture::provision_with_statements(url.as_ref(), vec![LENS_TABLES.to_owned()])
            .resolve()
            .await
            .unwrap();
    let manager = Manager::new(fixture.options.config.clone(), NoTls);
    let pool = Pool::builder(manager).max_size(2).build().unwrap();
    let repository = LensRepository {
        database: PoolDatabase { pool },
    };
    repository
        .create(serde_json::from_str(&stored_lens()).unwrap())
        .await
        .unwrap();
    let worker = serde_json::from_str(&stored_worker()).unwrap();
    repository
        .save_worker(&worker, Some(WORKER_DIGEST))
        .await
        .unwrap();
    (fixture, repository)
}

// the worker routes over a Postgres Lens schema, the analysis key answered by the given resolver and the chat route stubbed
async fn worker_application(
    key: Result<UserAPIKeyAuth, AuthFailure>,
    chat: Router,
    config_text: &str,
) -> (PostgresFixture, Router) {
    let (fixture, repository) = stored_repository().await;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(config_text)
    .unwrap();
    let mut server = state_for(&config);
    let slot = Arc::get_mut(&mut server).unwrap();
    slot.auth_key_validation.has_database = true;
    if config.sections.current_spend.fail_closed_budget_enforcement {
        let spent = Decimal::new(9, 0);
        slot.virtual_key_auth.internal_admission = Some(Arc::new(Ledger(Mutex::new(spent))));
    }
    let resolver: Arc<dyn MasterKeyResolver> = Arc::new(StoredKey(key));
    *slot.master_database_auth.resolver.lock().unwrap() = Some(resolver);
    assert!(
        server
            .shared
            .router
            .install(router_from_config(&config, false))
    );
    let routes = LensRoutesState {
        repository: Some(Arc::new(repository)),
        storage: None,
        models: None,
        keys: Arc::new(ActiveKey),
        clock: Arc::new(SystemClock),
        ids: Arc::new(RandomIds {
            rng: Mutex::new(StdRng::seed_from_u64(3)),
        }),
    };
    let calls = server.chat_calls().unwrap();
    let inference = inference(&server, &routes, chat, Arc::clone(&calls.counter));
    let application = lens_worker_routes::router(WorkerRoutesState { routes, inference });
    (fixture, application)
}

async fn model_call(application: Router) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/lens/worker/l1/j1/model")
        .extension(ConnectInfo(PEER))
        .header(header::AUTHORIZATION, format!("Bearer {WORKER_TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"prompt":"Summarize","purpose":"cluster"}"#))
        .unwrap();
    let response = application.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, String::from_utf8(body.to_vec()).unwrap())
}

fn analysis_key() -> UserAPIKeyAuth {
    let fields = BTreeMap::from([
        ("token".to_owned(), JsonData::String("a".repeat(64))),
        ("user_id".to_owned(), JsonData::String("user-1".to_owned())),
    ]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

#[tokio::test]
async fn lens_worker_model_returns_the_private_chat_answer_and_billed_cost() {
    const REPLY: &str = r#"{"id":"chatcmpl-lens","object":"chat.completion","created":1,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"summary"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":20,"total_tokens":30}}"#;
    let chat = Router::new().route(
        CHAT_PATH,
        post(|| async {
            assert!(inherited_privacy());
            assert!(LensAnalysis::default().is_lens_analysis());
            ([(COST_HEADER, "0.000225")], REPLY)
        }),
    );
    let (fixture, application) = worker_application(Ok(analysis_key()), chat, PRICED_CONFIG).await;
    let (status, _headers, body) = model_call(application).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, r#"{"content":"summary","cost":0.000225}"#);
    assert!(!inherited_privacy());
    assert!(!LensAnalysis::default().is_lens_analysis());
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn lens_worker_model_answers_a_provider_429_as_the_proxy_error() {
    let chat = Router::new().route(
        CHAT_PATH,
        post(|| async { refused_reply(StatusCode::TOO_MANY_REQUESTS, SLOW_DOWN) }),
    );
    let (fixture, application) = worker_application(Ok(analysis_key()), chat, PRICED_CONFIG).await;
    let (status, headers, body) = model_call(application).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body, SLOW_DOWN);
    assert_eq!(headers.get(header::RETRY_AFTER).unwrap(), "7");
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "call-1");
    assert!(!headers.contains_key(header::SET_COOKIE));
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    let length = headers
        .get(header::CONTENT_LENGTH)
        .map(|value| value.to_str().unwrap().to_owned());
    assert_eq!(length, Some(body.len().to_string()));
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::over_budget(
    AuthFailure::BudgetExceeded {
        message: "Budget has been exceeded".to_owned(),
        status_code: Some(400),
        llm_provider: String::new(),
    },
    StatusCode::PAYMENT_REQUIRED,
    BUDGET_DETAIL
)]
#[case::invalid_key(
    AuthFailure::Http {
        detail: "invalid virtual key".to_owned(),
        param: None,
        status_code: 401,
        invalid_virtual_key: true,
    },
    StatusCode::UNAUTHORIZED,
    r#"{"error":{"message":"invalid virtual key","type":"auth_error","param":"None","code":"401"}}"#
)]
#[tokio::test]
async fn lens_worker_model_answers_a_refused_analysis_key_as_litellm_does(
    #[case] failure: AuthFailure,
    #[case] expected: StatusCode,
    #[case] expected_body: &str,
) {
    let chat = Router::new().route(CHAT_PATH, post(|| async { StatusCode::OK }));
    let (fixture, application) = worker_application(Err(failure), chat, PRICED_CONFIG).await;
    let (status, _headers, body) = model_call(application).await;
    assert_eq!(status, expected, "{body}");
    assert_eq!(body, expected_body);
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::address(
    "allowed_ips: [10.9.9.9]",
    r#"{"detail":"Access forbidden: IP address 10.1.2.3 not allowed."}"#
)]
#[case::route(
    "allowed_routes: [/health]",
    r#"{"detail":"Access forbidden: Route /v1/chat/completions not allowed"}"#
)]
#[tokio::test]
async fn lens_worker_preflight_denial_returns_http_detail(
    #[case] policy: &str,
    #[case] expected: &str,
) {
    let config = PRICED_CONFIG.replace("model_list:", &format!("  {policy}\nmodel_list:"));
    let (fixture, application) =
        worker_application(Ok(analysis_key()), Router::new(), &config).await;
    let (status, _headers, body) = model_call(application).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, expected);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn lens_oversized_internal_chat_preserves_the_preflight_proxy_error() {
    // The short worker prompt fits. Adding the system message takes the internal request over the limit.
    let config = PRICED_CONFIG.replace("model_list:", "  max_request_size_mb: 0.0001\nmodel_list:");
    let (fixture, application) =
        worker_application(Ok(analysis_key()), Router::new(), &config).await;
    let (status, _headers, body) = model_call(application).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.starts_with(r#"{"error":{"message":"Request size is too large. Request size is "#),
        "{body}"
    );
    assert!(body.ends_with(r#" MB. Max size is 0.0001 MB","type":"bad_request_error","param":"content-length","code":"400"}}"#), "{body}");
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::enabled(true)]
#[case::disabled(false)]
#[tokio::test]
async fn lens_worker_preserves_configured_call_id_on_rate_limit(#[case] enabled: bool) {
    let chat = Router::new().route(
        CHAT_PATH,
        post(move || async move {
            let refused = refusal(refused_reply(StatusCode::TOO_MANY_REQUESTS, SLOW_DOWN)).await;
            let BillingError::Proxy { exception, .. } = refused else {
                panic!("expected a proxy refusal");
            };
            exception_response(&exception, Some("call-1"), enabled)
        }),
    );
    let (fixture, application) = worker_application(Ok(analysis_key()), chat, PRICED_CONFIG).await;
    let (status, headers, body) = model_call(application).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "call-1");
    assert_eq!(
        body.contains(r#""litellm_call_id":"call-1""#),
        enabled,
        "{body}"
    );
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn lens_worker_preserves_strict_reservation_rejection_after_key_validation() {
    let config = PRICED_CONFIG.replace(
        "model_list:",
        "  fail_closed_budget_enforcement: true\nmodel_list:",
    );
    let (fixture, application) =
        worker_application(Ok(analysis_key()), Router::new(), &config).await;
    let (status, _headers, body) = model_call(application).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body,
        r#"{"error":{"message":"Budget has been exceeded! Key=demo Current cost: 9.0, Estimated request cost: 2.5, Max budget: 10","type":"budget_exceeded","param":null,"code":"422"}}"#
    );
    fixture.close_async().await.unwrap();
}
