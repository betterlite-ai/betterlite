use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;

use super::super::messages_native_execute::error::MessagesExecuteError;
use super::super::messages_native_execute::seams::ADVISOR_TOOL_TYPE;
use super::error::raised;
use super::wire::{Wire, project};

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
    kind: Option<Wire<String>>,
    model: Option<Wire<String>>,
    max_uses: Option<Wire<i64>>,
    api_key: Option<Wire<SecretString>>,
    api_base: Option<Wire<String>>,
}

// t.get("type") == ANTHROPIC_ADVISOR_TOOL_TYPE, read through the config record.
pub fn advisor_config(
    tools: Option<&[Json]>,
) -> Result<Option<AdvisorConfig>, MessagesExecuteError> {
    for tool in tools.unwrap_or(&[]) {
        let Wire::Value(config) = project::<Wire<AdvisorConfig>>(tool)? else {
            continue;
        };
        if matches!(&config.kind, Some(Wire::Value(kind)) if kind.as_str() == ADVISOR_TOOL_TYPE) {
            return Ok(Some(config));
        }
    }
    Ok(None)
}

impl AdvisorConfig {
    pub fn model(&self) -> Result<String, MessagesExecuteError> {
        match &self.model {
            Some(Wire::Value(value)) if !value.is_empty() => Ok(value.clone()),
            Some(Wire::Other(_)) => Err(MessagesExecuteError::FieldType {
                field: "model",
                expected: "a string",
            }),
            None | Some(Wire::Value(_)) => Err(raised("ValueError", MODEL_MISSING.to_owned())),
        }
    }

    pub fn max_uses(&self) -> Result<Option<i64>, MessagesExecuteError> {
        match &self.max_uses {
            None => Ok(None),
            Some(Wire::Value(value)) => Ok(Some(*value)),
            Some(Wire::Other(_)) => Err(MessagesExecuteError::FieldType {
                field: "max_uses",
                expected: "an integer",
            }),
        }
    }

    pub fn api_key(&self) -> Result<Option<&SecretString>, MessagesExecuteError> {
        match &self.api_key {
            None => Ok(None),
            Some(Wire::Value(value)) => Ok(Some(value)),
            Some(Wire::Other(_)) => Err(MessagesExecuteError::FieldType {
                field: "api_key",
                expected: "a string",
            }),
        }
    }

    pub fn api_base(&self) -> Result<Option<String>, MessagesExecuteError> {
        match &self.api_base {
            None => Ok(None),
            Some(Wire::Value(value)) => Ok(Some(value.clone())),
            Some(Wire::Other(_)) => Err(MessagesExecuteError::FieldType {
                field: "api_base",
                expected: "a string",
            }),
        }
    }
}

fn is_advisor_tool(tool: &Json) -> bool {
    match project::<Wire<AdvisorConfig>>(tool) {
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
