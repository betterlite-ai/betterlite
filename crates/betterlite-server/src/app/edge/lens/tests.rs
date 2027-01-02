#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{Extensions, Method, Request, StatusCode, header};
use axum::middleware::from_fn;
use axum::routing::{get, post};
use betterlite_auth::auth_identity::errors::AuthError;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::identity_store::error::IdentityStoreError;
use betterlite_auth::reservation_cost::ModelInfoSource as _;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::trusted_network::request::{NetworkRequest, get_mcp_client_ip};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::lens_repository::database::{Database as _, DatabaseError};
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_logging::otel::plumbing::context::context_slots::RequestTraceContext;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::model_info::RouterModelInfoLookup as _;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::middleware::budget_release::ReservationReleaser;
use betterlite_server_base::middleware::request_root_paths::RequestRootPath;
use betterlite_server_mcp::lens_access::state::{
    Clock as RoutesClock, IdSource as _, ModelNames as _,
};
use betterlite_server_mcp::lens_billing::completion::{
    BillingError, ChatRunner as _, InternalAuthorizer as _, OutboundError, ReservationRelease as _,
};
use betterlite_server_mcp::lens_billing::internal_request::{
    CHAT_PATH, ClientIp as _, Incoming, InternalRequest, MessagePrivacy, build_request,
};
use betterlite_server_mcp::lens_billing::key_validation::{KeyResolver as _, LensKey};
use betterlite_server_mcp::lens_inference::charge::{CostCalculator as _, CostError, CustomRates};
use betterlite_server_mcp::lens_inference::ports::{Clock as InferenceClock, ModelCatalog as _};
use betterlite_server_mcp::lens_inference::quote::{Deployment, DeploymentParams};
use betterlite_server_mcp::lens_inference::request_body::{AnalysisBody, RequestIds};
use chrono::Utc;
use deadpool_postgres::{Manager, Pool, PoolError};
use futures_util::stream;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::time::sleep;
use tokio_postgres::{Config as PostgresConfig, NoTls};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::billing::{BudgetRelease, Identities, JobAuthorizer, PendingChat, TrustedClientIp};
use super::chat::{COST_HEADER, LoopbackChat, header_map, outbound};
use super::database::PoolDatabase;
use super::keys::{StoreKeys, lens_key, store_error};
use super::ports::{ProviderCosts, RandomIds, RouterModels, RouterPrices, SystemClock, deployment};
use super::worker_call::{WORKER_DEADLINE, WorkerCall, bound_worker_call};
use crate::app::inference::native_compaction::request::executor_for;
use crate::app::inference::native_compaction::target::LoopbackTarget;
use crate::passthrough_runtime::cost::slot_costs::SlotCosts;
use crate::proxy_router::tests::{
    TEAM_PUBLIC, install_team_deployments, load_config, router_from_config,
};
use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::tests::{empty_config, router, state_for};
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;
use crate::virtual_key_auth::internal_job::Authorized;

mod ambient;
mod privacy;
mod refusals;
mod settlement;
mod spend;

const MASTER_AUTHORIZATION: &str = "Bearer sk-lens-master";
const WORKER_AUTHORIZATION: &str = "Bearer lw-not-a-stored-token";
// the team install_team_deployments gives its team rows
const TEAM_ID: &str = "team-a";
const HASHED: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
const NO_DATABASE: &str = r#"{"detail":"Lens needs a connected Postgres database"}"#;
const COMPLETION: &str = r#"{"id":"chatcmpl-lens","object":"chat.completion","created":1,"model":"gpt-4o","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":20,"total_tokens":30}}"#;
const UNCACHED_COMPLETION: &str = r#"{"id":"chatcmpl-lens","object":"chat.completion","created":1,"model":"gpt-4o","choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":20,"total_tokens":1020}}"#;
const CACHED_COMPLETION: &str = r#"{"id":"chatcmpl-lens","object":"chat.completion","created":1,"model":"gpt-4o","choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":20,"total_tokens":1020,"prompt_tokens_details":{"cached_tokens":800}}}"#;
const PEER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3)), 4000);
const ANALYSIS: AnalysisBody<'static> = AnalysisBody::new(
    "gpt-4o",
    "summarize the run",
    RequestIds {
        lens_id: "lens-1",
        run_id: "run-1",
        worker_id: "worker-1",
        team_id: None,
    },
);

fn keyed_server() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-lens-master\n")
    .unwrap();
    state_for(&config)
}

async fn answer(
    application: Router,
    method: Method,
    path: &str,
    authorization: Option<&str>,
) -> (StatusCode, String) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(value) = authorization {
        request = request.header(header::AUTHORIZATION, value);
    }
    let response = application
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

fn analysis_request() -> InternalRequest {
    let incoming = Incoming {
        scheme: None,
        client: Some(PEER),
        x_forwarded_for: None,
        x_forwarded_proto: None,
        host: None,
        privacy: MessagePrivacy::default(),
    };
    let client_ip = TrustedClientIp {
        settings: Arc::new(TrustedNetworkSettings::default()),
    };
    build_request(&ANALYSIS, &incoming, &client_ip).unwrap()
}

fn identity(alias: &str) -> PendingChat {
    let fields = BTreeMap::from([("key_alias".to_owned(), JsonData::String(alias.to_owned()))]);
    PendingChat {
        authorized: Authorized {
            token: UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap(),
            principal: None,
            reservation: None,
        },
        trace: RequestTraceContext::default(),
    }
}

fn provider_costs(server: &Arc<ServerState>) -> ProviderCosts {
    let calls = server.chat_calls().unwrap();
    ProviderCosts {
        costs: SlotCosts {
            server: Arc::clone(server),
            counter: Arc::new(TokenizerCounter {
                counter: Arc::clone(&calls.counter),
            }),
        },
    }
}

#[rstest]
#[case::list(Method::GET, "/lens")]
#[case::create(Method::POST, "/lens")]
#[case::availability(Method::GET, "/lens/activity/available")]
#[case::agents(Method::GET, "/lens/agents")]
#[case::preview(Method::POST, "/lens/preview/sample")]
#[case::register(Method::POST, "/lens/workers/register")]
#[case::billing_key(Method::PUT, "/lens/workers/worker-1/billing-key")]
#[case::revoke(Method::DELETE, "/lens/workers/worker-1")]
#[case::update(Method::PUT, "/lens/lens-1")]
#[case::read(Method::GET, "/lens/lens-1")]
#[case::runs(Method::GET, "/lens/lens-1/runs")]
#[case::run(Method::POST, "/lens/lens-1/runs")]
#[case::run_detail(Method::GET, "/lens/lens-1/runs/job-1")]
#[case::cancel(Method::POST, "/lens/lens-1/cancel")]
#[case::finding(Method::PATCH, "/lens/lens-1/findings/finding-1")]
#[case::evidence(Method::GET, "/lens/lens-1/executions/execution-1")]
#[tokio::test]
async fn lens_admin_paths_sit_inside_the_key_layer(#[case] method: Method, #[case] path: &str) {
    let application = router(keyed_server(), Router::new(), Router::new());
    let (refused, _) = answer(application.clone(), method.clone(), path, None).await;
    assert_eq!(refused, StatusCode::UNAUTHORIZED);
    let (admitted, body) = answer(application, method, path, Some(MASTER_AUTHORIZATION)).await;
    assert_ne!(admitted, StatusCode::UNAUTHORIZED, "{body}");
    assert_ne!(admitted, StatusCode::NOT_FOUND, "{body}");
}

#[rstest]
#[case::claim(Method::POST, "/lens/worker/claim")]
#[case::progress(Method::POST, "/lens/worker/lens-1/job-1/progress")]
#[case::heartbeat(Method::POST, "/lens/worker/lens-1/job-1/heartbeat")]
#[case::sample(Method::GET, "/lens/worker/lens-1/job-1/sample")]
#[case::content(Method::GET, "/lens/worker/lens-1/job-1/content")]
#[case::model(Method::POST, "/lens/worker/lens-1/job-1/model")]
#[case::result(Method::POST, "/lens/worker/lens-1/job-1/result")]
#[tokio::test]
async fn lens_worker_paths_answer_worker_auth_outside_the_key_layer(
    #[case] method: Method,
    #[case] path: &str,
) {
    let application = router(keyed_server(), Router::new(), Router::new());
    let (refused, refusal) = answer(application.clone(), method.clone(), path, None).await;
    assert_eq!(refused, StatusCode::UNAUTHORIZED);
    assert_eq!(refusal, r#"{"detail":"Not authenticated"}"#);
    // a worker token is not the master key, so the key layer would refuse it with its own 401
    let (status, body) = answer(application, method, path, Some(WORKER_AUTHORIZATION)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, NO_DATABASE);
}

#[tokio::test]
async fn lens_admin_create_sees_a_router_installed_after_mount() {
    let server = keyed_server();
    let application = router(Arc::clone(&server), Router::new(), Router::new());
    let request = || {
        Request::post("/lens")
            .header(header::AUTHORIZATION, MASTER_AUTHORIZATION)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"name":"Review","model":"chat","context":"Watch the checkout flow"}"#,
            ))
            .unwrap()
    };
    let missing = application.clone().oneshot(request()).await.unwrap();
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(missing.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        body,
        r#"{"detail":"Choose a model configured on this LiteLLM instance"}"#
    );
    assert!(
        server
            .shared
            .router
            .install(router_from_config(&load_config(), false))
    );
    let admitted = application.oneshot(request()).await.unwrap();
    assert_eq!(admitted.status(), StatusCode::SERVICE_UNAVAILABLE);
    let detail = to_bytes(admitted.into_body(), usize::MAX).await.unwrap();
    assert_eq!(detail, NO_DATABASE);
}

#[test]
fn lens_router_models_answer_empty_until_a_router_is_installed() {
    let state = state_for(&empty_config());
    let models = RouterModels {
        router: Arc::clone(&state.shared.router),
    };
    assert!(models.get_model_names(None).is_empty());
    assert!(!models.configured());
    assert!(models.deployments("chat", None).is_empty());
    let router = router_from_config(&load_config(), false);
    install_team_deployments(&router);
    assert!(state.shared.router.install(router));
    let names = models.get_model_names(None);
    assert!(names.iter().any(|name| name == "chat"));
    assert!(!names.iter().any(|name| name == TEAM_PUBLIC));
    let team_names = models.get_model_names(Some(TEAM_ID));
    assert!(team_names.iter().any(|name| name == TEAM_PUBLIC));
    assert!(models.configured());
    let expected = ["openai/gpt-4o", "azure/gpt-4o"].map(|model| Deployment {
        litellm_params: DeploymentParams {
            model: model.to_owned(),
            input_cost_per_token: None,
            output_cost_per_token: None,
        },
    });
    assert_eq!(models.deployments("chat", None), expected.to_vec());
    assert!(!models.deployments(TEAM_PUBLIC, Some(TEAM_ID)).is_empty());
}

#[test]
fn lens_router_models_refuse_a_catalog_with_an_undecodable_deployment() {
    let state = state_for(&empty_config());
    let models = RouterModels {
        router: Arc::clone(&state.shared.router),
    };
    let router = router_from_config(&load_config(), false);
    let mut litellm_params = JsonObject::new();
    litellm_params.insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    litellm_params.insert(
        "input_cost_per_token".to_owned(),
        Json::Text("not-a-number".to_owned()),
    );
    let broken = DeploymentSpec {
        model_name: "chat".to_owned(),
        litellm_params,
        model_info: JsonObject::from([("id".to_owned(), Json::Text("bad-deployment".to_owned()))]),
        extra: JsonObject::new(),
    };
    let invalid = deployment(&broken).unwrap_err();
    assert_eq!(invalid.id, "bad-deployment");
    assert!(invalid.source.is_data());
    assert!(invalid.to_string().contains("bad-deployment"));
    let mut catalog = (*router.catalog_snapshot()).clone();
    catalog.index_patterns(&broken).unwrap();
    catalog.push(broken);
    *router.catalog.write().unwrap() = Arc::new(catalog);
    assert!(state.shared.router.install(router));
    assert!(models.configured());
    assert!(models.deployments("chat", None).is_empty());
}

#[test]
fn lens_deployment_params_leave_out_a_deployment_without_a_model() {
    let mut litellm_params = JsonObject::new();
    litellm_params.insert(
        "api_base".to_owned(),
        Json::Text("https://broken.example".to_owned()),
    );
    let mut spec = DeploymentSpec {
        model_name: "broken".to_owned(),
        litellm_params,
        model_info: JsonObject::new(),
        extra: JsonObject::new(),
    };
    assert!(deployment(&spec).unwrap_err().source.is_data());
    spec.litellm_params
        .insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    let params = DeploymentParams {
        model: "openai/gpt-4o".to_owned(),
        input_cost_per_token: None,
        output_cost_per_token: None,
    };
    assert_eq!(
        deployment(&spec).unwrap(),
        Deployment {
            litellm_params: params
        }
    );
}

#[test]
fn lens_router_prices_read_the_installed_cost_map() {
    let state = state_for(&empty_config());
    let prices = RouterPrices {
        router: Arc::clone(&state.shared.router),
    };
    assert_eq!(format!("{prices:?}"), "RouterPrices { has_router: false }");
    assert_eq!(prices.get_model_info("gpt-4o").unwrap(), None);
    assert!(
        state
            .shared
            .router
            .install(router_from_config(&load_config(), false))
    );
    let installed = state.shared.router.get().unwrap();
    assert_eq!(format!("{prices:?}"), "RouterPrices { has_router: true }");
    let published = prices.get_model_info("gpt-4o").unwrap();
    assert!(published.is_some());
    assert_eq!(published, installed.model_info("gpt-4o", None));
}

#[test]
fn lens_provider_costs_price_cached_tokens_through_the_cost_service() {
    let costs = provider_costs(&state_for(&empty_config()));
    let uncached: ChatResponse = serde_json::from_str(UNCACHED_COMPLETION).unwrap();
    let cached: ChatResponse = serde_json::from_str(CACHED_COMPLETION).unwrap();
    let full = costs.completion_cost(&uncached, None).unwrap();
    let discounted = costs.completion_cost(&cached, None).unwrap();
    assert!(discounted > Decimal::ZERO, "charged: {discounted}");
    assert!(discounted < full, "cached {discounted} against {full}");
    let mut tiered = uncached.clone();
    tiered.model = "gpt-4.1".to_owned();
    let base = costs.completion_cost(&tiered, None).unwrap();
    tiered.service_tier = Some("priority".to_owned());
    let priority = costs.completion_cost(&tiered, None).unwrap();
    assert!(priority > base, "priority {priority} against {base}");
    let mut unmapped = uncached;
    unmapped.model = "not-a-mapped-model".to_owned();
    assert!(matches!(
        costs.completion_cost(&unmapped, None),
        Err(CostError::Unavailable)
    ));
}

#[test]
fn lens_provider_costs_charge_custom_rates_per_token() {
    let prices = provider_costs(&state_for(&empty_config()));
    let rates = CustomRates {
        model: "gpt-4o",
        input_cost_per_token: Decimal::new(5, 1),
        output_cost_per_token: Decimal::new(25, 2),
    };
    let response: ChatResponse = serde_json::from_str(COMPLETION).unwrap();
    // 10 prompt tokens at 0.5 and 20 completion tokens at 0.25
    assert_eq!(
        prices.completion_cost(&response, Some(&rates)).unwrap(),
        Decimal::new(10, 0)
    );
}

#[test]
fn lens_system_clock_reads_the_current_utc_time() {
    let before = Utc::now();
    let routes = RoutesClock::now(&SystemClock);
    let inference = InferenceClock::now(&SystemClock);
    let after = Utc::now();
    assert!(before <= routes);
    assert!(routes <= inference);
    assert!(inference <= after);
}

#[test]
fn lens_random_ids_are_uuid_text_and_fresh_bytes() {
    let ids = RandomIds {
        rng: Mutex::new(StdRng::seed_from_u64(7)),
    };
    let id = ids.new_id();
    assert_eq!(Uuid::parse_str(&id).unwrap().get_version_num(), 4);
    assert_ne!(ids.new_id(), id);
    let first = ids.random_bytes(32);
    assert_eq!(first.len(), 32);
    assert_ne!(ids.random_bytes(32), first);
    assert!(ids.random_bytes(0).is_empty());
}

#[test]
fn lens_identities_hand_each_request_its_own_key() {
    let identities = Identities::default();
    let first = analysis_request();
    let second = analysis_request();
    identities.park(&first, identity("first-key"));
    identities.park(&second, identity("second-key"));
    let taken = identities.take(&second).unwrap();
    assert!(
        serde_json::to_string(&taken.authorized.token)
            .unwrap()
            .contains("second-key")
    );
    assert!(identities.take(&second).is_none());
    let kept = identities.take(&first).unwrap();
    assert!(
        serde_json::to_string(&kept.authorized.token)
            .unwrap()
            .contains("first-key")
    );
    assert!(identities.take(&first).is_none());
}

#[test]
fn lens_identities_drop_a_request_that_ended_before_its_chat_call() {
    let identities = Identities::default();
    let ended = analysis_request();
    identities.park(&ended, identity("ended-key"));
    drop(ended);
    let live = analysis_request();
    identities.park(&live, identity("live-key"));
    assert_eq!(identities.held.lock().unwrap().len(), 1);
    assert!(identities.take(&live).is_some());
}

#[tokio::test]
async fn lens_outbound_call_carries_the_request_headers_body_and_peer() {
    let mut request = analysis_request();
    request.headers.push(("x-lens".to_owned(), "a".to_owned()));
    request.headers.push(("x-lens".to_owned(), "b".to_owned()));
    let headers = header_map(&request).unwrap();
    assert_eq!(headers.len(), 3);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    assert_eq!(
        headers.get_all("x-lens").iter().collect::<Vec<_>>(),
        ["a", "b"]
    );
    *request.privacy.0.lock().unwrap() = PrivacyContext {
        message_logging_disabled: true,
    };
    let call = outbound(&request).unwrap();
    assert_eq!(call.method(), Method::POST);
    assert_eq!(call.uri().path(), CHAT_PATH);
    assert_eq!(call.headers(), &headers);
    let connected = call.extensions().get::<ConnectInfo<SocketAddr>>();
    assert_eq!(connected.map(|info| info.0), Some(PEER));
    assert_eq!(
        call.extensions().get::<PrivacyContext>(),
        Some(&PrivacyContext {
            message_logging_disabled: true
        })
    );
    let body = to_bytes(call.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.to_vec(), request.body);
    request.client = Some(("not-an-address".to_owned(), 1_u16));
    let unaddressed = outbound(&request).unwrap();
    assert!(
        unaddressed
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .is_none()
    );
}

#[test]
fn lens_outbound_call_refuses_a_header_it_cannot_send() {
    let mut named = analysis_request();
    named
        .headers
        .push(("bad header".to_owned(), "c".to_owned()));
    let refused = header_map(&named).unwrap_err();
    assert!(matches!(refused, OutboundError::Name { .. }));
    assert!(refused.to_string().contains("bad header"));
    assert!(matches!(outbound(&named), Err(OutboundError::Name { .. })));
    let mut valued = analysis_request();
    valued
        .headers
        .push(("x-secret".to_owned(), "sk-live\n".to_owned()));
    let unsendable = header_map(&valued).unwrap_err();
    assert!(matches!(unsendable, OutboundError::Value { .. }));
    let message = unsendable.to_string();
    assert!(message.contains("x-secret"), "{message}");
    assert!(!message.contains("sk-live"), "{message}");
    let billed = BillingError::from(unsendable);
    assert_eq!(billed.status(), 500);
    assert!(matches!(
        billed,
        BillingError::Outbound(OutboundError::Value { .. })
    ));
}

#[derive(Default)]
struct SeenCall {
    peer: Option<SocketAddr>,
    key: String,
    body: Vec<u8>,
    served: bool,
    privacy: Option<PrivacyContext>,
    principal: bool,
}

async fn recorded_chat(
    State(seen): State<Arc<Mutex<SeenCall>>>,
    extensions: Extensions,
    body: Bytes,
) -> ([(&'static str, &'static str); 1], &'static str) {
    let mut call = seen.lock().unwrap();
    call.peer = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0);
    call.key = serde_json::to_string(extensions.get::<UserAPIKeyAuth>().unwrap()).unwrap();
    call.body = body.to_vec();
    call.served = extensions.get::<Arc<ServerState>>().is_some();
    call.privacy = extensions.get::<PrivacyContext>().copied();
    call.principal = extensions.get::<AuthContext>().is_some();
    ([(COST_HEADER, "0.000225")], COMPLETION)
}

async fn compaction_chat(
    State(seen): State<Arc<Mutex<Option<String>>>>,
    request: Request<Body>,
) -> ([(&'static str, &'static str); 1], &'static str) {
    let (parts, _body) = request.into_parts();
    *seen.lock().unwrap() = executor_for(&parts).map(|executor| executor.root_path);
    ([(COST_HEADER, "0.000225")], COMPLETION)
}

#[tokio::test]
async fn lens_loopback_chat_runs_the_parked_identity_through_the_chat_route() {
    let seen = Arc::new(Mutex::new(SeenCall::default()));
    let identities = Arc::new(Identities::default());
    let chat = Router::new()
        .route(CHAT_PATH, post(recorded_chat))
        .with_state(Arc::clone(&seen));
    let runner = LoopbackChat {
        chat,
        server: state_for(&empty_config()),
        identities: Arc::clone(&identities),
    };
    let request = analysis_request();
    let unparked = runner.run(&request, &ANALYSIS).await.err();
    assert!(matches!(
        unparked,
        Some(BillingError::Http { status: 401, .. })
    ));
    identities.park(&request, identity("analysis-key"));
    *request.privacy.0.lock().unwrap() = PrivacyContext {
        message_logging_disabled: true,
    };
    let answered = runner.run(&request, &ANALYSIS).await.unwrap();
    let expected: ChatResponse = serde_json::from_str(COMPLETION).unwrap();
    assert_eq!(answered.response, expected);
    assert_eq!(answered.billed_cost.as_deref(), Some("0.000225"));
    let call = seen.lock().unwrap();
    assert_eq!(call.peer, Some(PEER));
    assert!(call.key.contains("analysis-key"));
    assert_eq!(call.body, request.body);
    assert!(call.served);
    assert_eq!(
        call.privacy,
        Some(PrivacyContext {
            message_logging_disabled: true
        })
    );
    // the parked identity carries no principal, as a recovered token does, so the runner projects one
    assert!(call.principal);
    assert!(identities.take(&request).is_none());
}

#[tokio::test]
async fn lens_loopback_chat_hands_the_worker_compaction_target_to_the_chat_call() {
    let seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let identities = Arc::new(Identities::default());
    let chat = Router::new()
        .route(CHAT_PATH, post(compaction_chat))
        .with_state(Arc::clone(&seen));
    let runner = LoopbackChat {
        chat,
        server: state_for(&empty_config()),
        identities: Arc::clone(&identities),
    };
    let bare = analysis_request();
    identities.park(&bare, identity("analysis-key"));
    runner.run(&bare, &ANALYSIS).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), None);
    let worker = WorkerCall {
        target: Some(Arc::new(LoopbackTarget {
            app: Router::new(),
            scalar_root: String::new(),
        })),
        root_path: Some(RequestRootPath("/lens-root".to_owned())),
    };
    let request = analysis_request();
    identities.park(&request, identity("analysis-key"));
    runner
        .run(&request, &ANALYSIS)
        .with_context(Context::current_with_value(worker))
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().as_deref(), Some("/lens-root"));
}

async fn slow_route(Path(seconds): Path<u64>) -> StatusCode {
    sleep(Duration::from_secs(seconds)).await;
    StatusCode::OK
}

async fn worker_context() -> String {
    Context::map_current(|context| {
        context
            .get::<WorkerCall>()
            .map_or_else(String::new, |call| {
                let root = call
                    .root_path
                    .as_ref()
                    .map_or("", |root_path| root_path.0.as_str());
                format!("{root} {}", call.target.is_some())
            })
    })
}

fn deadline_routes() -> Router {
    Router::new()
        .route("/slow/{seconds}", get(slow_route))
        .route(
            "/stall",
            post(|body: Bytes| async move { body.len().to_string() }),
        )
        .route("/context", get(worker_context))
        .layer(from_fn(bound_worker_call))
}

// the analysis call may take LiteLLM's 120 s, so a route that answers in 121 s still gets through
#[rstest]
#[case::past_the_analysis_timeout(121, StatusCode::OK)]
#[case::past_the_deadline(151, StatusCode::REQUEST_TIMEOUT)]
#[tokio::test(start_paused = true)]
async fn lens_worker_call_bounds_each_worker_request(
    #[case] seconds: u64,
    #[case] expected: StatusCode,
) {
    assert_eq!(WORKER_DEADLINE, Duration::from_secs(150));
    let (status, _) = answer(
        deadline_routes(),
        Method::GET,
        &format!("/slow/{seconds}"),
        None,
    )
    .await;
    assert_eq!(status, expected);
}

#[tokio::test(start_paused = true)]
async fn lens_worker_call_times_out_a_stalled_request_body() {
    let stalled = Body::from_stream(stream::pending::<Result<Bytes, io::Error>>());
    let request = Request::builder()
        .method(Method::POST)
        .uri("/stall")
        .body(stalled)
        .unwrap();
    let response = deadline_routes().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
}

#[tokio::test]
async fn lens_worker_call_scopes_the_gateway_parts_to_the_request() {
    let (_, bare) = answer(deadline_routes(), Method::GET, "/context", None).await;
    assert_eq!(bare, " false");
    let mut request = Request::builder()
        .method(Method::GET)
        .uri("/context")
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(RequestRootPath("/lens-root".to_owned()));
    request.extensions_mut().insert(Arc::new(LoopbackTarget {
        app: Router::new(),
        scalar_root: String::new(),
    }));
    let response = deadline_routes().oneshot(request).await.unwrap();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body.as_ref(), b"/lens-root true");
}

#[rstest]
#[case::plain_text(StatusCode::BAD_GATEWAY, "upstream down", 502, "upstream down")]
#[case::not_a_completion(StatusCode::OK, r#"{"id":1}"#, 500, "")]
#[tokio::test]
async fn lens_loopback_chat_maps_a_refused_call(
    #[case] status: StatusCode,
    #[case] reply: &'static str,
    #[case] expected_status: u16,
    #[case] expected_detail: &str,
) {
    let identities = Arc::new(Identities::default());
    let chat = Router::new().route(CHAT_PATH, post(move || async move { (status, reply) }));
    let runner = LoopbackChat {
        chat,
        server: state_for(&empty_config()),
        identities: Arc::clone(&identities),
    };
    let request = analysis_request();
    identities.park(&request, identity("analysis-key"));
    let refused = runner.run(&request, &ANALYSIS).await.err();
    assert!(
        matches!(
            &refused,
            Some(BillingError::Http { status: mapped, detail })
                if *mapped == expected_status && detail.contains(expected_detail)
        ),
        "{refused:?}"
    );
}

// the chat router production builds answers an unconfigured model itself, so the runner reaches the real route
#[tokio::test]
async fn lens_loopback_chat_reaches_the_production_chat_route() {
    let server = state_for(&empty_config());
    let calls = server.chat_calls().unwrap();
    let identities = Arc::new(Identities::default());
    let runner = LoopbackChat {
        chat: chat_routes_with_call_id(calls, false).unwrap(),
        server,
        identities: Arc::clone(&identities),
    };
    let request = analysis_request();
    identities.park(&request, identity("analysis-key"));
    let refused = runner.run(&request, &ANALYSIS).await.err();
    assert!(
        matches!(
            &refused,
            Some(BillingError::Proxy { status, .. }) if (400..500).contains(status) && *status != 401
        ),
        "{refused:?}"
    );
}

#[derive(Default)]
struct RecordedReleases(Mutex<Vec<ReservationHandle>>);

#[async_trait]
impl ReservationReleaser for RecordedReleases {
    type Reservation = ReservationHandle;
    type Error = SettlementError;

    async fn release(&self, reservation: &ReservationHandle) -> Result<(), SettlementError> {
        self.0.lock().unwrap().push(reservation.clone());
        Ok(())
    }
}

#[tokio::test]
async fn lens_budget_release_hands_the_reservation_to_the_proxy_releaser() {
    let recorded = Arc::new(RecordedReleases::default());
    let release = BudgetRelease {
        releaser: Arc::<RecordedReleases>::clone(&recorded),
    };
    let reservation = ReservationHandle::new(Decimal::ONE, Vec::new(), Decimal::ZERO);
    release.release(&reservation).await;
    let released = recorded.0.lock().unwrap();
    assert_eq!(released.len(), 1);
    assert!(
        released
            .first()
            .is_some_and(|handle| Arc::ptr_eq(&handle.0, &reservation.0))
    );
}

#[rstest]
#[case::active("{}", false, false, None)]
#[case::blocked(r#"{"blocked": true}"#, true, false, None)]
#[case::unblocked(r#"{"blocked": false}"#, false, false, None)]
#[case::session(r#"{"is_session_token": true}"#, false, true, None)]
#[case::team(r#"{"team_id": "team-a"}"#, false, false, Some("team-a"))]
fn lens_key_reads_the_flags_validate_key_checks(
    #[case] fields: &str,
    #[case] blocked: bool,
    #[case] is_session_token: bool,
    #[case] team_id: Option<&str>,
) {
    let dict: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(dict)).unwrap();
    let expected = LensKey {
        blocked,
        is_session_token,
        team_id: team_id.map(str::to_owned),
    };
    assert_eq!(lens_key(&key).unwrap(), expected);
}

#[tokio::test]
async fn lens_job_authorizer_refuses_an_unknown_key_without_parking_it() {
    let identities = Arc::new(Identities::default());
    let authorizer = JobAuthorizer {
        server: state_for(&empty_config()),
        identities: Arc::clone(&identities),
    };
    let request = analysis_request();
    let refused = authorizer
        .authorize(HASHED, &request, &ANALYSIS)
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, BillingError::Proxy { status: 401, exception, .. } if exception.message == "Authentication Error, No connected db."),
        "{refused:?}"
    );
    assert!(identities.take(&request).is_none());
    let mut listed = analysis_request();
    listed.body = b"[]".to_vec();
    let unreadable = authorizer
        .authorize(HASHED, &listed, &ANALYSIS)
        .await
        .unwrap_err();
    assert!(matches!(unreadable, BillingError::Request(_)));
    let mut unsendable = analysis_request();
    unsendable
        .headers
        .push(("bad header".to_owned(), "c".to_owned()));
    let refused_header = authorizer
        .authorize(HASHED, &unsendable, &ANALYSIS)
        .await
        .unwrap_err();
    assert!(
        matches!(&refused_header, BillingError::Outbound(OutboundError::Name { name, .. }) if name == "bad header"),
        "{refused_header:?}"
    );
    assert!(identities.take(&unsendable).is_none());
}

#[test]
fn lens_client_ip_resolves_against_the_trusted_network_settings() {
    let direct = TrustedClientIp {
        settings: Arc::new(TrustedNetworkSettings::default()),
    };
    let incoming = Incoming {
        scheme: None,
        client: Some(PEER),
        x_forwarded_for: Some("203.0.113.9".to_owned()),
        x_forwarded_proto: None,
        host: None,
        privacy: MessagePrivacy::default(),
    };
    assert_eq!(
        direct.get_mcp_client_ip(&incoming).as_deref(),
        Some("10.1.2.3")
    );
    let settings = TrustedNetworkSettings {
        use_x_forwarded_for: true,
        proxy_base_url: String::new(),
        trusted_proxy_ranges: None,
        mcp_trusted_proxy_ranges: Some(vec!["10.0.0.0/8".to_owned()]),
        mcp_xff_num_trusted_hops: None,
    };
    let expected = get_mcp_client_ip(
        &NetworkRequest {
            peer: Some("10.1.2.3"),
            x_forwarded_for: Some("203.0.113.9"),
            x_forwarded_proto: None,
            host: None,
            scheme: "http",
        },
        &settings,
    );
    let forwarded = TrustedClientIp {
        settings: Arc::new(settings),
    };
    assert_eq!(forwarded.get_mcp_client_ip(&incoming), expected);
}

#[rstest]
#[case::missing(
    IdentityStoreError::KeyLookup(KeyLookupError::MissingKey { key: HASHED.to_owned() }),
    AuthError::KeyNotFound { hashed_token: HASHED.to_owned() }
)]
#[case::not_in_cache(
    IdentityStoreError::KeyLookup(KeyLookupError::NotInCache { key: HASHED.to_owned() }),
    AuthError::KeyNotInCache { hashed_token: HASHED.to_owned() }
)]
#[case::no_database(
    IdentityStoreError::KeyLookup(KeyLookupError::NoDatabase),
    AuthError::NoDatabaseConnection
)]
#[case::no_source_key(
    IdentityStoreError::PrincipalMissingSourceKey,
    AuthError::PrincipalMissingSourceKey
)]
#[case::bad_row(
    IdentityStoreError::KeyLookup(KeyLookupError::NotAnObject),
    AuthError::NoDatabaseConnection
)]
#[case::missing_ports(
    IdentityStoreError::MissingPorts { ports: "cache".to_owned() },
    AuthError::NoDatabaseConnection
)]
fn lens_store_errors_map_into_the_key_resolver_error(
    #[case] error: IdentityStoreError,
    #[case] expected: AuthError,
) {
    assert_eq!(
        store_error(HASHED, &error).to_string(),
        expected.to_string()
    );
}

#[tokio::test]
async fn lens_store_keys_answer_no_database_without_a_connected_store() {
    let keys = StoreKeys {
        server: state_for(&empty_config()),
    };
    let refused = keys.resolve(HASHED).await.unwrap_err();
    assert_eq!(
        refused.to_string(),
        AuthError::NoDatabaseConnection.to_string()
    );
}

#[tokio::test]
async fn lens_pool_database_reports_a_failed_checkout_as_a_pool_error() {
    let mut settings = PostgresConfig::new();
    settings
        .host("127.0.0.1")
        .port(1_u16)
        .user("lens")
        .dbname("lens");
    let pool = Pool::builder(Manager::new(settings, NoTls))
        .max_size(1)
        .build()
        .unwrap();
    let database = PoolDatabase { pool };
    let queried = database.query_raw("SELECT 1", &[]).await;
    assert!(matches!(
        queried,
        Err(DatabaseError::Pool(PoolError::Backend(_)))
    ));
    let executed = database.execute_raw("SELECT 1", &[]).await;
    assert!(matches!(
        executed,
        Err(DatabaseError::Pool(PoolError::Backend(_)))
    ));
    database.pool.close();
    let closed = database.execute_raw("SELECT 1", &[]).await;
    assert!(matches!(
        closed,
        Err(DatabaseError::Pool(PoolError::Closed))
    ));
}
