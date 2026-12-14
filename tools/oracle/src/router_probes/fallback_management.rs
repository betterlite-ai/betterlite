use super::{ProbeOutput, error::OperationError, random::InjectedRandom};
use axum::{Json, response::IntoResponse as _};
use betterlite_server::routing::fallback_management::{fixtures::repository::Fixture, parse};
use betterlite_server_ops::fallback_management::Kind;
use futures_executor::block_on;
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    body: String,
    size: usize,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    status: u16,
    live: Option<Vec<String>>,
}
pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let yaml = "router_settings: {fallbacks: [{a: [old]}]}";
    let fixture = Fixture::load(yaml, None).map_err(|error| OperationError::InvalidRequest {
        message: error.to_string(),
    })?;
    let models = ["a", "old", "new"].map(String::from).into_iter().collect();
    fixture.rows.fail.store(true, Ordering::SeqCst);
    let service = fixture.service(Some(models));
    let mut body = input.body.as_bytes().to_vec();
    body.resize(input.size.min(0x0010_0001).max(body.len()), b' ');
    let response = match parse(&body) {
        Ok(data) => {
            block_on(service.change(&data.model, data.fallback_type, Some(data.fallback_models)))
                .map(Json)
                .into_response()
        }
        Err(error) => error.into_response(),
    };
    let status = response.status().as_u16();
    let result = block_on(service.get("a", Kind::General)).map_err(|error| {
        OperationError::InvalidRequest {
            message: error.to_string(),
        }
    })?;
    let live = result.fallback_models;
    Ok(ProbeOutput::FallbackManagement(Output { status, live }))
}
