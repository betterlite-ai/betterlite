use std::collections::BTreeMap;

use axum::Router;
use axum::http::StatusCode;
use axum::http::header::ALLOW;
use axum::routing::get;
use betterlite_auth::pass_through_registry::PassThroughRouteType;
use betterlite_models::decisions::Json;
use betterlite_models::passthrough_policies::query_merge::QueryValue;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use crate::app::pass_through::configured::configured_fallback;
use crate::guardrails::callback_caps::errors::ProxyException;

use super::support;

#[tokio::test]
async fn a_missing_path_answers_the_not_found_body() {
    let harness = support::harness();
    let response = support::call(&harness, support::request("GET", "/nothing")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        support::body_text(response).await,
        r#"{"detail":"Not Found"}"#
    );
}

#[tokio::test]
async fn a_path_match_without_the_method_answers_405_with_allow() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    let response = support::call(&harness, support::request("POST", "/relay")).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(support::header_text(&response, "allow"), "GET, HEAD");
    assert_eq!(
        support::body_text(response).await,
        r#"{"detail":"Method Not Allowed"}"#
    );
}

#[tokio::test]
async fn the_registry_first_entry_supplies_the_target() {
    let harness = support::harness();
    let mut first = support::spec("/relay", &["GET"]);
    first.id = "first";
    support::install(&harness.routes, first, PassThroughRouteType::Exact);
    let mut second = support::spec("/relay", &["GET"]);
    second.id = "second";
    second.params = support::params("https://second.example");
    support::install(&harness.routes, second, PassThroughRouteType::Exact);
    support::call(&harness, support::request("GET", "/relay")).await;
    let state = harness.relay.state();
    assert_eq!(state.relayed[0].args.target, support::TARGET);
}

#[tokio::test]
async fn a_matched_request_reaches_the_handler_with_the_stored_params() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::stored_spec(),
        PassThroughRouteType::Exact,
    );
    {
        let mut state = harness.relay.state();
        state.reply = Some(support::reply(201, &[("x-upstream", "yes")], "hello"));
    }
    let response = support::call(&harness, support::request("POST", "/relay")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(support::header_text(&response, "x-upstream"), "yes");
    assert_eq!(support::body_text(response).await, "hello");
    let held = harness.relay.state();
    let relayed = &held.relayed[0];
    assert_eq!(relayed.args.target, "https://upstream.example/v1");
    assert_eq!(
        relayed
            .args
            .custom_headers
            .get("x-api-key")
            .and_then(|value| value.to_str().ok()),
        Some("secret")
    );
    assert_eq!(relayed.args.forward_headers, Some(true));
    assert_eq!(relayed.args.merge_query_params, Some(true));
    drop(held);
}

#[tokio::test]
async fn the_stored_defaults_reach_the_handler() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::stored_spec(),
        PassThroughRouteType::Exact,
    );
    support::call(&harness, support::request("POST", "/relay")).await;
    let state = harness.relay.state();
    let args = &state.relayed[0].args;
    assert_eq!(args.cost_per_request, Some(Decimal::from(7_i32)));
    assert_eq!(
        args.guardrails_config,
        Some(Json::Object(support::json_object(r#"{"pii": true}"#)))
    );
    assert_eq!(args.timeout, Some(2.5_f64));
    assert_eq!(
        args.default_query_params
            .as_ref()
            .and_then(|query| query.get("api-version")),
        Some(&QueryValue::Single("2024-10-01".to_owned()))
    );
    assert_eq!(
        args.default_query_params
            .as_ref()
            .and_then(|query| query.get("tag")),
        Some(&QueryValue::Multiple(vec!["a".to_owned(), "b".to_owned()]))
    );
    assert_eq!(args.custom_llm_provider, None);
    assert_eq!(args.stream, Some(false));
    assert_eq!(args.query_params.as_ref().map(IndexMap::len), Some(0));
    drop(state);
}

#[tokio::test]
async fn the_factory_receives_the_stored_params() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::stored_spec(),
        PassThroughRouteType::Exact,
    );
    support::call(&harness, support::request("POST", "/relay")).await;
    let seen_guard = harness.builder.seen.lock().unwrap();
    let seen = &seen_guard[0];
    assert_eq!(seen.endpoint, "/relay");
    assert_eq!(seen.include_subpath, None);
    assert_eq!(
        seen.config_file_path.as_deref(),
        Some("/etc/litellm/config.yaml")
    );
    assert_eq!(seen.is_streaming_request, None);
    assert_eq!(seen.query_params, None);
    assert_eq!(seen.custom_llm_provider, None);
    assert_eq!(
        seen.default_query_params
            .as_ref()
            .and_then(|query| query.get("api-version")),
        Some(&QueryValue::Single("2024-10-01".to_owned()))
    );
    drop(seen_guard);
}

#[tokio::test]
async fn a_subpath_request_reaches_the_handler_with_the_rest_in_the_target() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Subpath,
    );
    support::call(&harness, support::request("GET", "/relay/a/b")).await;
    support::call(&harness, support::request("GET", "/relay/")).await;
    let state = harness.relay.state();
    assert_eq!(
        state.relayed[0].args.target,
        "https://upstream.example/base/a/b"
    );
    assert_eq!(state.relayed[1].args.target, support::TARGET);
    assert_eq!(state.relayed[0].args.forward_headers, None);
    assert_eq!(state.relayed[0].args.merge_query_params, None);
    assert_eq!(state.relayed[0].args.timeout, None);
    assert!(state.relayed[0].args.custom_headers.is_empty());
    drop(state);
    let seen_guard = harness.builder.seen.lock().unwrap();
    assert_eq!(seen_guard[0].include_subpath, Some(true));
    assert_eq!(seen_guard[0].endpoint, "/relay");
    assert_eq!(seen_guard[0].default_query_params, None);
    assert_eq!(seen_guard[1].include_subpath, Some(true));
}

#[tokio::test]
async fn an_endpoint_added_after_the_fallback_is_built_answers() {
    let harness = support::harness();
    let before = support::call(&harness, support::request("GET", "/relay")).await;
    assert_eq!(before.status(), StatusCode::NOT_FOUND);
    support::install(
        &harness.routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    let after = support::call(&harness, support::request("GET", "/relay")).await;
    assert_eq!(after.status(), StatusCode::OK);
    assert_eq!(harness.relay.state().relayed.len(), 1);
}

#[tokio::test]
async fn an_updated_target_applies_on_the_next_request() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    support::call(&harness, support::request("GET", "/relay")).await;
    support::remove(&harness.routes, "endpoint");
    let mut updated = support::spec("/relay", &["GET"]);
    updated.params = support::params("https://second.example/base");
    support::install(&harness.routes, updated, PassThroughRouteType::Exact);
    support::call(&harness, support::request("GET", "/relay")).await;
    let state = harness.relay.state();
    assert_eq!(state.relayed[0].args.target, support::TARGET);
    assert_eq!(state.relayed[1].args.target, "https://second.example/base");
}

#[tokio::test]
async fn a_deleted_endpoint_answers_unregistered_on_the_next_request() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    let served = support::call(&harness, support::request("GET", "/relay")).await;
    assert_eq!(served.status(), StatusCode::OK);
    support::remove(&harness.routes, "endpoint");
    let deleted = support::call(&harness, support::request("GET", "/relay")).await;
    assert_eq!(deleted.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        support::body_text(deleted).await,
        r#"{"detail":"Pass-through endpoint /relay not found. This could have been deleted or not yet added to the proxy."}"#
    );
}

#[tokio::test]
async fn narrowed_methods_answer_405_without_allow() {
    let harness = support::harness();
    let mut wide = support::spec("/relay", &["GET", "POST"]);
    wide.id = "narrow";
    support::install(&harness.routes, wide, PassThroughRouteType::Subpath);
    support::remove(&harness.routes, "narrow");
    let mut narrow = support::spec("/relay", &["POST"]);
    narrow.id = "narrow";
    support::install(&harness.routes, narrow, PassThroughRouteType::Subpath);
    let response = support::call(&harness, support::request("GET", "/relay/a")).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(response.headers().get(ALLOW).is_none());
    assert_eq!(
        support::body_text(response).await,
        r#"{"detail":"Method GET is not allowed for pass-through endpoint /relay/a."}"#
    );
}

#[tokio::test]
async fn a_mapped_prefix_without_an_entry_answers_the_unregistered_detail() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::spec("/bedrock/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    support::remove(&harness.routes, "endpoint");
    let response = support::call(&harness, support::request("GET", "/bedrock/relay")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        support::body_text(response).await,
        r#"{"detail":"Pass-through endpoint /bedrock/relay not found. This could have been deleted or not yet added to the proxy."}"#
    );
}

#[tokio::test]
async fn the_authenticated_key_reaches_the_handler() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    let key = support::key();
    let request = support::with_key(support::request("GET", "/relay"), key.clone());
    support::call(&harness, request).await;
    let state = harness.relay.state();
    assert_eq!(state.relayed[0].auth, support::serialized(&key));
}

#[tokio::test]
async fn a_request_without_a_key_uses_the_default_auth() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    support::call(&harness, support::request("GET", "/relay")).await;
    let state = harness.relay.state();
    assert_eq!(state.relayed[0].auth, support::default_serialized());
}

#[tokio::test]
async fn the_routes_lock_is_released_before_the_handler_runs() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    support::call(&harness, support::request("GET", "/relay")).await;
    let state = harness.relay.state();
    assert_eq!(state.lock_free, vec![true]);
}

#[tokio::test]
async fn the_install_config_path_reaches_the_factory() {
    let harness = support::harness();
    let mut startup = support::spec("/startup", &["GET"]);
    startup.config = Some("/etc/litellm/config.yaml");
    support::install(&harness.routes, startup, PassThroughRouteType::Exact);
    let mut runtime = support::spec("/runtime", &["GET"]);
    runtime.params = support::params("https://runtime.example");
    support::install(&harness.routes, runtime, PassThroughRouteType::Exact);
    support::call(&harness, support::request("GET", "/startup")).await;
    support::call(&harness, support::request("GET", "/runtime")).await;
    let seen_guard = harness.builder.seen.lock().unwrap();
    assert_eq!(
        seen_guard[0].config_file_path.as_deref(),
        Some("/etc/litellm/config.yaml")
    );
    assert_eq!(seen_guard[1].config_file_path, None);
}

#[tokio::test]
async fn a_header_that_is_not_text_answers_an_internal_error_naming_it() {
    let harness = support::harness();
    let mut spec = support::spec("/relay", &["GET"]);
    let mut stored = support::params(support::TARGET);
    stored.custom_headers = Some(support::json_object(r#"{"x-bad": true}"#));
    spec.params = stored;
    support::install(&harness.routes, spec, PassThroughRouteType::Exact);
    let response = support::call(&harness, support::request("GET", "/relay")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        support::body_text(response)
            .await
            .contains("pass-through header x-bad is not text")
    );
}

#[tokio::test]
async fn a_header_name_that_is_invalid_answers_an_internal_error_naming_it() {
    let harness = support::harness();
    let mut spec = support::spec("/relay", &["GET"]);
    let mut stored = support::params(support::TARGET);
    stored.custom_headers = Some(support::json_object(r#"{"bad name": "x"}"#));
    spec.params = stored;
    support::install(&harness.routes, spec, PassThroughRouteType::Exact);
    let response = support::call(&harness, support::request("GET", "/relay")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        support::body_text(response)
            .await
            .contains("pass-through header name bad name is invalid")
    );
}

#[tokio::test]
async fn a_header_value_that_is_invalid_answers_an_internal_error_naming_it() {
    let harness = support::harness();
    let mut spec = support::spec("/relay", &["GET"]);
    let mut stored = support::params(support::TARGET);
    stored.custom_headers = Some(support::json_object(r#"{"x-note": "bad\nvalue"}"#));
    spec.params = stored;
    support::install(&harness.routes, spec, PassThroughRouteType::Exact);
    let response = support::call(&harness, support::request("GET", "/relay")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        support::body_text(response)
            .await
            .contains("pass-through header value for x-note is invalid")
    );
}

#[tokio::test]
async fn a_query_param_that_is_not_text_answers_an_internal_error_naming_it() {
    let harness = support::harness();
    let mut spec = support::spec("/relay", &["GET"]);
    let mut stored = support::params(support::TARGET);
    stored.default_query_params = Some(support::json_object(r#"{"page": 2}"#));
    spec.params = stored;
    support::install(&harness.routes, spec, PassThroughRouteType::Exact);
    let response = support::call(&harness, support::request("GET", "/relay")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        support::body_text(response)
            .await
            .contains("default query parameter page must be text or a list of text")
    );
}

#[tokio::test]
async fn a_query_list_item_that_is_not_text_answers_an_internal_error_naming_it() {
    let harness = support::harness();
    let mut spec = support::spec("/relay", &["GET"]);
    let mut stored = support::params(support::TARGET);
    stored.default_query_params = Some(support::json_object(r#"{"ids": ["a", 2]}"#));
    spec.params = stored;
    support::install(&harness.routes, spec, PassThroughRouteType::Exact);
    let response = support::call(&harness, support::request("GET", "/relay")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        support::body_text(response)
            .await
            .contains("default query parameter ids must be text or a list of text")
    );
}

#[tokio::test]
async fn a_handler_failure_answers_the_proxy_exception() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    {
        let mut state = harness.relay.state();
        state.failure = Some(ProxyException {
            message: "upstream failed".to_owned(),
            error_type: "internal_server_error".to_owned(),
            param: None,
            code: "502".to_owned(),
            headers: BTreeMap::from([("x-litellm-call-id".to_owned(), "call-9".to_owned())]),
        });
    }
    let response = support::call(&harness, support::request("GET", "/relay")).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        support::header_text(&response, "x-litellm-call-id"),
        "call-9"
    );
    assert!(
        support::body_text(response)
            .await
            .contains("upstream failed")
    );
}

#[tokio::test]
async fn the_fallback_serves_through_an_axum_router() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    let router = Router::new()
        .fallback(configured_fallback)
        .with_state(harness.dispatch.clone());
    let response = router
        .oneshot(support::request("GET", "/relay"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_static_route_keeps_its_own_methods_from_a_configured_route() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::spec("/relay", &["GET", "POST"]),
        PassThroughRouteType::Exact,
    );
    let router = Router::new()
        .route("/relay", get(|| async { "static" }))
        .fallback(configured_fallback)
        .with_state(harness.dispatch.clone());
    let response = router
        .oneshot(support::request("POST", "/relay"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(harness.relay.state().relayed.len(), 0);
}

#[tokio::test]
async fn a_trailing_slash_on_a_configured_exact_path_answers_not_found() {
    let harness = support::harness();
    support::install(
        &harness.routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    let response = support::call(&harness, support::request("GET", "/relay/")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        support::body_text(response).await,
        r#"{"detail":"Not Found"}"#
    );
    assert_eq!(harness.relay.state().relayed.len(), 0);
}
