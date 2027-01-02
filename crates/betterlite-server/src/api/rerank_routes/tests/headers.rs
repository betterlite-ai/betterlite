use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use rstest::rstest;
use serde_json::Number;
use uuid::Uuid;

use super::hosted::server;
use crate::api::rerank_routes::success::hidden_text;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::pre_call::route_type::RouteType;

use super::{BODY, PATH, exchange, harness, header, request, response};

fn hidden(entries: &[(&str, Json)]) -> BTreeMap<String, Json> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

#[tokio::test]
async fn the_trusted_call_id_overwrites_the_body_value() {
    let fixture = harness(Ok(response(BTreeMap::new())), None);
    let body = r#"{"model":"cohere/rerank-english-v3.0","query":"q","documents":["a"],"litellm_call_id":"spoofed"}"#;
    let (status, headers, _bytes) =
        exchange(fixture.state, request(PATH, body, Some("request-id"))).await;
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "x-litellm-call-id").as_deref(),
        Some("request-id")
    );
    let events = fixture.recorder.events();
    assert!(
        events.contains(&String::from("arerank-call-id:request-id")),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_hidden_call_id_wins_over_the_request_id() {
    let fixture = harness(
        Ok(response(hidden(&[(
            "litellm_call_id",
            text("provider-id"),
        )]))),
        None,
    );
    let (status, headers, _bytes) =
        exchange(fixture.state, request(PATH, BODY, Some("request-id"))).await;
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "x-litellm-call-id").as_deref(),
        Some("provider-id")
    );
}

#[rstest]
#[case::model_id("x-litellm-model-id")]
#[case::cache_key("x-litellm-cache-key")]
#[case::api_base("x-litellm-model-api-base")]
#[tokio::test]
async fn empty_hidden_values_add_no_headers(#[case] name: &str) {
    let fixture = harness(
        Ok(response(hidden(&[
            ("model_id", text("")),
            ("cache_key", text("")),
            ("api_base", text("")),
        ]))),
        None,
    );
    let (status, headers, _bytes) = exchange(fixture.state, request(PATH, BODY, None)).await;
    assert_eq!(status, 200);
    assert!(header(&headers, name).is_none(), "{name} must stay absent");
}

#[tokio::test]
async fn an_absent_cost_adds_no_header_and_zero_survives() {
    let absent = harness(Ok(response(BTreeMap::new())), None);
    let (status, headers, _bytes) = exchange(absent.state, request(PATH, BODY, None)).await;
    assert_eq!(status, 200);
    assert!(header(&headers, "x-litellm-response-cost").is_none());

    let zero = harness(
        Ok(response(hidden(&[(
            "response_cost",
            Json::Number(Number::from(0_i32)),
        )]))),
        None,
    );
    let (zero_status, zero_headers, _zero_bytes) =
        exchange(zero.state, request(PATH, BODY, None)).await;
    assert_eq!(zero_status, 200);
    assert_eq!(
        header(&zero_headers, "x-litellm-response-cost").as_deref(),
        Some("0")
    );
}

#[tokio::test]
async fn an_additional_header_reaches_the_client() {
    let mut fields = indexmap::IndexMap::new();
    fields.insert(String::from("x-provider-test"), text("present"));
    let fixture = harness(
        Ok(response(hidden(&[(
            "additional_headers",
            Json::Object(fields),
        )]))),
        None,
    );
    let (status, headers, _bytes) = exchange(fixture.state, request(PATH, BODY, None)).await;
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "x-provider-test").as_deref(),
        Some("present")
    );
}

#[tokio::test]
async fn the_call_id_reads_only_a_text_value() {
    let state = server("model_list: []\n");
    let logging = OwnCallLogging::for_server(&state).unwrap();
    let mut args: RequestMap = serde_json::from_str(BODY).unwrap();
    args.insert("litellm_call_id".to_owned(), text("call-1"));
    let named = logging.state(&args, RouteType::Rerank).unwrap();
    assert_eq!(named.litellm_call_id, "call-1");
    args.insert("litellm_call_id".to_owned(), Json::Null);
    let fresh = logging.state(&args, RouteType::Rerank).unwrap();
    let id = Uuid::parse_str(&fresh.litellm_call_id).unwrap();
    assert_eq!(id.get_version_num(), 4_usize);
}

#[test]
fn the_hidden_text_reads_only_non_empty_text() {
    let values = hidden(&[
        ("one", text("x")),
        ("empty", text("")),
        ("null", Json::Null),
    ]);
    assert_eq!(hidden_text(&values, "one"), Some(String::from("x")));
    assert_eq!(hidden_text(&values, "empty"), None);
    assert_eq!(hidden_text(&values, "null"), None);
    assert_eq!(hidden_text(&values, "absent"), None);
}

#[tokio::test]
async fn a_hidden_callback_duration_reaches_the_client() {
    let fixture = harness(
        Ok(response(hidden(&[(
            "callback_duration_ms",
            Json::Number(Number::from(5_i32)),
        )]))),
        None,
    );
    let (status, headers, _bytes) = exchange(fixture.state, request(PATH, BODY, None)).await;
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "x-litellm-callback-duration-ms").as_deref(),
        Some("5")
    );
}

#[tokio::test]
async fn a_generated_call_id_is_reused_by_the_success_headers_and_status() {
    let fixture = harness(Ok(response(BTreeMap::new())), None);
    let (status, headers, _bytes) = exchange(fixture.state, request(PATH, BODY, None)).await;
    assert_eq!(status, 200);
    let generated = header(&headers, "x-litellm-call-id").expect("the request id header");
    assert!(!generated.is_empty());
    let events = fixture.recorder.events();
    assert!(
        events.contains(&format!("status:success:{generated}")),
        "{events:?}"
    );
}
