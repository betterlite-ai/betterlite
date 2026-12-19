use betterlite_config::sections::drop_params::Settings;
use betterlite_models::model_capability_predicates::{
    CapabilityPredicates, CapabilityRequest, NamedCapability,
};
use betterlite_openai::compatible_wire::ChatParams;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Object, OpenAiConfig};
use thiserror::Error;

use super::Surface;
use crate::model_routes::{ParamMap, ParamValue, RouteError};
use crate::reasoning_stream::refusals::{
    REFUSED_BY_FAMILY, non_string_reasoning_effort, params_refused_while_reasoning,
    union_by_family, without_params, without_refused_effort,
};

#[derive(Debug, Error)]
pub enum MappingError {
    #[error(transparent)]
    Route(#[from] RouteError),
    #[error("request parameters could not be converted")]
    Shape(#[from] serde_json::Error),
    #[error(
        "{model} takes reasoning_effort as a string on Bedrock's Chat Completions endpoint, not {kind}. Send one of its named efforts, or set `litellm.drop_params = True` to drop it"
    )]
    Effort { model: String, kind: &'static str },
    #[error(
        "{model} doesn't support {names} while reasoning is active on Bedrock's Chat Completions endpoint. Set reasoning_effort to 'none' to send them, or set `litellm.drop_params = True` to drop them"
    )]
    Refused { model: String, names: String },
}

impl MappingError {
    pub const STATUS_CODE: u16 = 400;
}

pub struct Mapping<'call> {
    pub parent: ChatParams<'call>,
    pub model: &'call str,
    pub requested: &'call ParamMap,
    pub existing: &'call ParamMap,
    pub settings: &'call Settings,
    pub drop_params: bool,
}

#[must_use]
pub fn with_max_completion_tokens(mut params: ParamMap) -> ParamMap {
    if let Some(tokens) = params.shift_remove("max_tokens") {
        params
            .entry("max_completion_tokens".to_owned())
            .or_insert(tokens);
    }
    params
}

pub async fn supported_params<C>(
    config: &OpenAiConfig,
    catalog: &CatalogCapabilities,
    model: &str,
    capabilities: &mut C,
) -> Vec<&'static str>
where
    C: CapabilityPredicates,
{
    let refused = union_by_family(model, REFUSED_BY_FAMILY);
    let mut supported = config.supported_params(model, catalog);
    supported.retain(|name| *name != "n" && !refused.contains(*name));
    if !supported.contains(&"reasoning_effort")
        && capabilities
            .supports_factory(
                &CapabilityRequest {
                    model,
                    custom_llm_provider: Some(Surface::PROVIDER),
                },
                NamedCapability::Reasoning.key(),
            )
            .await
    {
        supported.push("reasoning_effort");
    }
    supported
}

pub async fn map_params<C>(
    request: Mapping<'_>,
    capabilities: &mut C,
) -> Result<ParamMap, MappingError>
where
    C: CapabilityPredicates,
{
    let supported = supported_params(
        request.parent.config,
        request.parent.catalog,
        request.model,
        capabilities,
    )
    .await;
    let filtered: ParamMap = request
        .requested
        .iter()
        .filter(|(name, _)| supported.contains(&name.as_str()))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let raw: Object = serde_json::from_slice(&serde_json::to_vec(&filtered)?)?;
    let mut mapped: Object = serde_json::from_slice(&serde_json::to_vec(request.existing)?)?;
    request.parent.map(request.model, &raw, &mut mapped);
    let mut result: ParamMap = serde_json::from_slice(&serde_json::to_vec(&mapped)?)?;
    // The parent dispatches get_supported_openai_params through the runtime override.
    if supported.contains(&"reasoning_effort")
        && let Some(effort) = filtered.get("reasoning_effort")
    {
        result.insert("reasoning_effort".to_owned(), effort.clone());
    }
    finish_mapping(&request, &result)
}

fn finish_mapping(request: &Mapping<'_>, mapped: &ParamMap) -> Result<ParamMap, MappingError> {
    let malformed = non_string_reasoning_effort(request.requested);
    let refused = params_refused_while_reasoning(request.model, request.requested)?;
    if !request.settings.policy.global_drop_params && !request.drop_params {
        if !malformed.is_empty() {
            return Err(MappingError::Effort {
                model: request.model.to_owned(),
                kind: effort_kind(request.requested.get("reasoning_effort")),
            });
        }
        if !refused.is_empty() {
            return Err(MappingError::Refused {
                model: request.model.to_owned(),
                names: format!(
                    "[{}]",
                    refused
                        .iter()
                        .map(|name| format!("'{name}'"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            });
        }
    }
    let dropped = malformed.union(&refused).cloned().collect();
    let aliased = with_max_completion_tokens(without_params(mapped, &dropped));
    Ok(without_refused_effort(request.model, &aliased))
}

fn effort_kind(value: Option<&ParamValue>) -> &'static str {
    match value {
        None | Some(ParamValue::Null) => "NoneType",
        Some(ParamValue::Text(_)) => "str",
        Some(ParamValue::Bool(_)) => "bool",
        Some(ParamValue::Number(number)) if !number.as_str().contains(['.', 'e', 'E']) => "int",
        Some(ParamValue::Number(_)) => "float",
        Some(ParamValue::List(_)) => "list",
        Some(ParamValue::Mapping(_)) => "dict",
    }
}
