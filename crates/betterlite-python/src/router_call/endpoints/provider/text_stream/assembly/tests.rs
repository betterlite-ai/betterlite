#![cfg(test)]

use super::{ChatResponse, Moment, RequestMap, Route, TextSession, cost_engine};
use betterlite_streaming::stream_chunk_shaping::records::JsonObject;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

fn response(model: &str) -> ChatResponse {
    let usage: Usage =
        serde_json::from_str(r#"{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}"#)
            .unwrap();
    ChatResponse {
        id: "stream".to_owned(),
        object: "chat.completion".to_owned(),
        created: 1,
        model: model.to_owned(),
        system_fingerprint: None,
        service_tier: None,
        choices: Vec::new(),
        usage,
        hidden_params: JsonObject::new(),
    }
}

#[tokio::test]
async fn requested_model_fallback() {
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let mut args: RequestMap = serde_json::from_str(
        r#"{"model":"openai/gpt-3.5-turbo-instruct","base_model":"missing-base","_router_text_pricing":{}}"#,
    )
    .unwrap();
    let route = Route::take(&mut args, &session, Utc::now).unwrap().unwrap();
    let engine = cost_engine(session.model_cost.load()).unwrap();
    let mut input = response("missing-reply");
    let requested = route.cost(&engine, &input).await.unwrap();
    assert_eq!(requested, "0.0000225".parse().unwrap());
    "davinci-002".clone_into(&mut input.model);
    let assembled = route.cost(&engine, &input).await.unwrap();
    assert_eq!(assembled, "0.000024".parse().unwrap());
}

#[tokio::test]
async fn off_peak_requested_model_fallback() {
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let mut args: RequestMap = serde_json::from_str(
        r#"{"model":"openai/gpt-3.5-turbo-instruct","model_info":{"id":"east"},
        "metadata":{"model_info":{"off_peak_pricing":{"hours_utc":"00:00-00:00","input_cost_per_token":0.001}}},
        "_router_text_pricing":{"off_peak_pricing":{"hours_utc":"00:00-00:00","input_cost_per_token":0.001}}}"#,
    )
    .unwrap();
    let engine = cost_engine(session.model_cost.load()).unwrap();
    let input = response("davinci-002");
    let route = Route::take(&mut args, &session, || DateTime::UNIX_EPOCH)
        .unwrap()
        .unwrap();
    let cost = route.cost(&engine, &input).await.unwrap();
    assert_eq!(cost, Decimal::new(225, 7));
}

#[tokio::test]
async fn duration_requested_model_fallback() {
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let mut args: RequestMap = serde_json::from_str(
        r#"{"model":"openai/gpt-4o","model_info":{"id":"east"},"cost_per_second":0.2,
        "_router_text_pricing":{"cost_per_second":0.2,
        "off_peak_pricing":{"hours_utc":"00:00-00:00","input_cost_per_token":0.001}}}"#,
    )
    .unwrap();
    let engine = cost_engine(session.model_cost.load()).unwrap();
    let mut route = Route::take(&mut args, &session, || {
        DateTime::from_timestamp_millis(1_250).unwrap()
    })
    .unwrap()
    .unwrap();
    let input = response("gpt-4o");
    let initial = route.cost(&engine, &input).await.unwrap();
    assert_eq!(initial, Decimal::ZERO);
    route.start = Moment::Integer(0);
    let cost = route.cost(&engine, &input).await.unwrap();
    assert_eq!(cost, Decimal::new(25, 2));
    assert!(
        !engine
            .settings
            .lookup
            .model_cost
            .load()
            .cost_map
            .entries
            .contains_key("east")
    );
}
