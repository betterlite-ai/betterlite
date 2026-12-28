use betterlite_models::decisions::Json;
use betterlite_router::capability_classifier::outcome::{Classification, verdict_names};
use betterlite_router::capability_forecast::forecast::Forecast;
use betterlite_router::complexity_scoring::decision::RoutingDecisionCause;
use indexmap::IndexMap;

use super::service::invalid;
use crate::router_probes::error::OperationError;
use crate::router_probes::llm_classifier::router::RecordedCall;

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
        classification
            .classifier_cost
            .map_or(Json::Null, |cost| Json::Text(format!("{cost:.6}"))),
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
    let (rule, boundary) = verdict_names(&forecast.verdict);
    fields.insert("crux".to_owned(), Json::Text(forecast.verdict.crux.clone()));
    fields.insert("primary_rule".to_owned(), Json::Text(rule.to_owned()));
    fields.insert(
        "capability_boundary".to_owned(),
        Json::Text(boundary.to_owned()),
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

// the router request the classifier call carried: its whole metadata and body, its session and the call facts
pub(super) fn call_out(call: &RecordedCall) -> Result<Json, OperationError> {
    let (request, router) = call.read()?;
    let facts: Json = serde_json::to_value(&router)
        .and_then(serde_json::from_value)
        .map_err(|error| invalid(&error))?;
    let mut fields = IndexMap::new();
    fields.insert("metadata".to_owned(), Json::Object(request.metadata));
    fields.insert(
        "session_id".to_owned(),
        request.litellm_session_id.map_or(Json::Null, Json::Text),
    );
    fields.insert(
        "logging_off".to_owned(),
        request
            .turn_off_message_logging
            .map_or(Json::Null, Json::Bool),
    );
    fields.insert("request".to_owned(), request.proxy_server_request);
    fields.insert("router".to_owned(), facts);
    Ok(Json::Object(fields))
}

fn cause_json(cause: RoutingDecisionCause) -> Json {
    serde_json::to_value(cause)
        .and_then(serde_json::from_value::<Json>)
        .unwrap_or(Json::Null)
}
