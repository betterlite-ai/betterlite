#![cfg(test)]

use super::wire::{CachePredictionRequest, compose};
use betterlite_anthropic::cache_aware_routing::types::{CacheCostScenario, CacheTokenBuckets};
use betterlite_server_base::json_body::decode_body;
use rstest::rstest;
use rust_decimal::Decimal;

#[rstest]
#[case::empty("")]
#[case::long(&"x".repeat(257))]
fn invalid_ids(#[case] id: &str) {
    let body = format!(
        r#"{{"current_deployment_id":"{id}","candidate_deployment_id":"b","request":{{}}}}"#
    );
    let request: CachePredictionRequest = decode_body(body.as_bytes()).unwrap();
    assert!(request.validate().is_err());
}

#[rstest]
#[case::one("x")]
#[case::max(&"é".repeat(256))]
fn accepted_ids(#[case] id: &str) {
    let body = format!(
        r#"{{"current_deployment_id":"{id}","candidate_deployment_id":"{id}","request":{{}}}}"#
    );
    decode_body::<CachePredictionRequest>(body.as_bytes())
        .unwrap()
        .validate()
        .unwrap();
}

#[rstest]
#[case::extra(
    r#"{"current_deployment_id":"a","candidate_deployment_id":"b","request":{},"extra":1}"#
)]
#[case::not_object(r#"{"current_deployment_id":"a","candidate_deployment_id":"b","request":[]}"#)]
#[case::missing(r#"{"current_deployment_id":"a","request":{}}"#)]
fn invalid_body(#[case] body: &str) {
    assert!(decode_body::<CachePredictionRequest>(body.as_bytes()).is_err());
}

#[test]
fn absent_costs_and_constants() {
    let response = compose(unavailable("a", "reason"), unavailable("b", "reason"));
    assert_eq!(response.stay.deployment_id, "a");
    assert_eq!(response.switch.deployment_id, "b");
    assert_eq!(response.stay.reason.as_deref(), Some("reason"));
    assert!(response.switch_delta.is_none());
    assert!(response.cache_rebuild_penalty.is_none());
    assert_eq!(response.pricing_basis, "input_before_discounts_and_margins");
    assert!(!response.cache_guarantee);
}

#[rstest]
#[case::both([true, true, true], Some(2), Some(3))]
#[case::no_stay([false, true, true], None, Some(3))]
#[case::no_switch([true, false, true], None, None)]
#[case::no_warm([true, true, false], Some(2), None)]
fn cost_deltas(
    #[case] presence: [bool; 3],
    #[case] delta: Option<i64>,
    #[case] penalty: Option<i64>,
) {
    let [stay, switch, warm] = presence;
    let mut current = unavailable("a", "reason");
    let mut candidate = unavailable("b", "reason");
    current.estimate = stay.then(|| CacheCostScenario {
        tokens: CacheTokenBuckets::default(),
        input_cost: Decimal::new(31, 1),
    });
    candidate.estimate = switch.then(|| CacheCostScenario {
        tokens: CacheTokenBuckets::default(),
        input_cost: Decimal::new(51, 1),
    });
    candidate.warm = warm.then(|| CacheCostScenario {
        tokens: CacheTokenBuckets::default(),
        input_cost: Decimal::new(21, 1),
    });
    let response = compose(current, candidate);
    assert_eq!(response.switch_delta, delta.map(Decimal::from));
    assert_eq!(response.cache_rebuild_penalty, penalty.map(Decimal::from));
}

fn unavailable(
    id: &str,
    reason: &str,
) -> betterlite_anthropic::cache_aware_routing::types::CachePredictionArm {
    serde_json::from_str(&format!(
        r#"{{"deployment_id":"{id}","reason":"{reason}"}}"#
    ))
    .unwrap()
}

use crate::prompt_cache_routes::fixtures::{Fixture, Mode, PROMPT};
use axum::response::IntoResponse as _;
use http::{HeaderMap, HeaderValue};

#[rstest]
#[case::beta(
    Mode::Transform,
    ("anthropic-beta", ""),
    "{}",
    "{}",
    "unsupported_provider_headers"
)]
#[case::version(
    Mode::Ready,
    ("anthropic-version", "other"),
    PROMPT,
    r#"{"api_key":"hash"}"#,
    "unsupported_provider_headers"
)]
#[case::transform(
    Mode::Transform,
    ("anthropic-version", "2023-06-01"),
    "{}",
    "{}",
    "unsupported_request_transform"
)]
#[case::key_config(
    Mode::Ready,
    ("other", ""),
    PROMPT,
    r#"{"api_key":"hash","config":{"model_list":[]}}"#,
    "unsupported_request_transform"
)]
#[case::shape(Mode::NoLimiter, ("other", ""), "{}", "{}", "unsupported_prompt_shape")]
#[case::identity(
    Mode::NoLimiter,
    ("other", ""),
    PROMPT,
    "{}",
    "caller_identity_unavailable"
)]
#[case::empty_identity(
    Mode::Ready,
    ("other", ""),
    PROMPT,
    r#"{"api_key":""}"#,
    "caller_identity_unavailable"
)]
#[case::limiter(
    Mode::NoLimiter,
    ("anthropic-version", "2023-06-01"),
    PROMPT,
    r#"{"api_key":"hash"}"#,
    "limiter_unavailable"
)]
#[tokio::test]
async fn reason_precedence(
    #[case] mode: Mode,
    #[case] header: (&str, &str),
    #[case] prompt: &str,
    #[case] auth: &str,
    #[case] reason: &str,
) {
    let mut host = Fixture::default();
    host.mode = mode;
    let headers = HeaderMap::from_iter([(
        http::HeaderName::from_bytes(header.0.as_bytes()).unwrap(),
        HeaderValue::from_str(header.1).unwrap(),
    )]);
    let result = super::compare(&host, &caller(auth), &prepared(prompt, headers))
        .await
        .unwrap();
    assert_eq!(result.stay.reason.as_deref(), Some(reason));
    assert_eq!(result.switch.reason.as_deref(), Some(reason));
    assert_eq!(result.switch.deployment_id, "candidate");
    assert!(result.switch_delta.is_none());
    assert!(result.cache_rebuild_penalty.is_none());
    assert!(host.events.lock().unwrap().is_empty());
}

#[rstest]
#[case::no_router(Mode::NoRouter, "current", "{}", 503)]
#[case::unknown(Mode::Ready, "missing", "{}", 404)]
#[case::team(Mode::OtherTeam, "current", "{}", 404)]
#[case::current_denied(Mode::Ready, "current", r#"{"models":["candidate"]}"#, 401)]
#[case::candidate_denied(Mode::Ready, "current", r#"{"models":["current"]}"#, 401)]
#[tokio::test]
async fn lookup_and_grants_precede_prompt(
    #[case] mode: Mode,
    #[case] id: &str,
    #[case] auth: &str,
    #[case] status: u16,
) {
    let mut host = Fixture::default();
    host.mode = mode;
    let mut request = prepared("{}", HeaderMap::new());
    request.input.current_deployment_id = id.to_owned();
    let error = super::compare(&host, &caller(auth), &request)
        .await
        .err()
        .unwrap();
    assert_eq!(error.into_response().status().as_u16(), status);
    assert!(host.events.lock().unwrap().is_empty());
}

#[rstest]
#[case::different(Mode::Ready, vec!["current", "count", "release", "current", "count", "release", "candidate", "count", "release", "candidate", "count", "release"])]
#[case::same(Mode::SameId, vec!["current", "count", "release", "current", "count", "release"])]
#[tokio::test]
async fn capacity_lifetime_and_same_id(#[case] mode: Mode, #[case] events: Vec<&str>) {
    let mut host = Fixture::default();
    host.mode = mode;
    let result = super::compare(
        &host,
        &caller(r#"{"api_key":"hash"}"#),
        &prepared(PROMPT, HeaderMap::new()),
    )
    .await
    .unwrap();
    assert_eq!(result.stay.deployment_id, "current");
    assert!(result.stay.estimate.is_some());
    if matches!(mode, Mode::Ready) {
        assert_eq!(result.switch.deployment_id, "candidate");
    }
    assert_eq!(*host.events.lock().unwrap(), events);
    if matches!(mode, Mode::SameId) {
        assert_eq!(result.stay, result.switch);
    }
}

#[tokio::test]
async fn capacity_rejection_escapes_prediction() {
    let mut host = Fixture::default();
    host.limiter.deny = true;
    let error = super::compare(
        &host,
        &caller(r#"{"api_key":"hash"}"#),
        &prepared(PROMPT, HeaderMap::new()),
    )
    .await
    .err()
    .unwrap();
    let response = error.into_response();
    assert_eq!(response.status(), 429);
    assert_eq!(*host.events.lock().unwrap(), ["current"]);
    let body = axum::body::to_bytes(response.into_body(), 1000)
        .await
        .unwrap();
    assert_eq!(body.as_ref(), br#"{"detail":"quota"}"#);
}

#[test]
fn cached_body_replays_both_tag_merges() {
    use betterlite_core::api::request_body::ParsedBody;
    let headers = HeaderMap::from_iter([(
        http::HeaderName::from_static("x-litellm-tags"),
        HeaderValue::from_static(" client, ,shared"),
    )]);
    let mut input = prepared(PROMPT, headers);
    input.cached = Some(ParsedBody::from_client_body(
        serde_json::from_str(r#"{"keep":"cached"}"#).unwrap(),
    ));
    let facts = serde_json::from_str(r#"{"metadata":{"tags":["shared","key"]}}"#).unwrap();
    let data = super::prepare::capacity_data(&input, &facts).unwrap();
    assert_eq!(
        serde_json::to_string(&data).unwrap(),
        r#"{"keep":"cached","metadata":{"tags":["client","shared","key"]}}"#
    );
}

#[tokio::test]
async fn prediction_wire_uses_numeric_costs() {
    use betterlite_models::decisions::Json;
    let response = super::compare(
        &Fixture::default(),
        &caller(r#"{"api_key":"hash"}"#),
        &prepared(PROMPT, HeaderMap::new()),
    )
    .await
    .unwrap();
    let encoded = serde_json::to_string(&response).unwrap();
    let decoded: Json = serde_json::from_str(&encoded).unwrap();
    assert!(matches!(decoded, Json::Object(_)));
    assert!(encoded.contains(r#""input_cost":1"#));
    assert!(encoded.contains(r#""pricing_basis":"input_before_discounts_and_margins""#));
    assert!(encoded.contains(r#""cache_guarantee":false"#));
}

#[rstest]
#[case::anonymous(false, 401)]
#[case::invalid(true, 422)]
#[tokio::test]
async fn prediction_route_auth_and_body(#[case] authenticated: bool, #[case] status: u16) {
    use axum::{body::Body, http::Request};
    use betterlite_server_base::auth_context::testing::master_caller;
    use tower::ServiceExt as _;
    let mut request = Request::post(crate::prompt_cache_routes::PREDICT_PATH);
    if authenticated {
        request = request.extension(master_caller());
    }
    let response = crate::prompt_cache_routes::fixtures::routes(Mode::Ready)
        .oneshot(request.body(Body::from("{}")).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), status);
}

use super::prepare::Prepared;
use axum::body::Bytes;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

fn caller(json: &str) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(json).unwrap())).unwrap()
}

fn prepared(prompt: &str, headers: HeaderMap) -> Prepared {
    let body = format!(
        r#"{{"current_deployment_id":"current","candidate_deployment_id":"candidate","request":{prompt}}}"#
    );
    Prepared {
        input: serde_json::from_str(&body).unwrap(),
        headers,
        cached: None,
        bytes: Bytes::from(body),
    }
}

#[tokio::test]
async fn prediction_fixture_contracts() {
    use super::host::PredictionHost as _;
    use betterlite_auth::auth_request_models::catalog::ModelCatalog as _;
    use betterlite_logging::cache_observer::ObservationCache as _;
    use betterlite_models::savings_pricing::context::SavingsPricingContext as _;
    let host = Fixture::default();
    assert!(format!("{host:?}").contains("Ready"));
    assert_eq!(
        host.resolve_model_name("current").unwrap().as_deref(),
        Some("current")
    );
    assert_eq!(
        host.model_names().unwrap(),
        ["current".to_owned(), "candidate".to_owned()]
            .into_iter()
            .collect()
    );
    assert_eq!(host.model_list().unwrap().len(), 2);
    assert!(host.get("observation").await.is_none());
    assert!(!host.has_redis());
    assert!(host.resolve_model("claude", Some("anthropic")).is_none());
    let lookup = host.public_lookup();
    assert!(lookup.effective_model_info("claude", None).is_none());
    assert!(lookup.raw_cost_map_entry("claude").is_none());
    assert!(lookup.effective_priced_model("claude", None).is_none());
    assert_eq!(host.access_context().max_recurse_depth, 10);
    assert_eq!(host.access_dependencies().now.to_string(), "1700000000");
}

#[test]
fn prediction_fixture_prices() {
    use betterlite_anthropic::cache_aware_routing::services::{
        CacheCostService as _, MinimumCacheTokens as _, PriceRequest,
    };
    use chrono::DateTime;
    let host = Fixture::default();
    assert_eq!(host.minimum_tokens("claude"), 1);
    let tokens = host.buckets(20, 10, 5, 300);
    assert_eq!(tokens.uncached_input_tokens, 10);
    assert_eq!(tokens.cache_read_input_tokens, 5);
    assert_eq!(tokens.cache_creation_5m_input_tokens, 15);
    assert_eq!(tokens.cache_creation_1h_input_tokens, 0);
    let price = PriceRequest {
        model: "claude",
        deployment_id: "current",
        tokens: &tokens,
        completion_tokens: 0,
    };
    assert!(host.price(&price, DateTime::UNIX_EPOCH).is_none());
}
