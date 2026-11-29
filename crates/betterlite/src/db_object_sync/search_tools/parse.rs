use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::SecretValue;
use secrecy::{ExposeSecret as _, SecretString};

use super::config::{
    API_BASE, API_KEY, ConfigSearchTool, ConfigSearchToolParams, LITELLM_PARAMS, SEARCH_PROVIDER,
    SEARCH_TOOL_ID, SEARCH_TOOL_INFO, SEARCH_TOOL_NAME,
};
use super::error::SearchToolsError;
use crate::db_object_sync::json::decision_json;

const SEARCH_TOOLS: &str = "search_tools";
const GENERAL_SETTINGS: &str = "general_settings";
const ENVIRONMENT_PREFIX: &str = "os.environ/";

// ProxyConfig.parse_search_tools: the top-level list wins, general_settings answers when it is empty, and nothing configured is None
pub fn parse_search_tools(
    config: &BTreeMap<String, JsonValue>,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<Option<Vec<ConfigSearchTool>>, SearchToolsError> {
    let Some(stored) = raw_search_tools(config)? else {
        return Ok(None);
    };
    let JsonValue::Array(entries) = stored else {
        return Err(SearchToolsError::NotAList {
            field: SEARCH_TOOLS,
        });
    };
    tracing::info!("LiteLLM: Proxy initialized with Search Tools:");
    let mut parsed = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let name = tool_name(entry);
        let provider = entry
            .get(LITELLM_PARAMS)
            .and_then(|params| params.get(SEARCH_PROVIDER))
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        tracing::info!("    {name} ({provider})");
        match config_tool(entry, index, secrets, environment) {
            Ok(tool) => parsed.push(tool),
            Err(error) => {
                tracing::error!("Error parsing search tool {name}: {error}");
            }
        }
    }
    if parsed.is_empty() {
        return Ok(None);
    }
    Ok(Some(parsed))
}

fn raw_search_tools(
    config: &BTreeMap<String, JsonValue>,
) -> Result<Option<&JsonValue>, SearchToolsError> {
    if let Some(stored) = config.get(SEARCH_TOOLS)
        && is_configured(stored)
    {
        return Ok(Some(stored));
    }
    match config.get(GENERAL_SETTINGS) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Object(settings)) => Ok(settings
            .get(SEARCH_TOOLS)
            .filter(|stored| is_configured(*stored))),
        Some(_) => Err(SearchToolsError::NotAnObject {
            field: String::from(GENERAL_SETTINGS),
        }),
    }
}

// LiteLLM reads the lookups through `if not value`, so null and an empty list mean the key is not configured
fn is_configured(value: &JsonValue) -> bool {
    if value.is_null() {
        return false;
    }
    value.as_array().is_none_or(|entries| !entries.is_empty())
}

fn tool_name(entry: &JsonValue) -> &str {
    entry
        .get(SEARCH_TOOL_NAME)
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
}

fn required_text(
    value: Option<&JsonValue>,
    field: &'static str,
) -> Result<String, SearchToolsError> {
    let Some(stored) = value else {
        return Err(SearchToolsError::Missing { field });
    };
    match stored {
        JsonValue::String(text) => Ok(text.clone()),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_) => Err(SearchToolsError::NotText { field }),
    }
}

fn config_tool(
    entry: &JsonValue,
    index: usize,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<ConfigSearchTool, SearchToolsError> {
    let JsonValue::Object(fields) = entry else {
        return Err(SearchToolsError::NotAnObject {
            field: format!("{SEARCH_TOOLS}[{index}]"),
        });
    };
    let search_tool_name = required_text(fields.get(SEARCH_TOOL_NAME), SEARCH_TOOL_NAME)?;
    let params = fields
        .get(LITELLM_PARAMS)
        .ok_or(SearchToolsError::Missing {
            field: LITELLM_PARAMS,
        })?;
    let search_tool_id = optional_text(fields.get(SEARCH_TOOL_ID).cloned(), SEARCH_TOOL_ID)?;
    let search_tool_info = tool_info(fields.get(SEARCH_TOOL_INFO))?;
    let litellm_params = config_params(resolved_params(params, secrets, environment)?)?;
    Ok(ConfigSearchTool {
        search_tool_id,
        search_tool_name,
        litellm_params,
        search_tool_info,
    })
}

fn resolved_params(
    params: &JsonValue,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, JsonValue>, SearchToolsError> {
    let JsonValue::Object(fields) = params else {
        return Err(SearchToolsError::NotAnObject {
            field: String::from(LITELLM_PARAMS),
        });
    };
    let mut resolved = BTreeMap::new();
    for (key, value) in fields {
        resolved.insert(
            key.clone(),
            resolve_param(key, value, secrets, environment)?,
        );
    }
    Ok(resolved)
}

fn config_params(
    mut resolved: BTreeMap<String, JsonValue>,
) -> Result<ConfigSearchToolParams, SearchToolsError> {
    let search_provider =
        required_text(resolved.remove(SEARCH_PROVIDER).as_ref(), SEARCH_PROVIDER)?;
    let api_key = optional_text(resolved.remove(API_KEY), API_KEY)?.map(SecretString::from);
    let api_base = optional_text(resolved.remove(API_BASE), API_BASE)?;
    let extra = resolved
        .into_iter()
        .map(|(key, value)| (key, decision_json(&value)))
        .collect();
    Ok(ConfigSearchToolParams {
        search_provider,
        api_key,
        api_base,
        extra,
    })
}

fn tool_info(value: Option<&JsonValue>) -> Result<Option<Json>, SearchToolsError> {
    match value {
        None | Some(JsonValue::Null) => Ok(None),
        Some(value @ JsonValue::Object(_)) => Ok(Some(decision_json(value))),
        Some(_) => Err(SearchToolsError::NotAnObject {
            field: String::from(SEARCH_TOOL_INFO),
        }),
    }
}

fn optional_text(
    value: Option<JsonValue>,
    field: &'static str,
) -> Result<Option<String>, SearchToolsError> {
    match value {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(text)) => Ok(Some(text)),
        Some(_) => Err(SearchToolsError::NotTextOrNull { field }),
    }
}

// get_secret for an os.environ/ value in litellm_params, which leaves every other value as it was sent
fn resolve_param(
    key: &str,
    value: &JsonValue,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<JsonValue, SearchToolsError> {
    let JsonValue::String(text) = value else {
        return Ok(value.clone());
    };
    if !text.starts_with(ENVIRONMENT_PREFIX) {
        return Ok(value.clone());
    }
    let name = text.replace(ENVIRONMENT_PREFIX, "");
    let resolved = secrets
        .get_secret(environment, &name, None)
        .map_err(|source| SearchToolsError::Secret {
            field: key.to_owned(),
            source,
        })?;
    Ok(match resolved {
        Some(SecretValue::Text(secret)) => JsonValue::String(secret.expose_secret().to_owned()),
        Some(SecretValue::Bool(flag)) => JsonValue::Bool(flag),
        None => JsonValue::Null,
    })
}
