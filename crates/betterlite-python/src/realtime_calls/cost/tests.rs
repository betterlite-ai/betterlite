#![cfg(test)]

use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::time::Duration;

use betterlite_config::cost_adjustments::CostAdjustmentMap;
use betterlite_core::cost::recording::success::record_success;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_success::ports::SuccessCost as _;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use pyo3_async_runtimes::tokio::get_runtime;
use rust_decimal::Decimal;

use super::{RealtimeSuccessCost, RegionPorts};
use crate::cost::convert::parse;
use crate::cost::settings::SettingsWire;
use crate::native_api::bundled_model_cost_json;
use crate::realtime_calls::wiring::SessionSections;

const INIT: &str = r#"{"model":"gpt-realtime","call_type":"_arealtime","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1"}"#;
const TRANSCRIPT: &str = r#"[
    {"type":"session.created","session":{"id":"sess-1","model":"gpt-realtime"}},
    {"type":"response.done","response":{"usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}}
]"#;
// gpt-realtime at ten times the bundled input rate; the output rate stays the bundled one.
const OVERRIDE: &str = r#"{"litellm_provider":"openai","mode":"realtime","input_cost_per_token":0.00004,"output_cost_per_token":0.000016}"#;

fn decimal(text: &str) -> Decimal {
    Decimal::from_str(text).unwrap()
}

// The map Python sends: the bundled price map without its generalization table, as _settings/cost.py loads it.
fn bundled() -> IndexMap<String, Json> {
    let mut model_cost: IndexMap<String, Json> =
        parse(&bundled_model_cost_json().unwrap()).unwrap();
    model_cost.shift_remove("fallback_generalizations");
    model_cost
}

fn success_cost(model_cost: IndexMap<String, Json>) -> RealtimeSuccessCost {
    let sections = SessionSections::load(r#"{"litellm_settings":{}}"#, &BTreeMap::new()).unwrap();
    let wire = SettingsWire {
        model_cost,
        cost_discount_config: CostAdjustmentMap::default(),
        cost_margin_config: CostAdjustmentMap::default(),
    };
    RealtimeSuccessCost::build(&sections, wire).unwrap()
}

// One _arealtime call's log, as the connect path leaves it: the resolved model and its provider.
fn session_log() -> LoggingState {
    let init: LoggingInit = serde_json::from_str(INIT).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let mut log = LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        },
        &redactor,
        || String::from("trace"),
        Duration::default,
    )
    .unwrap();
    log.model_call_details.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("openai".to_owned()),
    );
    log
}

fn transcript() -> SuccessResult {
    SuccessResult::Other(parse(TRANSCRIPT).unwrap())
}

#[test]
fn realtime_cost_answers_what_the_core_recorder_answers_over_the_bundled_map() {
    let port = success_cost(bundled());
    let result = transcript();
    let mut ported = session_log();
    let answered = get_runtime().block_on(port.response_cost(&mut ported, &result));
    let loaded = port.engine.settings.lookup.model_cost.load();
    let ports = RegionPorts::over(&loaded.catalog, &port.mantle);
    let mut recorded = session_log();
    let expected = get_runtime().block_on(record_success(
        &port.recorder(&ports),
        &mut recorded,
        &result,
    ));
    assert_eq!(answered, expected);
    // 10 prompt tokens at 0.000004 and 5 completion tokens at 0.000016, gpt-realtime's bundled rates.
    assert_eq!(answered, Some(decimal("0.00012")));
}

#[test]
fn realtime_cost_prices_a_model_cost_override_of_the_input_rate() {
    let mut model_cost = bundled();
    model_cost.insert("gpt-realtime".to_owned(), parse(OVERRIDE).unwrap());
    let port = success_cost(model_cost);
    let mut log = session_log();
    let answered = get_runtime().block_on(port.response_cost(&mut log, &transcript()));
    // 10 prompt tokens at the override's 0.00004 and 5 completion tokens at 0.000016.
    assert_eq!(answered, Some(decimal("0.00048")));
}
