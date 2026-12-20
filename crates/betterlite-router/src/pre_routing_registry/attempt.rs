use super::{Choice, RouteEmbedder};
use crate::affinity_claims::identity::SESSION_TTL_MARKER_KEY;
use crate::cache_cost_routing::PreRoutingResponse;
use crate::router_predicates::JsonMap;
use crate::tag_routing::request::CONSUMED_REQUEST_TAGS_KEY;
use betterlite_logging::datadog_llm_obs::values::{as_text, mapping_field};
use betterlite_logging::spend_bodies::redaction::should_redact_message_logging;
use betterlite_models::call_helpers::generic_params::normalize_generic_params;
use betterlite_models::decisions::Json;
use betterlite_models::request_pricing::custom_fields::CUSTOM_PRICING_FIELDS;
use serde_json::Number;
pub(super) fn bucket(kwargs: &JsonMap) -> &'static str {
    match kwargs.get("litellm_metadata") {
        Some(_) => "litellm_metadata",
        None => "metadata",
    }
}
pub fn stamp(kwargs: &mut JsonMap, key: &str, value: Option<Json>) {
    let Some(field) = value else {
        for name in ["metadata", "litellm_metadata"] {
            if let Some(Json::Object(fields)) = kwargs.get_mut(name) {
                fields.shift_remove(key);
            }
        }
        return;
    };
    let target = bucket(kwargs);
    if let Some(Json::Object(fields)) = kwargs.get_mut(target) {
        fields.insert(key.to_owned(), field);
    } else {
        let fields = JsonMap::from([(key.to_owned(), field)]);
        kwargs.insert(target.to_owned(), Json::Object(fields));
    }
}
fn baseline(decision: &JsonMap) -> Option<Json> {
    let mut route = JsonMap::new();
    for (from, to) in [
        ("router_model_name", "router_name"),
        ("savings_baseline_model", "baseline_model"),
        ("savings_baseline_deployment_id", "baseline_deployment_id"),
    ] {
        let text = as_text(decision.get(from)?).filter(|name| !name.is_empty())?;
        route.insert(to.to_owned(), Json::Text(text.to_owned()));
    }
    Some(Json::Object(route))
}
pub fn record<E: RouteEmbedder + 'static>(
    kwargs: &mut JsonMap,
    selected: Option<&Choice<'_, E>>,
    response: Option<&PreRoutingResponse>,
    global_redaction: bool,
) -> Forwarded {
    let decision = response.and_then(|route| route.routing_decision.as_ref());
    let savings = decision.and_then(baseline);
    stamp(kwargs, "_autorouter_baseline_route", savings);
    let dynamic = mapping_field(kwargs, "standard_callback_dynamic_params");
    let value = decision.cloned().map(|mut fields| {
        if should_redact_message_logging(Some(kwargs), dynamic, global_redaction) {
            fields.retain(|key, _| {
                !matches!(
                    key.as_str(),
                    "signals" | "matched_keyword" | "escalation_keyword" | "classifier_crux"
                )
            });
        }
        Json::Object(fields)
    });
    stamp(kwargs, "routing_decision", value);
    let ttl = response.and_then(|route| route.session_affinity_ttl_seconds);
    let seconds = ttl.map(|count| Json::Number(Number::from(count)));
    stamp(kwargs, SESSION_TTL_MARKER_KEY, seconds);
    let routed = selected.zip(response);
    let consumed = routed
        .filter(|(choice, _)| choice.matched)
        .map(|(choice, route)| {
            let tags = choice.tags.iter().cloned().map(Json::Text).collect();
            Json::Object(JsonMap::from([
                ("model_group".to_owned(), Json::Text(route.model.clone())),
                ("tags".to_owned(), Json::List(tags)),
            ]))
        });
    stamp(kwargs, CONSUMED_REQUEST_TAGS_KEY, consumed);
    let marker = routed.and_then(|(choice, _)| choice.marker.as_ref());
    let tier = response.and_then(|route| route.litellm_params.as_ref());
    kwargs.shift_remove("_alias_marker_forwarded_params");
    inherit(kwargs, marker.map(|row| &row.litellm_params), tier)
}
fn inherit(kwargs: &mut JsonMap, marker: Option<&JsonMap>, tier: Option<&JsonMap>) -> Forwarded {
    let mut keys = Vec::new();
    for (key, value) in marker.into_iter().flatten() {
        if !["model", "api_base", "api_key", "api_version"].contains(&key.as_str())
            && !CUSTOM_PRICING_FIELDS.contains(&key.as_str())
            && !matches!(value, Json::Null)
            && !kwargs.contains_key(key)
            && tier.is_none_or(|fields| !fields.contains_key(key))
        {
            kwargs.insert(key.clone(), value.clone());
            keys.push(key.clone());
        }
    }
    Forwarded(keys)
}
pub struct Forwarded(pub Vec<String>);
impl Forwarded {
    pub fn before_deployment(self, kwargs: &mut JsonMap, params: &JsonMap) {
        let defaults = normalize_generic_params(&JsonMap::new()).unwrap_or_default();
        for key in self.0 {
            if let Some(value) = params.get(&key)
                && !matches!(value, Json::Null)
                && defaults.get(&key) != Some(value)
            {
                kwargs.shift_remove(&key);
            }
        }
    }
}
