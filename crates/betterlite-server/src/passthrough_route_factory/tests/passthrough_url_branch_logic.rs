use axum::http::StatusCode;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::support;
use crate::pass_through_lifecycle::request_prep::types::PassThroughArgs;

#[tokio::test]
async fn the_full_target_joins_the_subpath_when_asked() {
    let scripted = support::scripted();
    let mut params = support::params(support::TARGET);
    params.include_subpath = Some(true);
    let endpoint = support::url_endpoint(&scripted, params);
    let mut request = support::request("{}");
    support::call(
        &endpoint,
        &mut request,
        &support::default_auth(),
        Some("extra/path"),
    )
    .await
    .unwrap();
    assert_eq!(
        support::first_relay_args(&scripted).target,
        format!("{}/extra/path", support::TARGET)
    );
}

#[tokio::test]
async fn the_target_is_kept_without_include_subpath() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request("{}");
    support::call(
        &endpoint,
        &mut request,
        &support::default_auth(),
        Some("extra/path"),
    )
    .await
    .unwrap();
    assert_eq!(support::first_relay_args(&scripted).target, support::TARGET);
}

#[tokio::test]
async fn no_parameters_are_invented_when_none_are_given() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request("{}");
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    let args = support::first_relay_args(&scripted);
    assert_eq!(args.target, support::TARGET);
    assert!(args.custom_headers.is_empty());
    assert!(args.forward_headers.is_none());
    assert!(args.merge_query_params.is_none());
    assert!(args.cost_per_request.is_none());
    assert!(args.custom_llm_provider.is_none());
    assert!(args.guardrails_config.is_none());
    assert!(args.default_query_params.is_none());
    assert!(args.timeout.is_none());
    assert_eq!(args.stream, Some(false));
    assert!(args.custom_body.is_none());
}

#[tokio::test]
async fn the_arguments_reach_the_relay_as_given() {
    let scripted = support::scripted();
    let mut params = support::params(support::TARGET);
    params.custom_headers = support::headers(&[("x-route", "yes")]);
    params.forward_headers = Some(true);
    params.merge_query_params = Some(false);
    params.cost_per_request = Some(Decimal::new(25, 2));
    params.custom_llm_provider = Some("my-provider".to_owned());
    params.guardrails = Some(Json::Text("route-guardrail".to_owned()));
    params.query_params = Some(support::plain_query(&[("route", "r")]));
    params.default_query_params = Some(support::query_params(&[("default", "d")]));
    params.is_streaming_request = Some(true);
    params.timeout = Some(2.5_f64);
    let endpoint = support::url_endpoint(&scripted, params);
    let mut request = support::request("{}");
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    let args = support::first_relay_args(&scripted);
    assert_route_parameters(&args);
}

fn assert_route_parameters(args: &PassThroughArgs) {
    assert_eq!(
        args.custom_headers
            .get("x-route")
            .and_then(|value| value.to_str().ok()),
        Some("yes")
    );
    assert_eq!(args.forward_headers, Some(true));
    assert_eq!(args.merge_query_params, Some(false));
    assert_eq!(args.cost_per_request, Some(Decimal::new(25, 2)));
    assert_eq!(args.custom_llm_provider.as_deref(), Some("my-provider"));
    assert_eq!(
        args.guardrails_config,
        Some(Json::Text("route-guardrail".to_owned()))
    );
    assert_eq!(
        args.default_query_params,
        Some(support::query_params(&[("default", "d")]))
    );
    assert_eq!(args.stream, Some(true));
    assert_eq!(args.timeout, Some(2.5_f64));
    assert_eq!(
        args.query_params,
        Some(IndexMap::from([("route".to_owned(), "r".to_owned())]))
    );
}

#[tokio::test]
async fn an_unregistered_path_still_reaches_the_relay() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request_with(
        "POST",
        "/anthropic/v1/messages",
        &[],
        r#"{"model": "claude"}"#,
    );
    let response = support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(scripted.state().relayed.len(), 1);
}
