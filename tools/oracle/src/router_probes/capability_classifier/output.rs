use betterlite_models::decisions::Json;
use betterlite_router::capability_classifier::call::CapabilityCall;
use betterlite_router::capability_classifier::outcome::{Classification, boundary_name, rule_name};
use betterlite_router::capability_forecast::forecast::Forecast;
use betterlite_router::classifier_verdict::call::RequestKwargs;
use betterlite_router::complexity_scoring::decision::RoutingDecisionCause;
use indexmap::IndexMap;

// the classification as the case reads it: tier, signals, cause, cost, and the forecast behind them
pub(super) fn outcome_of(classification: &Classification) -> Json {
    let mut fields = IndexMap::new();
    fields.insert(
        "tier".to_owned(),
        Json::Text(classification.tier.name().to_owned()),
    );
    fields.insert(
        "signals".to_owned(),
        Json::List(
            classification
                .signals
                .iter()
                .map(|signal| Json::Text(signal.clone()))
                .collect(),
        ),
    );
    fields.insert("cause".to_owned(), cause_json(classification.cause));
    fields.insert(
        "cost".to_owned(),
        optional_text(
            classification
                .classifier_cost
                .map(|cost| format!("{cost:.6}")),
        ),
    );
    fields.insert(
        "forecast".to_owned(),
        classification
            .forecast
            .as_ref()
            .map_or(Json::Null, forecast_json),
    );
    Json::Object(fields)
}

fn forecast_json(forecast: &Forecast) -> Json {
    let mut fields = IndexMap::new();
    fields.insert("crux".to_owned(), Json::Text(forecast.verdict.crux.clone()));
    fields.insert(
        "primary_rule".to_owned(),
        Json::Text(rule_name(forecast.verdict.primary_rule).to_owned()),
    );
    fields.insert(
        "capability_boundary".to_owned(),
        Json::Text(boundary_name(forecast.verdict.capability_boundary).to_owned()),
    );
    fields.insert(
        "p_solve".to_owned(),
        Json::Text(format!("{:.6}", forecast.verdict.p_solve)),
    );
    fields.insert(
        "threshold".to_owned(),
        Json::Text(format!("{:.6}", forecast.threshold)),
    );
    Json::Object(fields)
}

// the provider request the classifier call carried: its whole metadata and body, and its session
pub(super) fn call_out(call: &CapabilityCall) -> Json {
    let mut fields = IndexMap::new();
    fields.insert("metadata".to_owned(), Json::Object(call.metadata.clone()));
    fields.insert(
        "session_id".to_owned(),
        optional_text(string_field(&call.session, "litellm_session_id")),
    );
    fields.insert(
        "logging_off".to_owned(),
        call.turn_off_message_logging.map_or(Json::Null, Json::Bool),
    );
    fields.insert("request".to_owned(), call.proxy_server_request.clone());
    Json::Object(fields)
}

fn optional_text(value: Option<String>) -> Json {
    value.map_or(Json::Null, Json::Text)
}

fn cause_json(cause: RoutingDecisionCause) -> Json {
    serde_json::to_value(cause)
        .and_then(serde_json::from_value::<Json>)
        .unwrap_or(Json::Null)
}

fn string_field(kwargs: &RequestKwargs, key: &str) -> Option<String> {
    let Some(Json::Text(text)) = kwargs.get(key) else {
        return None;
    };
    Some(text.clone())
}
