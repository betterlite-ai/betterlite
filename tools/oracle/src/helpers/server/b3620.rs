use std::collections::BTreeMap;

use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::bedrock_llm_route::{agent_runtime_disabled, is_agent_runtime_route};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
pub(crate) enum Input {
    AgentRuntimeRoute {
        endpoints: Vec<String>,
    },
    AgentRuntimeDisabled {
        general_settings: BTreeMap<String, Value>,
    },
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let result = match input {
            Input::AgentRuntimeRoute { endpoints } => Value::Array(
                endpoints
                    .iter()
                    .map(|endpoint| Value::Bool(is_agent_runtime_route(endpoint)))
                    .collect(),
            ),
            Input::AgentRuntimeDisabled { general_settings } => {
                Value::Bool(agent_runtime_disabled(general_settings))
            }
        };
        Ok(json!({ "result": result }))
    }
}
