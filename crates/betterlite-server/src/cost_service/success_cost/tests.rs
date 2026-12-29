#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_core::cost::completion::lookup::LookupError;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_service_events::wiring::LoggingWiring;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_success::handler::{
    SuccessHandler, async_success_handler, success_handler,
};
use betterlite_logging::logging_success::payload_state::standard_logging_object;
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_models::catalog::{CatalogError, ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot};
use betterlite_tokenizer::count::error::CountError;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::app::tests::started_state;
use crate::cost_service::CostServiceError;
use crate::routes::tests::{empty_config, state_for, state_in};
use crate::server::error::ChatCallsError;
use crate::state::ServerState;
use crate::state::cost_service::SlotError;
use crate::state::logging_wiring::Slot;

const GPT: &str = "gpt-4o";
const MANTLE: &str = "openai.gpt-oss-20b";
const GEMINI: &str = "gemini-3.5-flash";

fn logging(server: &ServerState, model: &str, provider: &str, params: &str) -> LoggingState {
    let init: LoggingInit = serde_json::from_str(&format!(
        r#"{{
            "model":"{model}", "call_type":"acompletion", "stream":false,
            "litellm_call_id":"call-1", "function_id":"fn-1",
            "start_time":"2026-01-01T00:00:00Z", "litellm_params":{params}
        }}"#
    ))
    .unwrap();
    let mut log = LoggingState::new(
        init,
        CorrelationSetup {
            settings: CorrelationSettings::default(),
            context: &mut CorrelationContext::default(),
        },
        &server.redactor,
        || "trace-1".to_owned(),
        Duration::default,
    )
    .unwrap();
    log.model_call_details.insert(
        "custom_llm_provider".to_owned(),
        Json::Text(provider.to_owned()),
    );
    log
}

fn reply(model: &str, hidden: &str) -> SuccessRequest {
    let response: Json = serde_json::from_str(&format!(
        r#"{{
            "id":"chatcmpl-1", "model":"{model}", "object":"chat.completion",
            "choices":[{{"index":0,"message":{{"role":"assistant","content":"hi"}},"finish_reason":"stop"}}],
            "usage":{{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}},
            "_hidden_params":{hidden}
        }}"#
    )).unwrap();
    SuccessRequest {
        result: SuccessResult::Chat(response),
        start_time: None,
        end_time: None,
        cache_hit: Some(false),
        prefer_async_handlers: true,
        standard_logging_object: None,
        guardrail_snapshot: None,
    }
}

async fn logged(
    wiring: &LoggingWiring,
    log: &mut LoggingState,
    call: &SuccessRequest,
) -> StandardLoggingPayload {
    let handler = SuccessHandler::from(wiring.success.as_ref());
    let mut correlation = CorrelationContext::default();
    async_success_handler(&handler, log, &mut correlation, call).await;
    standard_logging_object(log).unwrap().unwrap()
}

#[tokio::test]
async fn proxy_success_cost_prices_gpt_4o_and_stores_the_breakdown() {
    let server = started_state(&empty_config()).await;
    let wiring = Slot::wiring(&server).unwrap();
    let mut log = logging(&server, GPT, "openai", "{}");
    let payload = logged(&wiring, &mut log, &reply(GPT, "{}")).await;
    wiring.pipeline.stop().await;
    assert_eq!(payload.response_cost, Decimal::new(35, 6));
    assert_eq!(payload.cost_breakdown, log.cost_breakdown);
    let breakdown = log.cost_breakdown.unwrap();
    assert_eq!(breakdown.input_cost, Some(Decimal::new(5, 6)));
    assert_eq!(breakdown.output_cost, Some(Decimal::new(30, 6)));
    assert_eq!(breakdown.total_cost, Some(payload.response_cost));
    assert_eq!(breakdown.vertex_location, None);
}

#[tokio::test]
async fn proxy_success_cost_uses_hidden_cost_without_calculating() {
    let server = state_for(&empty_config());
    let wiring = Slot::wiring(&server).unwrap();
    let mut log = logging(&server, GPT, "openai", "{}");
    let call = reply(GPT, r#"{"response_cost":0.5}"#);
    let payload = logged(&wiring, &mut log, &call).await;
    wiring.pipeline.stop().await;
    assert_eq!(payload.response_cost, Decimal::new(5, 1));
    assert_eq!(log.cost_breakdown, None);
    assert_eq!(
        log.model_call_details.get("zero_cost_diagnostic"),
        Some(&Json::Null)
    );
}

#[rstest]
#[case::full_reply(false, "other")]
#[case::assembled_stream(true, "deployment-1")]
#[tokio::test]
async fn proxy_success_cost_diagnoses_hidden_zero_by_reply_path(
    #[case] stream: bool,
    #[case] pricing_model: &str,
) {
    let server = state_for(&empty_config());
    let wiring = Slot::wiring(&server).unwrap();
    let params = r#"{"metadata":{"model_info":{"id":"other","input_cost_per_token":1,"output_cost_per_token":2}}}"#;
    let mut log = logging(&server, GPT, "openai", params);
    log.stream = Some(stream);
    let call = reply(GPT, r#"{"response_cost":0,"model_id":"deployment-1"}"#);
    let payload = logged(&wiring, &mut log, &call).await;
    wiring.pipeline.stop().await;
    assert_eq!(payload.response_cost, Decimal::ZERO);
    assert_eq!(
        log.model_call_details
            .contains_key("async_complete_streaming_response"),
        stream
    );
    assert!(log.cost.zero_cost_warned);
    let Some(Json::Object(finding)) = log.model_call_details.get("zero_cost_diagnostic") else {
        panic!("a priced deployment with nonzero usage should have a diagnostic");
    };
    assert_eq!(
        finding.get("pricing_model"),
        Some(&Json::Text(pricing_model.to_owned()))
    );
    assert_eq!(log.cost_breakdown, None);
}

#[tokio::test]
async fn proxy_success_cost_cache_hit_overrides_the_hidden_price() {
    let server = state_for(&empty_config());
    let wiring = Slot::wiring(&server).unwrap();
    let mut log = logging(&server, GPT, "openai", "{}");
    let mut call = reply(GPT, r#"{"response_cost":0.5}"#);
    call.cache_hit = Some(true);
    let payload = logged(&wiring, &mut log, &call).await;
    wiring.pipeline.stop().await;
    assert_eq!(payload.response_cost, Decimal::ZERO);
    assert_eq!(
        log.model_call_details.get("response_cost"),
        Some(&serde_json::from_str::<Json>("0.0").unwrap())
    );
    assert_eq!(log.cost_breakdown, None);
    assert_eq!(log.model_call_details.get("zero_cost_diagnostic"), None);
}

#[rstest]
#[case::disabled("false", false)]
#[case::enabled("true", true)]
#[tokio::test]
async fn proxy_success_cost_diagnoses_spillover_only_with_ptu_attribution(
    #[case] flag: &str,
    #[case] warned: bool,
) {
    let environment = BTreeMap::from([(
        "LITELLM_ENABLE_PTU_COST_ATTRIBUTION".to_owned(),
        flag.to_owned(),
    )]);
    let server = state_in(&empty_config(), environment);
    let wiring = Slot::wiring(&server).unwrap();
    let params = r#"{"metadata":{"model_info":{
        "ptu_count":1,"cost_per_ptu_per_hour":1.0,"team_id":"team-1",
        "ptu_effective_from":"2026-01-01T00:00:00Z",
        "input_cost_per_token":0,"output_cost_per_token":0
    }}}"#;
    let mut log = logging(&server, GPT, "azure", params);
    let call = reply(
        GPT,
        r#"{"response_cost":0,"headers":{"x-ms-is-spilled-over":"true"}}"#,
    );
    let payload = logged(&wiring, &mut log, &call).await;
    wiring.pipeline.stop().await;
    assert_eq!(payload.response_cost, Decimal::ZERO);
    assert_eq!(log.cost.zero_cost_warned, warned);
}

#[tokio::test]
async fn proxy_success_cost_prices_an_assembled_stream_with_a_null_hidden_cost() {
    let server = state_for(&empty_config());
    let wiring = Slot::wiring(&server).unwrap();
    let mut log = logging(&server, GPT, "openai", "{}");
    log.stream = Some(true);
    let call = reply(GPT, r#"{"response_cost":null,"model_id":"dep"}"#);
    let payload = logged(&wiring, &mut log, &call).await;
    wiring.pipeline.stop().await;
    assert_eq!(payload.response_cost, Decimal::new(35, 6));
    assert_eq!(
        log.model_call_details
            .get("async_complete_streaming_response"),
        Some(call.result.response())
    );
    let Some(Json::Object(metadata)) = log.litellm_params.get("metadata") else {
        panic!("the completed response should be merged before building the payload");
    };
    let Some(Json::Object(hidden)) = metadata.get("hidden_params") else {
        panic!("the merge should include the response metadata");
    };
    assert_eq!(
        hidden.get("response_cost"),
        log.model_call_details.get("response_cost")
    );
    assert_eq!(hidden.get("model_id"), Some(&Json::Text("dep".to_owned())));
}

#[rstest]
#[case::miss(false, Decimal::new(35, 6))]
#[case::hit(true, Decimal::ZERO)]
#[tokio::test]
async fn proxy_success_cost_sync_stream_reads_the_stored_cache_hit(
    #[case] hit: bool,
    #[case] expected: Decimal,
) {
    let server = state_for(&empty_config());
    let wiring = Slot::wiring(&server).unwrap();
    let handler = SuccessHandler::from(wiring.success.as_ref());
    let mut log = logging(&server, GPT, "openai", "{}");
    log.stream = Some(true);
    let mut call = reply(GPT, "{}");
    call.cache_hit = Some(hit);
    call.prefer_async_handlers = false;
    success_handler(
        &handler,
        &mut log,
        &mut CorrelationContext::default(),
        &call,
    );
    wiring.pipeline.stop().await;
    let payload = standard_logging_object(&log).unwrap().unwrap();
    assert_eq!(payload.response_cost, expected);
    assert!(matches!(
        log.model_call_details.get("response_cost"),
        Some(Json::Number(_))
    ));
    assert_eq!(log.cost_breakdown.is_none(), hit);
    assert_eq!(
        log.model_call_details.get("complete_streaming_response"),
        Some(call.result.response())
    );
}

#[rstest]
#[case::request(r#"{"aws_region_name":"us-gov-west-1","api_base":"https://bedrock-mantle.us-east-1.api.aws"}"#, &[], 1248)]
#[case::host(r#"{"api_base":"https://bedrock-mantle.us-gov-west-1.api.aws/v1"}"#, &[("BEDROCK_MANTLE_REGION", "us-east-1")], 1248)]
#[case::configured_base("{}", &[("BEDROCK_MANTLE_API_BASE", "https://bedrock-mantle.us-gov-west-1.api.aws/"), ("BEDROCK_MANTLE_REGION", "us-east-1")], 1248)]
#[case::mantle_region("{}", &[("BEDROCK_MANTLE_REGION", "us-gov-west-1"), ("AWS_REGION_NAME", "us-east-1")], 1248)]
#[case::aws_region_name("{}", &[("AWS_REGION_NAME", "us-gov-west-1"), ("AWS_REGION", "us-east-1")], 1248)]
#[case::aws_region("{}", &[("AWS_REGION", "us-gov-west-1")], 1248)]
#[case::fallback("{}", &[("AWS_DEFAULT_REGION", "us-gov-west-1")], 1040)]
#[tokio::test]
async fn proxy_success_cost_mantle_uses_the_resolved_region(
    #[case] params: &str,
    #[case] variables: &[(&str, &str)],
    #[case] nanos: i64,
) {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    let server = state_for(&ConfigLoader { lookup }.load("").unwrap());
    let wiring = Slot::wiring(&server).unwrap();
    let mut log = logging(&server, MANTLE, "bedrock_mantle", params);
    let payload = logged(&wiring, &mut log, &reply(MANTLE, "{}")).await;
    wiring.pipeline.stop().await;
    assert_eq!(payload.response_cost, Decimal::new(nanos, 9));
}

#[tokio::test]
async fn proxy_success_cost_bad_region_leaves_the_stream_cost_null() {
    let server = state_for(&empty_config());
    let wiring = Slot::wiring(&server).unwrap();
    let params = r#"{"aws_region_name":"bad region"}"#;
    let mut log = logging(&server, MANTLE, "bedrock_mantle", params);
    log.stream = Some(true);
    let call = reply(MANTLE, r#"{"model_id":"dep"}"#);
    let payload = logged(&wiring, &mut log, &call).await;
    wiring.pipeline.stop().await;
    assert_eq!(
        log.model_call_details.get("response_cost"),
        Some(&Json::Null)
    );
    assert!(payload.cost_failure_info.is_some());
    assert_eq!(log.cost_breakdown, None);
    assert!(log.litellm_params.contains_key("metadata"));
}

#[tokio::test]
async fn proxy_success_cost_unpriced_stream_still_emits_the_payload() {
    let server = state_for(&empty_config());
    let wiring = Slot::wiring(&server).unwrap();
    let model = "unpriced-chat-model";
    let mut log = logging(&server, model, "openai", "{}");
    log.stream = Some(true);
    let call = reply(model, r#"{"model_id":"dep"}"#);
    let payload = logged(&wiring, &mut log, &call).await;
    wiring.pipeline.stop().await;
    assert_eq!(
        log.model_call_details.get("response_cost"),
        Some(&Json::Null)
    );
    let Some(Json::Object(failure)) = payload.cost_failure_info else {
        panic!("pricing failures should be attached to the payload");
    };
    assert_eq!(failure.get("model"), Some(&Json::Text(model.to_owned())));
    assert_eq!(log.cost_breakdown, None);
    let Some(Json::Object(metadata)) = log.litellm_params.get("metadata") else {
        panic!("stream metadata must survive a failed calculation");
    };
    assert_eq!(
        metadata.get("hidden_params"),
        Some(&serde_json::from_str::<Json>(r#"{"model_id":"dep"}"#).unwrap())
    );
}

#[tokio::test]
async fn proxy_success_cost_without_cost_service_still_builds_the_handler() {
    let mut server = state_for(&empty_config());
    let error = CatalogError::TooLarge { size: 3, limit: 2 };
    let slot = &mut Arc::get_mut(&mut server).unwrap().cost_service;
    slot.service = Err(SlotError::Service(CostServiceError::Lookup(
        LookupError::Catalog(error),
    )));
    let wiring = Slot::wiring(&server).unwrap();
    assert!(wiring.success.cost.is_none());
    let mut log = logging(&server, GPT, "openai", "{}");
    let payload = logged(&wiring, &mut log, &reply(GPT, "{}")).await;
    wiring.pipeline.stop().await;
    assert_eq!(payload.response_cost, Decimal::ZERO);
    assert_eq!(
        log.model_call_details.get("response_cost"),
        Some(&Json::Null)
    );
}

#[tokio::test]
async fn proxy_success_cost_without_chat_calls_omits_the_port() {
    let server = state_for(&empty_config());
    let error = ChatCallsError::from(CountError::LimitsOverflow);
    server
        .chat_calls
        .cell
        .set(Err(Arc::new(error)))
        .unwrap_or_else(|_| panic!("the fixture already installed chat calls"));
    let wiring = Slot::wiring(&server).unwrap();
    assert!(wiring.success.cost.is_none());
    wiring.pipeline.stop().await;
}

#[rstest]
#[case::configured("{}", "{}", "global")]
#[case::logged(r#"{"vertex_location":"us-east5"}"#, "{}", "us-east5")]
#[case::request(
    r#"{"vertex_location":"us-east5"}"#,
    r#"{"vertex_ai_location":"us-central1"}"#,
    "us-central1"
)]
#[tokio::test]
async fn proxy_success_cost_vertex_location_precedence(
    #[case] params: &str,
    #[case] optional: &str,
    #[case] expected: &str,
) {
    let lookup = BTreeMap::from([("VERTEXAI_LOCATION".to_owned(), "global".to_owned())]);
    let server = state_for(&ConfigLoader { lookup }.load("").unwrap());
    let wiring = Slot::wiring(&server).unwrap();
    let mut log = logging(&server, GEMINI, "vertex_ai", params);
    log.optional_params = serde_json::from_str(optional).unwrap();
    let payload = logged(&wiring, &mut log, &reply(GEMINI, "{}")).await;
    wiring.pipeline.stop().await;
    assert_eq!(
        payload.cost_breakdown.unwrap().vertex_location.as_deref(),
        Some(expected)
    );
}

#[tokio::test]
async fn proxy_success_cost_reloads_vertex_locations_and_rates_together() {
    let server = state_for(&empty_config());
    let wiring = Slot::wiring(&server).unwrap();
    let mut log = logging(
        &server,
        GEMINI,
        "vertex_ai",
        r#"{"vertex_location":"global"}"#,
    );
    let call = reply(GEMINI, "{}");
    let before = logged(&wiring, &mut log, &call).await;
    assert_eq!(before.response_cost, Decimal::new(30, 6));
    let bytes = br#"{"vertex_ai/gemini-3.5-flash":{
        "litellm_provider":"vertex_ai","mode":"chat","supported_regions":["us-east5"],
        "regional_endpoint_uplift_multiplier":1.1,"input_cost_per_token":2,"output_cost_per_token":0
    }}"#;
    server.shared.model_cost.store(Arc::new(CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(bytes, UnknownFields::Warn).unwrap()),
        cost_map: Arc::new(ModelCostMap::parse(bytes).unwrap()),
        provenance: CatalogProvenance::default(),
    }));
    let mut next = logging(
        &server,
        GEMINI,
        "vertex_ai",
        r#"{"vertex_location":"global"}"#,
    );
    let after = logged(&wiring, &mut next, &call).await;
    wiring.pipeline.stop().await;
    assert_eq!(after.response_cost, Decimal::new(44, 1));
    assert_eq!(
        next.cost_breakdown.unwrap().vertex_location.as_deref(),
        Some("us-east5")
    );
}
