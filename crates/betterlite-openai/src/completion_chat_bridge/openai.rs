use std::mem;

use betterlite_models::params::classification::CHAT_STANDARD_PARAMETER_NAMES;
use betterlite_models::params::{CallType, ParameterError, ParameterPolicy, map_listed_parameters};
use serde_json::Value;

use super::reasoning::Reasoning;
use crate::chat::ChatRequest;
use crate::chat::deployment::ChatDeployment;
use crate::openai_base_config::{CatalogCapabilities, Object};
use crate::reasoning_models::{
    DropParams, ReasoningError, ReasoningPolicy, gpt_5, o_series, select_policy,
};
use crate::text_completion_execution::catalog::CompletionCatalog;
use crate::text_completion_request::CompletionRequest;

#[must_use]
pub fn uses_model_policy(
    request: &CompletionRequest,
    model: &str,
    sets: &CompletionCatalog,
) -> bool {
    let fields = &request.passthrough;
    if fields.contains_key("extra_body")
        || fields.contains_key("base_model")
        || request.logprobs.is_some()
    {
        return true;
    }
    let catalog = CatalogCapabilities {
        chat_models: sets.chat_models.clone(),
        text_models: sets.text_models.clone(),
    };
    matches!(
        select_policy(model, &catalog),
        ReasoningPolicy::OSeries | ReasoningPolicy::Gpt5 | ReasoningPolicy::Gpt5Search
    )
}

pub async fn prepare<Supports>(
    request: &mut ChatRequest,
    deployment: &ChatDeployment,
    config: &Reasoning<'_>,
    paths: &[String],
    supports: Supports,
) -> Result<(), ParameterError>
where
    Supports: Fn(Option<&str>) -> Option<Vec<String>> + Send + Sync,
{
    let hint = request.passthrough.shift_remove("base_model");
    let base = hint.as_ref().and_then(Value::as_str);
    let (native, accepted) = parameter_lists(config, base, &supports).await;
    if request.passthrough.shift_remove("logprobs").is_some() {
        request.logprobs = Some(true);
    }
    // Generic preparation owns message serialization and transport fields.
    let messages = mem::take(&mut request.messages);
    let mut fields = serde_json::to_value(&*request)
        .and_then(serde_json::from_value)
        .map_err(|source| ParameterError::Encode { source })?;
    let policy = parameter_policy(&fields, deployment, paths)?;
    let input = validate(&mut fields, config.model, &accepted, &policy)?;
    let mapped = mapped_fields(config, input, &native, &policy).await?;
    // Only the mapped fields need to pass through the generic OpenAI parameter validator.
    let names = mapped.keys().cloned().map(Value::String).collect();
    fields.insert("allowed_openai_params".to_owned(), Value::Array(names));
    // LiteLLM applies flat drops before mapping, so a name the mapper wrote stays.
    let drops = paths
        .iter()
        .filter(|path| !mapped.contains_key(*path))
        .cloned()
        .map(Value::String)
        .collect();
    fields.insert("additional_drop_params".to_owned(), Value::Array(drops));
    fields.extend(mapped);
    let mut prepared: ChatRequest = serde_json::from_value(Value::Object(fields))
        .map_err(|source| ParameterError::Encode { source })?;
    prepared.messages = messages;
    prepared.retain_stream_usage = request.retain_stream_usage;
    *request = prepared;
    Ok(())
}

fn parameter_policy(
    fields: &Object,
    deployment: &ChatDeployment,
    paths: &[String],
) -> Result<ParameterPolicy, ParameterError> {
    let allowed = fields
        .get("allowed_openai_params")
        .cloned()
        .unwrap_or(Value::Null);
    let list: Option<Vec<String>> =
        serde_json::from_value(allowed).map_err(|source| ParameterError::Encode { source })?;
    let call_drop = fields.get("drop_params").and_then(Value::as_bool);
    Ok(ParameterPolicy {
        drop_params: deployment.global_drop_params
            || call_drop.or(deployment.drop_policy.drop_params) == Some(true),
        additional_drop_params: paths
            .iter()
            .filter(|name| !name.contains('.') && !name.contains('['))
            .cloned()
            .collect(),
        allowed_openai_params: list.unwrap_or_default(),
    })
}

fn validate(
    fields: &mut Object,
    model: &str,
    accepted: &[String],
    policy: &ParameterPolicy,
) -> Result<Object, ParameterError> {
    let names: Vec<_> = CHAT_STANDARD_PARAMETER_NAMES
        .iter()
        .copied()
        .filter(|name| accepted.iter().any(|key| key == *name))
        .collect();
    let given = CHAT_STANDARD_PARAMETER_NAMES
        .iter()
        .copied()
        .filter(|name| !matches!(*name, "stream" | "stream_options" | "metadata"))
        .filter_map(|name| fields.remove_entry(name))
        .collect();
    let parameters = serde_json::from_value(Value::Object(given))
        .map_err(|source| ParameterError::Encode { source })?;
    let validated =
        map_listed_parameters(&names, model, CallType::ChatCompletion, &parameters, policy)?;
    Ok(validated.standard.into_iter().collect())
}

// The deployment's config lists the hint's parameters too, with the hint read as given.
async fn parameter_lists<Supports>(
    config: &Reasoning<'_>,
    base: Option<&str>,
    supports: &Supports,
) -> (Vec<String>, Vec<String>)
where
    Supports: Fn(Option<&str>) -> Option<Vec<String>> + Sync,
{
    let reasoned = reasoning_params(config, config.model).await;
    let hinted = match base {
        Some(name) if reasoned.is_some() => reasoning_params(config, name).await,
        Some(name) => supports(Some(name)),
        None => None,
    };
    let native = reasoned.unwrap_or_else(|| supports(None).unwrap_or_default());
    let mut accepted = native.clone();
    for listed in hinted.into_iter().flatten() {
        if !accepted.contains(&listed) {
            accepted.push(listed);
        }
    }
    (native, accepted)
}

// OpenAI's O-series and GPT-5 configs read capabilities through the live, alias-expanded catalog.
async fn reasoning_params(config: &Reasoning<'_>, model: &str) -> Option<Vec<String>> {
    let mut flags = &config.flags;
    let mut resolver = flags;
    let catalog = &config.catalog;
    let listed = match select_policy(config.model, catalog) {
        ReasoningPolicy::OSeries => {
            o_series::supported_params(&mut flags, &mut resolver, model, catalog).await
        }
        ReasoningPolicy::Gpt5 | ReasoningPolicy::Gpt5Search => {
            gpt_5::supported_params(&mut flags, model, catalog).await
        }
        ReasoningPolicy::Audio | ReasoningPolicy::Base => return None,
    };
    Some(listed.into_iter().map(str::to_owned).collect())
}

async fn mapped_fields(
    config: &Reasoning<'_>,
    mut input: Object,
    native: &[String],
    policy: &ParameterPolicy,
) -> Result<Object, ParameterError> {
    let drop_params = DropParams {
        global: false,
        request: policy.drop_params,
    };
    let mut mapped = reasoning_map(config, &mut input, drop_params)
        .await
        .map_err(|error| ParameterError::Unsupported {
            model: config.model.to_owned(),
            names: vec![error.to_string()],
        })?;
    for (name, value) in input {
        if native.contains(&name) || policy.allowed_openai_params.contains(&name) {
            mapped.entry(name).or_insert(value);
        }
    }
    Ok(mapped)
}

async fn reasoning_map(
    config: &Reasoning<'_>,
    input: &mut Object,
    drop_params: DropParams,
) -> Result<Object, ReasoningError> {
    let mut mapped = Object::new();
    let mut flags = &config.flags;
    match select_policy(config.model, &config.catalog) {
        ReasoningPolicy::OSeries => {
            let mut resolver = flags;
            let mut mapping = o_series::Mapping {
                model: config.model,
                non_default_params: input,
                optional_params: &mut mapped,
                drop_params,
                catalog: &config.catalog,
            };
            o_series::map_params(&mut flags, &mut resolver, &mut mapping).await?;
        }
        ReasoningPolicy::Gpt5 | ReasoningPolicy::Gpt5Search => {
            let mut mapping = gpt_5::Mapping {
                model: config.model,
                non_default_params: input,
                optional_params: &mut mapped,
                drop_params,
                catalog: &config.catalog,
            };
            gpt_5::map_params(&mut flags, &mut mapping).await?;
        }
        ReasoningPolicy::Audio | ReasoningPolicy::Base => {}
    }
    Ok(mapped)
}
