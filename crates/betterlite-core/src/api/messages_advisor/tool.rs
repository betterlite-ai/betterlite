use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::super::messages_native_execute::error::MessagesExecuteError;
use super::super::messages_native_execute::seams::ADVISOR_TOOL_TYPE;
use super::error::raised;
use super::wire::{is_advisor_tool, text};

pub const ADVISOR_MAX_USES: i64 = 5;
pub const ADVISOR_TOOL_DESCRIPTION: &str = concat!(
    "Consult a highly intelligent advisor model when you need expert guidance, ",
    "want to verify your reasoning, or face a complex decision. ",
    "Describe your question or challenge clearly in the 'question' field.",
);
const MODEL_MISSING: &str =
    "advisor tool definition must include a 'model' field specifying the advisor model";

// The first advisor_20260301 entry of the tool list, as the fields handle reads from it.
pub struct AdvisorTool<'json> {
    pub(super) fields: &'json IndexMap<String, Json>,
}

impl<'json> AdvisorTool<'json> {
    #[must_use]
    pub fn find(tools: Option<&'json [Json]>) -> Option<Self> {
        let list = tools?;
        list.iter().find_map(|tool| match tool {
            Json::Object(fields) if text(fields, "type") == Some(ADVISOR_TOOL_TYPE) => {
                Some(Self { fields })
            }
            Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::Text(_)
            | Json::List(_)
            | Json::Object(_) => None,
        })
    }

    pub fn model(&self) -> Result<String, MessagesExecuteError> {
        match self.fields.get("model") {
            Some(Json::Text(model)) if !model.is_empty() => Ok(model.clone()),
            None | Some(Json::Null) | Some(Json::Text(_)) => {
                Err(raised("ValueError", MODEL_MISSING.to_owned()))
            }
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                Err(MessagesExecuteError::FieldType {
                    field: "model",
                    expected: "a string",
                })
            }
        }
    }

    pub fn max_uses(&self) -> Result<Option<i64>, MessagesExecuteError> {
        match self.fields.get("max_uses") {
            None | Some(Json::Null) => Ok(None),
            Some(Json::Number(number)) => match number.as_i64() {
                Some(value) => Ok(Some(value)),
                None => Err(MessagesExecuteError::FieldType {
                    field: "max_uses",
                    expected: "an integer",
                }),
            },
            Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
                Err(MessagesExecuteError::FieldType {
                    field: "max_uses",
                    expected: "an integer",
                })
            }
        }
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
