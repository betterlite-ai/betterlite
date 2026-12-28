use std::collections::BTreeMap;

use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::mock_response::MockResponse;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_secret_managers::secret_lookup::text_to_bool;
use secrecy::{ExposeSecret as _, SecretString};

// The executor needs a key before the process router is installed. Its environment already contains YAML exports.
pub(crate) fn file_id(
    config: &Config,
    index: usize,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let ConfigValue::List(entries) = config.document.values.get("model_list")? else {
        return None;
    };
    let ConfigValue::Object(entry) = entries.get(index)? else {
        return None;
    };
    let ConfigValue::Object(fields) = entry.get("litellm_params")? else {
        return None;
    };
    let row = config.model_list.get(index)?;
    let mut params = JsonObject::new();
    for (name, value) in fields {
        let field = if let ConfigValue::Text(reference) = value
            && let Some(variable) = reference.strip_prefix("os.environ/")
            && config.environment_variables.contains_key(variable)
            && let Some(raw) = loaded_reference(config, index, name)
        {
            text_to_bool(&raw).map_or(Json::Text(raw), Json::Bool)
        } else {
            resolved(value, env, true)
        };
        params.insert(name.clone(), field);
    }
    Some(generate_model_id(&row.model_name, &params))
}

// ConfigLoader and its sections captured these values before YAML exports replaced their references.
fn loaded_reference(config: &Config, index: usize, field: &str) -> Option<String> {
    let params = &config.model_list.get(index)?.litellm_params;
    let secret = |value: &SecretString| value.expose_secret().to_owned();
    let aws = config.sections.bedrock_settings.deployments.get(index);
    match field {
        "api_key" => params.api_key.as_ref().map(secret),
        "model" => params.model.clone(),
        "api_base" => params.api_base.clone(),
        "api_version" => params.api_version.clone(),
        "timeout" => params.timeout.as_ref().map(ToString::to_string),
        "stream_timeout" => params.stream_timeout.as_ref().map(ToString::to_string),
        "max_retries" => params.max_retries.as_ref().map(ToString::to_string),
        "rpm" => params.rpm.as_ref().map(ToString::to_string),
        "tpm" => params.tpm.as_ref().map(ToString::to_string),
        "weight" => params.weight.as_ref().map(ToString::to_string),
        "custom_llm_provider" => config
            .sections
            .provider_resolution
            .deployments
            .get(index)?
            .clone(),
        "aws_access_key_id" => aws?.access_key_id.as_ref().map(secret),
        "aws_secret_access_key" => aws?.secret_access_key.as_ref().map(secret),
        "aws_session_token" => aws?.session_token.as_ref().map(secret),
        "aws_web_identity_token" => aws?.web_identity_token.as_ref().map(secret),
        "aws_region_name" => aws?.region_name.clone(),
        "aws_session_name" => aws?.session_name.clone(),
        "aws_profile_name" => aws?.profile_name.clone(),
        "aws_role_name" => aws?.role_name.clone(),
        "aws_sts_endpoint" => aws?.sts_endpoint.clone(),
        "aws_external_id" => aws?.external_id.clone(),
        _ => section_reference(config, index, field),
    }
}

fn section_reference(config: &Config, index: usize, field: &str) -> Option<String> {
    let sections = &config.sections;
    match field {
        "request_timeout" => sections
            .routing_timeouts
            .deployments
            .get(index)?
            .request_timeout
            .as_ref()
            .map(ToString::to_string),
        "keepalive_seconds" => match sections.assistant_keepalive.deployments.get(index)? {
            Some(PingSetting::Text(text)) => Some(text.clone()),
            Some(PingSetting::Seconds(_)) | None => None,
        },
        "mock_response" => match sections.mock_response.deployments.get(index)? {
            Some(MockResponse::Text(text)) => Some(text.clone()),
            Some(MockResponse::Object(_) | MockResponse::Numbers(_)) | None => None,
        },
        "max_parallel_requests" => sections
            .deployment_clients
            .deployments
            .get(index)?
            .max_parallel_requests
            .as_ref()
            .map(ToString::to_string),
        "realtime_protocol" => sections
            .realtime_deployments
            .deployments
            .get(index)?
            .clone(),
        "use_xai_oauth" => sections
            .xai_oauth_settings
            .deployments
            .get(index)
            .map(ToString::to_string),
        _ => request_reference(config, index, field),
    }
}

fn resolved(value: &ConfigValue, env: &BTreeMap<String, String>, mapping: bool) -> Json {
    match value {
        ConfigValue::Null => Json::Null,
        ConfigValue::Bool(flag) => Json::Bool(*flag),
        ConfigValue::Number(number) => Json::Number(number.clone()),
        ConfigValue::Text(text) => {
            let Some(name) = text.strip_prefix("os.environ/").filter(|_| mapping) else {
                return Json::Text(text.clone());
            };
            let Some(raw) = env.get(name) else {
                return Json::Null;
            };
            text_to_bool(raw).map_or_else(|| Json::Text(raw.clone()), Json::Bool)
        }
        ConfigValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), resolved(item, env, mapping)))
                .collect(),
        ),
        // Only objects directly in a list have their references resolved by router_boot.
        ConfigValue::List(items) => Json::List(
            items
                .iter()
                .map(|item| resolved(item, env, mapping && matches!(item, ConfigValue::Object(_))))
                .collect(),
        ),
    }
}

// RouterHandle::install_from_config builds from the typed entries in RouterParts order. A mock or Bedrock row also has its provider's own executor key.
pub(crate) fn startup_ids(
    config: &Config,
    env: &BTreeMap<String, String>,
) -> BTreeMap<String, usize> {
    let mut parts = RouterParts::from_config(config, false, RouterConstruction::default());
    let mut ids = BTreeMap::new();
    let mut files = BTreeMap::new();
    let mut explicit = BTreeMap::new();
    for (index, entry) in parts.entries.iter_mut().enumerate() {
        if let Some(Json::Text(id)) = entry.model_info.get("id") {
            explicit.insert(id.clone(), index);
            continue;
        }
        ids.entry(generate_model_id(&entry.model_name, &entry.litellm_params))
            .or_insert(index);
        if let Some(key) = file_id(config, index, env) {
            files.insert(key, index);
        }
        let params = &mut entry.litellm_params;
        let declared = params.len();
        restore_user_params(config, index, params);
        if params.len() != declared {
            ids.insert(generate_model_id(&entry.model_name, params), index);
        }
    }
    // A partial typed entry can hash to the complete file ID of a different row in the same group.
    ids.extend(files);
    ids.extend(explicit);
    ids
}

// User admission appends these section values to RouterParts in this order before generating the id.
fn restore_user_params(config: &Config, index: usize, params: &mut JsonObject) {
    let sections = &config.sections;
    if let Some(Some(provider)) = sections.provider_resolution.deployments.get(index) {
        params.insert(
            "custom_llm_provider".to_owned(),
            Json::Text(provider.clone()),
        );
    }
    if let Some(patterns) = sections
        .tag_matchers
        .deployments
        .get(index)
        .and_then(|row| row.tag_regex.as_ref())
    {
        let tags = patterns.iter().cloned().map(Json::Text).collect();
        params.insert("tag_regex".to_owned(), Json::List(tags));
    }
    if let Some(limits) = sections.auth_limit_inputs.deployments.get(index) {
        for (key, value) in [
            (
                "default_api_key_rpm_limit",
                &limits.default_api_key_rpm_limit,
            ),
            (
                "default_api_key_tpm_limit",
                &limits.default_api_key_tpm_limit,
            ),
        ] {
            if let Some(limit) = value {
                params.insert(key.to_owned(), limit.clone());
            }
        }
    }
}

// Filtering inactive rows changes catalog positions, but leaves deployment identities intact.
pub(super) fn catalog_ids(
    config: &Config,
    catalog: &DeploymentCatalog,
    aliases: &BTreeMap<String, usize>,
) -> BTreeMap<String, usize> {
    let mut ids = BTreeMap::new();
    for spec in &catalog.models {
        if matches!(spec.model_info.get("db_model"), Some(Json::Bool(true))) {
            continue;
        }
        let Some(Json::Text(model)) = spec.litellm_params.get("model") else {
            continue;
        };
        let Some(id) = spec.id() else { continue };
        let Some(&index) = aliases.get(id) else {
            continue;
        };
        let Some(row) = config.model_list.get(index) else {
            continue;
        };
        if spec.model_name == row.model_name && row.litellm_params.model.as_ref() == Some(model) {
            ids.insert(id.to_owned(), index);
        }
    }
    ids
}

fn request_reference(config: &Config, index: usize, field: &str) -> Option<String> {
    let params = config
        .sections
        .deployment_request_params
        .deployments
        .get(index)?;
    match field {
        "user" => params.user.clone(),
        "service_tier" => params.service_tier.clone(),
        "reasoning_effort" => params.reasoning_effort.clone(),
        "prompt_cache_key" => params.prompt_cache_key.clone(),
        "prompt_cache_retention" => params.prompt_cache_retention.clone(),
        "safety_identifier" => params.safety_identifier.clone(),
        "verbosity" => params.verbosity.clone(),
        "temperature" => params.temperature.as_ref().map(ToString::to_string),
        "top_p" => params.top_p.as_ref().map(ToString::to_string),
        "n" => params.choice_count.as_ref().map(ToString::to_string),
        "max_tokens" => params.max_tokens.as_ref().map(ToString::to_string),
        "max_completion_tokens" => params
            .max_completion_tokens
            .as_ref()
            .map(ToString::to_string),
        "presence_penalty" => params.presence_penalty.as_ref().map(ToString::to_string),
        "frequency_penalty" => params.frequency_penalty.as_ref().map(ToString::to_string),
        "seed" => params.seed.as_ref().map(ToString::to_string),
        "top_logprobs" => params.top_logprobs.as_ref().map(ToString::to_string),
        "parallel_tool_calls" => params.parallel_tool_calls.as_ref().map(ToString::to_string),
        "logprobs" => params.logprobs.as_ref().map(ToString::to_string),
        "store" => params.store.as_ref().map(ToString::to_string),
        _ => None,
    }
}
