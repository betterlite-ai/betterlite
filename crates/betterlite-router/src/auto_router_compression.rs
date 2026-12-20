pub mod routing;
mod view;

#[path = "auto_router_compression/tests/arming.rs"]
mod test_arm_pre_call;
#[path = "auto_router_compression/tests/detection.rs"]
mod test_guardrail_detection;
#[path = "auto_router_compression/tests/routing.rs"]
mod test_messages_for_routing;
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_registry::callback::GuardrailCallback;
use betterlite_models::call_helpers::metadata::{MetadataSlots, get_or_create_metadata_bucket};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::arguments::json::Object;
use serde::{Deserialize as _, Serialize};

use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::deployment_catalog::error::CatalogLookupError;
use crate::deployment_catalog::lookup::CatalogResolver;
use crate::deployment_catalog::scope::litellm_model;
use crate::deployment_catalog::types::{Authority, LookupRequest};
use crate::strategy_router_kind::AUTO_ROUTER_MODEL_PREFIX;
use crate::tag_routing::deployment::TagDeployment;
use crate::tag_routing::request::tags_from_request_kwargs;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Policy {
    pub routing: Option<String>,
    pub model: Option<String>,
    pub is_same: bool,
}

fn normalize(value: Option<&Json>) -> Option<String> {
    let Some(Json::Text(name)) = value else {
        return None;
    };
    if name.is_empty() || name.trim().eq_ignore_ascii_case("none") {
        return None;
    }
    Some(name.clone())
}

#[must_use]
pub fn policy_from_litellm_params(params: &JsonObject) -> Option<Policy> {
    let route = params.get("auto_router_routing_compression");
    let target = params.get("auto_router_model_compression");
    if matches!(
        (route, target),
        (None | Some(Json::Null), None | Some(Json::Null))
    ) {
        return None;
    }
    let routing = normalize(route);
    let model = normalize(target);
    Some(Policy {
        is_same: routing == model,
        routing,
        model,
    })
}

pub struct Markers<'request> {
    pub catalog: &'request DeploymentCatalog,
    pub aliases: BTreeMap<String, String>,
    pub authority: Authority<'request>,
}

pub fn policy_for_model(
    router: Option<&Markers<'_>>,
    alias: &str,
    tags: &[String],
) -> Result<Option<Policy>, CatalogLookupError> {
    let Some(source) = router else {
        return Ok(None);
    };
    let resolver = CatalogResolver {
        catalog: source.catalog,
        model_group_alias: &source.aliases,
        model_alias_map: &BTreeMap::new(),
        view: &view::MarkerLookup,
    };
    let request = LookupRequest {
        model: alias,
        specific_deployment: false,
        authority: source.authority,
    };
    let rows = resolver.deployments_for_request(&request)?;
    let requested: BTreeSet<_> = tags.iter().collect();
    let mut untagged = Vec::new();
    for row in &rows {
        if !litellm_model(row).starts_with(AUTO_ROUTER_MODEL_PREFIX) {
            continue;
        }
        let required = TagDeployment::from_spec(row).tags;
        if required.is_empty() {
            untagged.push(&row.litellm_params);
            continue;
        }
        if required.iter().any(|tag| !requested.contains(tag)) {
            continue;
        }
        if let Some(policy) = policy_from_litellm_params(&row.litellm_params) {
            return Ok(Some(policy));
        }
    }
    Ok(untagged.into_iter().find_map(policy_from_litellm_params))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    pub suppressed_guardrails: BTreeSet<String>,
    pub model_hop_armed: bool,
}

pub fn active_compression<'callback, Callbacks>(callbacks: Callbacks) -> BTreeSet<String>
where
    Callbacks: IntoIterator<Item = &'callback GuardrailCallback>,
{
    callbacks
        .into_iter()
        .filter(|callback| callback.is_compression())
        .filter_map(|callback| callback.base.settings.guardrail_name.as_ref())
        .filter(|name| !name.is_empty())
        .cloned()
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub enum ArmingError {
    #[error(transparent)]
    Lookup(#[from] CatalogLookupError),
    #[error("invalid compression request metadata")]
    Metadata(#[from] serde_json::Error),
}

pub fn arm_pre_call(
    context: &mut Context,
    router: Option<&Markers<'_>>,
    data: &mut JsonMap,
    active: BTreeSet<String>,
) -> Result<(), ArmingError> {
    *context = Context::default();
    let Some(alias) = data
        .get("model")
        .and_then(JsonValue::as_str)
        .filter(|name| !name.is_empty())
    else {
        return Ok(());
    };
    let fields = ["metadata", "litellm_metadata", "litellm_params"]
        .into_iter()
        .filter_map(|key| {
            // Presence selects the internal bucket even when it needs to be initialized.
            let object = data.get(key)?.as_object().cloned().unwrap_or_default();
            Some((key.to_owned(), JsonValue::Object(object)))
        })
        .collect();
    let kwargs = JsonValue::Object(fields);
    let request = Object::deserialize(&kwargs)?;
    let tags = tags_from_request_kwargs(Some(&request), None);
    let Some(policy) = policy_for_model(router, alias, &tags)? else {
        return Ok(());
    };
    context.suppressed_guardrails = active;
    let Some(model) = policy.model else {
        return Ok(());
    };
    if !context.suppressed_guardrails.remove(&model) {
        tracing::warn!(guardrail = %model, "model compression guardrail is inactive");
        return Ok(());
    }
    append_model(data, kwargs, model)?;
    context.model_hop_armed = true;
    Ok(())
}

fn append_model(data: &mut JsonMap, kwargs: JsonValue, model: String) -> Result<(), ArmingError> {
    let mut slots: MetadataSlots = serde_json::from_value(kwargs)?;
    let (bucket, metadata) = get_or_create_metadata_bucket(&mut slots);
    let mut names = match metadata.shift_remove("guardrails") {
        Some(Json::List(list)) => list,
        None
        | Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::Number(_) | Json::Object(_)) => {
            Vec::new()
        }
    };
    let choice = Json::Text(model);
    if !names.contains(&choice) {
        names.push(choice);
        metadata.insert("guardrails".to_owned(), Json::List(names));
        data.insert(bucket.key().to_owned(), serde_json::to_value(metadata)?);
    }
    Ok(())
}
