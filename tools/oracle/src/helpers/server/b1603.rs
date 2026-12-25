use std::fmt::Display;

use betterlite_server_management::tag_writes::decode::decode_tag_request;
use serde::Deserialize;
use serde_json::json;

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Input {
    body: serde_json::Value,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let body = serde_json::to_vec(&input.body).map_err(failure)?;
        let decoded = decode_tag_request(&body).map_err(failure)?;
        let fields_set = serde_json::to_value(&decoded.supplied).map_err(failure)?;
        let dump = serde_json::to_value(decoded.model_dump()).map_err(failure)?;
        Ok(json!({ "fields_set": fields_set, "dump": dump }))
    }
}

fn failure<Message>(message: Message) -> Box<HelperError>
where
    Message: Display,
{
    Box::new(HelperError {
        class: "ValidationError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: message.to_string(),
    })
}
