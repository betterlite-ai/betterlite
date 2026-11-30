use std::collections::BTreeMap;

use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use serde_json::Value;
use tokio::runtime::Builder;

mod fixtures;
mod flows;

const CALL_ID: &str = "b3615-call";
const PATH: &str = "/custom";
const BODY: &str = "upstream";

// A bool on the wire; the newtype keeps struct_excessive_bools off the case input.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(transparent)]
struct Flag(bool);

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Input {
    operation: String,
    general_settings: JsonMap,
    user_model: Option<String>,
    temperature: Option<f64>,
    request_timeout: Option<f64>,
    model_alias_map: BTreeMap<String, String>,
    aliases: BTreeMap<String, String>,
    model_names: Vec<String>,
    default_deployment: Flag,
    deployment_names: Vec<String>,
    recognized: Vec<String>,
    answer: Value,
    target: String,
    adapter_resolves: Flag,
    custom_headers: BTreeMap<String, String>,
    include_subpath: Flag,
    is_streaming_request: Flag,
    default_query_params: Option<BTreeMap<String, String>>,
    ping_seconds: Option<f64>,
    request_body: String,
    subpath: Option<String>,
    state_custom_body: Option<Value>,
    state_raw_body: Option<String>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().build().or_value_error()?;
        if input.operation == "create_route" {
            runtime.block_on(flows::route(input))
        } else {
            runtime.block_on(flows::chat(input))
        }
    }
}
