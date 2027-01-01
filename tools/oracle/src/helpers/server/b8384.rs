use std::collections::BTreeMap;

use betterlite::db_object_sync::search_tools::config::ConfigSearchTool;
use betterlite::db_object_sync::search_tools::merge::{MergedSearchTool, merge_search_tools};
use betterlite::db_object_sync::search_tools::parse::parse_search_tools;
use betterlite_db::search_tools::convert::tool::SearchTool as StoredSearchTool;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::runtime::Builder;

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    Parse {
        config: BTreeMap<String, Value>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Merge {
        config: BTreeMap<String, Value>,
        db_search_tools: Vec<Value>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let lookup = SecretLookup::environment_only();
        let (config, env) = match input {
            Input::Parse { config, env } | Input::Merge { config, env, .. } => (config, env),
        };
        let parsed = Builder::new_current_thread()
            .build()?
            .block_on(parse_search_tools(config, &lookup, env))
            .or_value_error()?;
        match input {
            Input::Parse { .. } => {
                let rendered = match parsed {
                    Some(tools) => tools_json(&tools)?,
                    None => Value::Null,
                };
                Ok(json!({"search_tools": rendered}))
            }
            Input::Merge {
                db_search_tools, ..
            } => {
                let database: Vec<StoredSearchTool> =
                    serde_json::from_value(Value::Array(db_search_tools.clone()))?;
                let merged = merge_search_tools(parsed.as_deref().unwrap_or_default(), &database);
                let mut rendered = Vec::new();
                for tool in merged {
                    rendered.push(match tool {
                        MergedSearchTool::Config(config_tool) => config_tool_json(&config_tool)?,
                        MergedSearchTool::Database(stored_tool) => {
                            serde_json::to_value(stored_tool)?
                        }
                    });
                }
                Ok(json!({"search_tools": Value::Array(rendered)}))
            }
        }
    }
}

fn tools_json(tools: &[ConfigSearchTool]) -> Result<Value, Box<HelperError>> {
    let mut rendered = Vec::new();
    for tool in tools {
        rendered.push(config_tool_json(tool)?);
    }
    Ok(Value::Array(rendered))
}

// SearchToolTypedDict as parse_search_tools returns it: the four top-level keys and every litellm_params entry
fn config_tool_json(tool: &ConfigSearchTool) -> Result<Value, Box<HelperError>> {
    let mut params = Map::new();
    params.insert(
        String::from("search_provider"),
        Value::String(tool.litellm_params.search_provider.clone()),
    );
    if let Some(key) = &tool.litellm_params.api_key {
        params.insert(
            String::from("api_key"),
            Value::String(key.expose_secret().to_owned()),
        );
    }
    if let Some(base) = &tool.litellm_params.api_base {
        params.insert(String::from("api_base"), Value::String(base.clone()));
    }
    for (key, value) in &tool.litellm_params.extra {
        params.insert(key.clone(), serde_json::to_value(value)?);
    }
    let mut fields = Map::new();
    if let Some(id) = &tool.search_tool_id {
        fields.insert(String::from("search_tool_id"), Value::String(id.clone()));
    }
    fields.insert(
        String::from("search_tool_name"),
        Value::String(tool.search_tool_name.clone()),
    );
    fields.insert(String::from("litellm_params"), Value::Object(params));
    if let Some(info) = &tool.search_tool_info {
        fields.insert(
            String::from("search_tool_info"),
            serde_json::to_value(info)?,
        );
    }
    Ok(Value::Object(fields))
}
