use std::iter::repeat_n;

use betterlite_models::decisions::Json;
use betterlite_router::simple_shuffle::Candidate;
use betterlite_server::routing::router_weights::parse;
use betterlite_server_inference::router_weights::select;
use betterlite_server_management::router_weight_references::settings::validate_settings_weights;
use futures_executor::block_on;
use serde::{Deserialize, Serialize};

use super::ProbeOutput;
use super::error::OperationError;
use super::random::InjectedRandom;
use super::single_candidate::Deployment;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    settings: String,
    #[serde(default)]
    padding: usize,
    #[serde(default)]
    deployments: Vec<Deployment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    status: u16,
    selected: Option<String>,
}

pub(crate) fn run(
    input: &Input,
    random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let mut body = input.settings.clone();
    body.extend(repeat_n(' ', input.padding.min(0x0010_0001)));
    let mut output = Output {
        status: 200,
        selected: None,
    };
    match parse(body.as_bytes()) {
        Err(_invalid) => output.status = 400,
        Ok(_) if input.deployments.is_empty() => {
            output.status = write_status(&body)?;
        }
        Ok(groups) => {
            let candidates: Vec<_> = input
                .deployments
                .iter()
                .map(|row| {
                    let metrics = Candidate {
                        weight: row.weight,
                        rpm: row.rpm,
                        tpm: row.tpm,
                    };
                    (row.id.as_str(), metrics)
                })
                .collect();
            let weights = groups.unwrap_or_default().remove("g").unwrap_or_default();
            let index = select(&candidates, &weights, random).map_err(|error| {
                OperationError::InvalidRequest {
                    message: error.to_string(),
                }
            })?;
            output.selected = input.deployments.get(index).map(|row| row.id.clone());
        }
    }
    Ok(ProbeOutput::RouterWeights(output))
}

fn write_status(body: &str) -> Result<u16, OperationError> {
    let settings: Json =
        serde_json::from_str(body).map_err(|error| OperationError::InvalidRequest {
            message: error.to_string(),
        })?;
    if let Err(error) = block_on(validate_settings_weights(Some(&settings), None, None, None)) {
        return error
            .status_code()
            .ok_or_else(|| OperationError::InvalidRequest {
                message: error.to_string(),
            })
            .map(|status| status.as_u16());
    }
    Ok(200)
}
