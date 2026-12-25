use crate::router_probes::{ProbeOutput, error::OperationError, random::InjectedRandom};
use betterlite_models::model_registration::JsonObject;
use betterlite_server_inference::auto_router_preview::RoutingTest;
use betterlite_server_inference::router_preview_validation::parse;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    body: String,
    #[serde(default)]
    pad: bool,
}

// the request carrier the routing hook classifies, or the status the body validation answers
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Output {
    status: u16,
    messages: Option<Vec<JsonObject>>,
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let mut body = input.body.as_bytes().to_vec();
    if input.pad {
        body.resize(body.len().max(0x0010_0001), b' ');
    }
    let output = match parse::<RoutingTest>(&body) {
        Err(error) => Output {
            status: error.rejection().status.as_u16(),
            messages: None,
        },
        Ok(test) => match test.messages() {
            Ok(messages) => Output {
                status: 200,
                messages: Some(messages),
            },
            Err(_issue) => Output {
                status: 422,
                messages: None,
            },
        },
    };
    Ok(ProbeOutput::AutoRouterPreview(output))
}
