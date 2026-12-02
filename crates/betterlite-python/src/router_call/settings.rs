use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::{ModelEntry, deployment_inputs};
use betterlite_router::deployment_identity::params::litellm_params;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::targets::validate_fallbacks;
use betterlite_router::retry_policy::policy::RetryPolicy;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_sdk::router_completion::RouterSettings;
use serde_json::Number;
use uuid::Uuid;

use super::convert::{
    ConvertError, boolean_field, integer_field, list_field, number_field, object_field, parse_json,
    text_field,
};

// Router.__init__'s defaults for the settings the native text carries (litellm/router.py L1055-L1133).
const DEFAULT_ALLOWED_FAILS: i64 = 3;
const DEFAULT_COOLDOWN_SECONDS: f64 = 5.0;
const DEFAULT_NUM_RETRIES: i64 = 2;
const DEFAULT_ROUTING_STRATEGY: &str = "simple-shuffle";
const CACHING_GROUPS: &str = "caching_groups";
const TIMEOUT: &str = "timeout";

// Every key the router settings text may carry; a key outside this list is refused by name.
const KNOWN_SETTINGS: [&str; 14] = [
    "allowed_fails",
    "cache_responses",
    "content_policy_fallbacks",
    "context_window_fallbacks",
    "cooldown_time",
    "default_litellm_params",
    "default_priority",
    "expose_router_debug_in_errors",
    "fallbacks",
    "model_list",
    "num_retries",
    "retry_policy",
    "routing_strategy",
    "timeout",
];

// Everything one NativeRouter needs from its settings text, already typed.
pub(crate) struct RouterConfig {
    pub(crate) deployments: Vec<DeploymentSpec>,
    pub(crate) settings: RouterSettings,
    pub(crate) num_retries: i64,
    pub(crate) retry_policy: Option<RetryPolicy>,
    pub(crate) cooldown_time: f64,
}

pub(crate) fn parse(text: &str) -> Result<RouterConfig, ConvertError> {
    let parsed = parse_json(text)?;
    let Json::Object(fields) = parsed else {
        return Err(ConvertError::Field {
            field: "the settings",
            expected: "a JSON object",
        });
    };
    for key in fields.keys() {
        if !KNOWN_SETTINGS.contains(&key.as_str()) {
            return Err(ConvertError::UnknownSetting(key.clone()));
        }
    }
    let deployments = build_deployments(&model_entries(&fields)?)?;
    // the strategy name is validated here; B016's dispatcher that acts on it is not built yet.
    let _routing_strategy = routing_strategy(&fields)?;
    let fallbacks = fallbacks_field(&fields, "fallbacks", true)?;
    let context_window_fallbacks = fallbacks_field(&fields, "context_window_fallbacks", false)?;
    let content_policy_fallbacks = fallbacks_field(&fields, "content_policy_fallbacks", true)?;
    let settings = RouterSettings {
        cache_responses: boolean_field(&fields, "cache_responses")?.unwrap_or(false),
        default_priority: integer_field(&fields, "default_priority")?,
        default_litellm_params: default_litellm_params(&fields)?,
        fallbacks,
        context_window_fallbacks,
        content_policy_fallbacks,
        expose_router_debug_in_errors: boolean_field(&fields, "expose_router_debug_in_errors")?
            .unwrap_or(false),
    };
    // allowed_fails is read and type-checked now; the cooldown task that acts on it is not built yet.
    let _allowed_fails = integer_field(&fields, "allowed_fails")?.unwrap_or(DEFAULT_ALLOWED_FAILS);
    Ok(RouterConfig {
        deployments,
        settings,
        num_retries: integer_field(&fields, "num_retries")?.unwrap_or(DEFAULT_NUM_RETRIES),
        retry_policy: retry_policy(&fields)?,
        cooldown_time: number_field(&fields, "cooldown_time")?.unwrap_or(DEFAULT_COOLDOWN_SECONDS),
    })
}

// routing_strategy_init validates the name and litellm's ValueError names the valid ones.
fn routing_strategy(fields: &JsonObject) -> Result<RoutingStrategy, ConvertError> {
    let name = text_field(fields, "routing_strategy")?
        .unwrap_or_else(|| String::from(DEFAULT_ROUTING_STRATEGY));
    RoutingStrategy::parse(&name).map_err(|error| ConvertError::Settings(error.to_string()))
}

// set_model_list: every entry becomes a deployment, with the id and pricing Deployment.__init__ adds.
fn model_entries(fields: &JsonObject) -> Result<Vec<ModelEntry>, ConvertError> {
    let Some(items) = list_field(fields, "model_list")? else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let Json::Object(entry) = item else {
            return Err(ConvertError::Field {
                field: "model_list",
                expected: "a list of objects",
            });
        };
        let model_name = text_field(&entry, "model_name")?.ok_or(ConvertError::Field {
            field: "model_name",
            expected: "a string",
        })?;
        let params = object_field(&entry, "litellm_params")?.ok_or(ConvertError::Field {
            field: "litellm_params",
            expected: "a JSON object",
        })?;
        let model_info = object_field(&entry, "model_info")?.unwrap_or_default();
        let extra = entry
            .iter()
            .filter(|(key, _value)| {
                !matches!(key.as_str(), "model_name" | "litellm_params" | "model_info")
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        entries.push(ModelEntry {
            model_name,
            litellm_params: params,
            model_info,
            extra,
        });
    }
    Ok(entries)
}

fn build_deployments(entries: &[ModelEntry]) -> Result<Vec<DeploymentSpec>, ConvertError> {
    let mut deployments = Vec::new();
    for input in deployment_inputs(entries) {
        let params = litellm_params(&input.litellm_params)
            .map_err(|error| ConvertError::Settings(error.to_string()))?;
        let spec = DeploymentSpec::new(
            input.model_name,
            params,
            input.model_info,
            input.extra,
            || Uuid::new_v4().to_string(),
        )
        .map_err(|error| ConvertError::Settings(error.to_string()))?;
        deployments.push(spec);
    }
    Ok(deployments)
}

// Router.validate_fallbacks runs for the regular and content-policy lists, never for the context-window one.
fn fallbacks_field(
    fields: &JsonObject,
    key: &'static str,
    validate: bool,
) -> Result<Json, ConvertError> {
    let Some(entries) = list_field(fields, key)? else {
        return Ok(Json::Null);
    };
    if validate {
        validate_fallbacks(Some(&entries))
            .map_err(|error| ConvertError::Settings(error.to_string()))?;
    }
    Ok(Json::List(entries))
}

// Router.__init__ L1126-L1133: the caller's defaults plus timeout, max_retries and the caching_groups bucket.
fn default_litellm_params(fields: &JsonObject) -> Result<JsonObject, ConvertError> {
    let mut defaults = object_field(fields, "default_litellm_params")?.unwrap_or_default();
    defaults
        .entry(String::from(TIMEOUT))
        .or_insert(timeout_setting(fields)?);
    defaults
        .entry(String::from("max_retries"))
        .or_insert(Json::Number(Number::from(0_i64)));
    let bucket = defaults
        .entry(String::from("metadata"))
        .or_insert_with(|| Json::Object(JsonObject::new()));
    if matches!(bucket, Json::Null) {
        *bucket = Json::Object(JsonObject::new());
    }
    let Json::Object(metadata) = bucket else {
        return Err(ConvertError::Field {
            field: "default_litellm_params.metadata",
            expected: "a JSON object",
        });
    };
    // caching_groups is not part of the native settings text, so the key keeps LiteLLM's None.
    metadata.insert(String::from(CACHING_GROUPS), Json::Null);
    Ok(defaults)
}

// The timeout argument is passed through as given: a number, a string or absent (written as null).
fn timeout_setting(fields: &JsonObject) -> Result<Json, ConvertError> {
    match fields.get(TIMEOUT) {
        Some(given @ (Json::Number(_) | Json::Text(_))) => Ok(given.clone()),
        None | Some(Json::Null) => Ok(Json::Null),
        Some(Json::Bool(_) | Json::List(_) | Json::Object(_)) => Err(ConvertError::Field {
            field: TIMEOUT,
            expected: "a number or a string",
        }),
    }
}

// RetryPolicy(**retry_policy): pydantic ignores a key the model does not declare.
fn retry_policy(fields: &JsonObject) -> Result<Option<RetryPolicy>, ConvertError> {
    let Some(raw) = object_field(fields, "retry_policy")? else {
        return Ok(None);
    };
    let mut policy = RetryPolicy::default();
    for (key, value) in raw {
        let slot = match key.as_str() {
            "BadRequestErrorRetries" => &mut policy.bad_request,
            "AuthenticationErrorRetries" => &mut policy.authentication,
            "TimeoutErrorRetries" => &mut policy.timeout,
            "RateLimitErrorRetries" => &mut policy.rate_limit,
            "ContentPolicyViolationErrorRetries" => &mut policy.content_policy,
            "InternalServerErrorRetries" => &mut policy.internal_server,
            "ServiceUnavailableErrorRetries" => &mut policy.service_unavailable,
            "NotFoundErrorRetries" => &mut policy.not_found,
            "DefaultRetries" => &mut policy.fallback,
            _ => continue,
        };
        *slot = match value {
            Json::Null => None,
            Json::Number(number) => Some(number.as_i64().ok_or_else(|| {
                ConvertError::Settings(format!("the retry_policy.{key} value must be an integer"))
            })?),
            Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
                return Err(ConvertError::Settings(format!(
                    "the retry_policy.{key} value must be an integer"
                )));
            }
        };
    }
    Ok(Some(policy))
}
