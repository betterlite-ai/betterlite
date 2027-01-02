mod fixtures;

use crate::router_probes::{ProbeOutput, error::OperationError, random::InjectedRandom};
use betterlite_models::model_registration::JsonObject;
use betterlite_server::routing::auto_router_preview::route_probe;
use betterlite_server_inference::router_preview_validation::MAX_BYTES;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    body: String,
    #[serde(default)]
    pad: bool,
    preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Output {
    status: u16,
    body: Option<JsonObject>,
    preview_status: Option<u16>,
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let mut body = input.body.as_bytes().to_vec();
    if input.pad {
        body.resize(body.len().max(MAX_BYTES.saturating_add(1)), b' ');
    }
    let parsed = route_probe(&body).ok().map(|request| request.body);
    Ok(ProbeOutput::AutoRouterPreview(Output {
        status: if parsed.is_some() { 200 } else { 422 },
        body: parsed,
        preview_status: input.preview.as_deref().map(fixtures::status).transpose()?,
    }))
}
