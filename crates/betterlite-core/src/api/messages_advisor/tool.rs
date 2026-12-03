use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;

use super::super::messages_native_execute::error::MessagesExecuteError;
use super::super::messages_native_execute::seams::ADVISOR_TOOL_TYPE;
use super::error::raised;
use super::wire::{Wire, owned, project_tool};

pub const ADVISOR_MAX_USES: i64 = 5;
pub const ADVISOR_TOOL_DESCRIPTION: &str = concat!(
    "Consult a highly intelligent advisor model when you need expert guidance, ",
    "want to verify your reasoning, or face a complex decision. ",
    "Describe your question or challenge clearly in the 'question' field.",
);
const MODEL_MISSING: &str =
    "advisor tool definition must include a 'model' field specifying the advisor model";

// One advisor_20260301 tool, projected from the tool list the interceptor receives.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct AdvisorConfig {
    #[serde(rename = "type")]
    pub(crate) kind: Option<Wire<String>>,
    pub(crate) model: Option<Wire<String>>,
    pub(crate) max_uses: Option<Wire<i64>>,
    pub(crate) api_key: Option<Wire<SecretString>>,
    pub(crate) api_base: Option<Wire<String>>,
}

// t.get("type") == ANTHROPIC_ADVISOR_TOOL_TYPE, read through the config record.
pub fn advisor_config(
    tools: Option<&[Json]>,
) -> Result<Option<AdvisorConfig>, MessagesExecuteError> {
    for tool in tools.unwrap_or(&[]) {
        let Wire::Value(config) = project_tool::<Wire<AdvisorConfig>>(tool)? else {
            continue;
        };
        if matches!(&config.kind, Some(Wire::Value(kind)) if kind.as_str() == ADVISOR_TOOL_TYPE) {
            return Ok(Some(config));
        }
    }
    Ok(None)
}

// advisor_tool.get("model") or "", refused when the tool names no model.
pub fn advisor_model(config: &AdvisorConfig) -> Result<String, MessagesExecuteError> {
    match owned(config.model.as_ref(), "model", "a string")? {
        Some(value) if !value.is_empty() => Ok(value),
        Some(_) | None => Err(raised("ValueError", MODEL_MISSING.to_owned())),
    }
}

fn is_advisor_tool(tool: &Json) -> bool {
    match project_tool::<Wire<AdvisorConfig>>(tool) {
        Ok(Wire::Value(config)) => {
            matches!(&config.kind, Some(Wire::Value(kind)) if kind.as_str() == ADVISOR_TOOL_TYPE)
        }
        Ok(Wire::Other(_)) | Err(_) => false,
    }
}

// Every advisor tool becomes the synthetic function tool the provider understands.
pub fn executor_tools(tools: &[Json]) -> Vec<Json> {
    tools
        .iter()
        .map(|tool| {
            if is_advisor_tool(tool) {
                synthetic_advisor_tool()
            } else {
                tool.clone()
            }
        })
        .collect()
}

pub fn synthetic_advisor_tool() -> Json {
    let mut question = IndexMap::new();
    question.insert("type".to_owned(), Json::Text("string".to_owned()));
    question.insert(
        "description".to_owned(),
        Json::Text("The question or challenge you want guidance on.".to_owned()),
    );
    let mut properties = IndexMap::new();
    properties.insert("question".to_owned(), Json::Object(question));
    let mut schema = IndexMap::new();
    schema.insert("type".to_owned(), Json::Text("object".to_owned()));
    schema.insert("properties".to_owned(), Json::Object(properties));
    schema.insert(
        "required".to_owned(),
        Json::List(vec![Json::Text("question".to_owned())]),
    );
    let mut tool = IndexMap::new();
    tool.insert("name".to_owned(), Json::Text("advisor".to_owned()));
    tool.insert(
        "description".to_owned(),
        Json::Text(ADVISOR_TOOL_DESCRIPTION.to_owned()),
    );
    tool.insert("input_schema".to_owned(), Json::Object(schema));
    Json::Object(tool)
}
