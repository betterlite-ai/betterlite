use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_passthrough::passthrough_reply::headers::merge_stream_headers;
use serde::Deserialize;
use serde_json::json;

pub(crate) struct Op;

#[derive(Deserialize)]
pub(crate) struct Input {
    upstream: Option<Vec<(String, String)>>,
    custom: Vec<(String, String)>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let merged = merge_stream_headers(input.upstream.as_deref(), &input.custom);
        Ok(json!({ "result": merged }))
    }
}
