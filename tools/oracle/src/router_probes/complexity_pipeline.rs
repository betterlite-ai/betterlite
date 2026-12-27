use std::collections::BTreeMap;
use std::sync::PoisonError;

use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::message_content::Message;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::complexity_pipeline::fixtures::scenario::{Mode, Scenario};
use betterlite_router::router_predicates::JsonMap;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

use super::ProbeOutput;
use super::error::OperationError;
use super::random::InjectedRandom;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Input(Box<Case>);

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Case {
    mode: Mode,
    messages: Vec<Message>,
    resolved: Option<Vec<ChatMessage>>,
    default_model: Option<String>,
    windows: BTreeMap<String, u64>,
    vision: Vec<String>,
    unhealthy: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Output(Box<Report>);

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Report {
    model: String,
    tier: Option<Json>,
    cause: Option<Json>,
    signals: Option<Json>,
    messages: Option<Vec<Message>>,
    probes: Vec<String>,
    chosen: Option<Json>,
    adaptive: Option<Json>,
    status_code: u16,
    code: Option<String>,
}

pub(crate) fn run(
    input: &Input,
    random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let case = &input.0;
    let defaults = Scenario::default();
    let scene = Scenario {
        mode: case.mode,
        default_model: case.default_model.clone(),
        vision: case.vision.clone(),
        unhealthy: case.unhealthy.clone(),
        windows: case.windows.clone(),
        ..defaults
    };
    let mut kwargs = JsonMap::new();
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| OperationError::InvalidRequest {
            message: error.to_string(),
        })?;
    let result = runtime
        .block_on(scene.run(
            &case.messages,
            case.resolved.as_deref(),
            &mut kwargs,
            random,
        ))
        .map_err(|error| OperationError::InvalidRequest {
            message: error.to_string(),
        })?
        .ok_or_else(|| OperationError::InvalidRequest {
            message: "expected a routing decision".to_owned(),
        })?;
    let probes = scene
        .probes
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    Ok(ProbeOutput::ComplexityPipeline(Output(Box::new(report(
        result.response,
        probes,
        &kwargs,
    )))))
}

fn report(response: PreRoutingResponse, probes: Vec<String>, kwargs: &JsonMap) -> Report {
    let decision = response.routing_decision.unwrap_or_default();
    let metadata = object(kwargs, "metadata");
    Report {
        model: response.model,
        tier: decision.get("tier").cloned(),
        cause: decision.get("cause").cloned(),
        signals: decision.get("signals").cloned(),
        messages: response.messages,
        probes,
        chosen: metadata.get("adaptive_router_chosen_model").cloned(),
        adaptive: object(&metadata, "adaptive_router_decision")
            .get("chosen_model")
            .cloned(),
        status_code: 200,
        code: None,
    }
}

fn object(fields: &JsonMap, name: &str) -> JsonMap {
    if let Some(Json::Object(value)) = fields.get(name) {
        return value.clone();
    }
    JsonMap::new()
}
