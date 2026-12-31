use std::mem;

use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::model_catalog_keys::strip_model_name;
use betterlite_models::params::classification::CHAT_STANDARD_PARAMETER_NAMES;
use betterlite_models::params::{CallType, ParameterError, ParameterPolicy, map_listed_parameters};
use serde_json::Value;

use super::reasoning::Reasoning;
use crate::chat::ChatRequest;
use crate::chat::deployment::ChatDeployment;
use crate::openai_base_config::{CatalogCapabilities, Object};
use crate::reasoning_models::{
    DropParams, ProviderResolution, ReasoningPolicy, gpt_5, o_series, select_policy,
};
use crate::text_completion_request::CompletionRequest;

#[must_use]
pub fn uses_model_policy(
    request: &CompletionRequest,
    model: &str,
    catalog: &CatalogCapabilities,
) -> bool {
    let fields = &request.passthrough;
    fields.contains_key("extra_body")
        || fields.contains_key("base_model")
        || request.logprobs.is_some()
        || matches!(
            select_policy(model, catalog),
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
    Supports: Fn(Option<&str>) -> Option<Vec<String>>,
{
    let hint = request.passthrough.shift_remove("base_model");
    let base = hint.as_ref().and_then(Value::as_str);
    // Name checks read the hint as given, and catalog flags read the row its alias names.
    let canonical = base.and_then(|name| {
        let split = name.strip_prefix("openai/").unwrap_or(name);
        let stripped = strip_model_name(split, Some("openai"), get_bedrock_base_model);
        let candidates = [
            format!("openai/{split}"),
            name.to_owned(),
            split.to_owned(),
            format!("openai/{stripped}"),
            stripped,
        ];
        candidates
            .iter()
            .filter_map(|key| (&config.flags).resolve_provider(key))
            .find(|entry| entry.provider.is_empty() || entry.provider == "openai")
    });
    let native = supports(None).unwrap_or_default();
    let mut accepted = base.and_then(|name| supports(Some(name)));
    if let Some(entry) = canonical.filter(|entry| Some(entry.model.as_str()) != base) {
        let listed = accepted.get_or_insert_with(Vec::new);
        for name in supports(Some(&entry.model)).unwrap_or_default() {
            if !listed.contains(&name) {
                listed.push(name);
            }
        }
    }
    if request.passthrough.shift_remove("logprobs").is_some() {
        request.logprobs = Some(true);
    }
    // Generic preparation owns message serialization and transport fields.
    let messages = mem::take(&mut request.messages);
    let mut fields = serde_json::to_value(&*request)
        .and_then(serde_json::from_value)
        .map_err(|source| ParameterError::Encode { source })?;
    let policy = parameter_policy(&fields, deployment, paths)?;
    let input = validate(
        &mut fields,
        config.model,
        accepted.as_deref().unwrap_or(&native),
        &policy,
    )?;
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

async fn mapped_fields(
    config: &Reasoning<'_>,
    mut input: Object,
    native: &[String],
    policy: &ParameterPolicy,
) -> Result<Object, ParameterError> {
    let mut mapped = Object::new();
    let given: Vec<String> = input.keys().cloned().collect();
    let drop_params = DropParams {
        global: false,
        request: policy.drop_params,
    };
    let mut flags = &config.flags;
    let outcome = match select_policy(config.model, &config.catalog) {
        ReasoningPolicy::OSeries => {
            let mut resolver = flags;
            let mut mapping = o_series::Mapping {
                model: config.model,
                non_default_params: &mut input,
                optional_params: &mut mapped,
                drop_params,
                catalog: &config.catalog,
            };
            o_series::map_params(&mut flags, &mut resolver, &mut mapping).await
        }
        ReasoningPolicy::Gpt5 | ReasoningPolicy::Gpt5Search => {
            let model = format!("openai/{}", config.model);
            let mut mapping = gpt_5::Mapping {
                model: &model,
                non_default_params: &mut input,
                optional_params: &mut mapped,
                drop_params,
                catalog: &config.catalog,
            };
            gpt_5::map_params(&mut flags, &mut mapping).await
        }
        ReasoningPolicy::Audio | ReasoningPolicy::Base => Ok(()),
    };
    outcome.map_err(|error| ParameterError::Unsupported {
        model: config.model.to_owned(),
        names: vec![error.to_string()],
    })?;
    let kept = |name: &String| native.contains(name) || policy.allowed_openai_params.contains(name);
    // The mapper reads bare catalog rows, so a copied input must also be on the deployment's own list; a name it generated stays.
    mapped.retain(|name, _| kept(name) || !given.contains(name));
    for (name, value) in input {
        if kept(&name) {
            mapped.entry(name).or_insert(value);
        }
    }
    Ok(mapped)
}
