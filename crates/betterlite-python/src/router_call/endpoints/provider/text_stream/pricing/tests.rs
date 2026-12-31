#![cfg(test)]

use super::{
    Arc, ChatResponse, Engine, Moment, ProxyRouter, Registered, RequestMap, Route, TextSession,
};
use crate::cost::settings::SettingsWire;
use crate::router_call::endpoints::provider::resources::cost_engine;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_streaming::stream_chunk_shaping::records::JsonObject;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use chrono::{DateTime, Utc};
use rstest::rstest;
use rust_decimal::Decimal;
use std::collections::BTreeMap;

const ROUTER: &str = "model_list:\n  - model_name: g\n    litellm_params: {model: openai/gpt-4o}\n    model_info: {id: east}\n";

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

fn shared(session: &TextSession) -> Arc<Engine> {
    Arc::new(cost_engine(session.model_cost.load(), SettingsWire::default()).unwrap())
}

#[tokio::test]
async fn requested_model_fallback() {
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let mut args: RequestMap = serde_json::from_str(
        r#"{"model":"openai/gpt-3.5-turbo-instruct","base_model":"missing-base","_router_text_pricing":{}}"#,
    )
    .unwrap();
    let route = Route::take(&mut args, &session, &Registered::default(), Utc::now)
        .unwrap()
        .unwrap();
    let engine = shared(&session);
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
    let engine = shared(&session);
    let input = response("davinci-002");
    let route = Route::take(&mut args, &session, &Registered::default(), || {
        DateTime::UNIX_EPOCH
    })
    .unwrap()
    .unwrap();
    // The registered deployment holds the schedule alone, so no flat rate can carry it.
    assert!(route.prices.contains_key("off_peak_pricing"));
    assert!(!route.prices.contains_key("input_cost_per_token"));
    assert!(!route.prices.contains_key("output_cost_per_token"));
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
    let engine = shared(&session);
    let mut route = Route::take(&mut args, &session, &Registered::default(), || {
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

const LOW: &str = r#""input_cost_per_token":0.1,"output_cost_per_token":0.2"#;
const HIGH: &str = r#""input_cost_per_token":0.3,"output_cost_per_token":0.4"#;

fn register_east(router: &ProxyRouter, rates: &str) {
    let entry = format!(r#"{{"litellm_provider":"openai","mode":"chat",{rates}}}"#);
    let parsed = serde_json::from_str(&entry).unwrap();
    let mut registry = router.registry.lock().unwrap();
    registry.model_cost.insert("east".to_owned(), parsed);
    router.refresh_cost_map(&registry).unwrap();
}

#[rstest]
#[case::registered("", "east")]
#[case::custom(LOW, "gpt-4o")]
#[tokio::test]
async fn registered_rates_are_read_at_the_charge(#[case] rates: &str, #[case] reported: &str) {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load(ROUTER).unwrap();
    let parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let router = Arc::new(ProxyRouter::build(parts).unwrap());
    let registered = Registered::default();
    *registered.0.lock().unwrap() = Arc::downgrade(&router);
    register_east(&router, LOW);
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let caller = if rates.is_empty() {
        String::new()
    } else {
        format!(",{rates}")
    };
    let mut args: RequestMap = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","model_info":{{"id":"east"}}{caller},"_router_text_pricing":{{{rates}}}}}"#
    ))
    .unwrap();
    let route = Route::take(&mut args, &session, &registered, Utc::now)
        .unwrap()
        .unwrap();
    let engine = shared(&session);
    let opened = route.cost(&engine, &response(reported)).await.unwrap();
    assert_eq!(opened, "2.1".parse().unwrap());
    // A set_model_list after the stream opened replaces the request's own rates, as litellm.model_cost does.
    register_east(&router, HIGH);
    let updated = route.cost(&engine, &response(reported)).await.unwrap();
    assert_eq!(updated, "4.5".parse().unwrap());
    let kept = engine.settings.lookup.model_cost.load();
    assert!(Arc::ptr_eq(&kept.cost_map, &router.cost_map_snapshot()));
}
