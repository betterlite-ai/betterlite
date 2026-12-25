use crate::router_probes::{ProbeOutput, error::OperationError, random::InjectedRandom};
use betterlite_models::model_registration::JsonObject;
use betterlite_server_inference::{
    auto_router_preview::route_probe,
    router_preview_validation::{MAX_BYTES, error::PreviewError},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    body: String,
    #[serde(default)]
    pad: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Output {
    status: u16,
    body: Option<JsonObject>,
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let mut body = input.body.as_bytes().to_vec();
    if input.pad {
        body.resize(body.len().max(MAX_BYTES.saturating_add(1)), b' ');
    }
    let output = match route_probe(&body) {
        Ok(request) => Output {
            status: 200,
            body: Some(request.body),
        },
        Err(error @ (PreviewError::TooLarge | PreviewError::Body(_) | PreviewError::Plugin(_))) => {
            Output {
                status: error.rejection().status.as_u16(),
                body: None,
            }
        }
        Err(error) => {
            return Err(OperationError::InvalidRequest {
                message: error.to_string(),
            });
        }
    };
    Ok(ProbeOutput::AutoRouterPreview(output))
}
