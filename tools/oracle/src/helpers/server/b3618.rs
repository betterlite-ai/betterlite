use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::passthrough_route_helpers::streaming::is_streaming_body;
use betterlite_server::passthrough_route_helpers::target_url::provider_target_url;
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
pub(crate) enum Input {
    StreamingBody { body: Value },
    TargetUrl { base: String, endpoint: String },
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let result = match input {
            Input::StreamingBody { body } => Value::Bool(is_streaming_body(body)),
            Input::TargetUrl { base, endpoint } => {
                Value::String(provider_target_url(base, endpoint).or_value_error()?)
            }
        };
        Ok(json!({ "result": result }))
    }
}
