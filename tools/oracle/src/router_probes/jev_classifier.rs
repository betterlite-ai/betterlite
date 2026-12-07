use std::collections::BTreeMap;

use betterlite_router::classifier_verdict::call::RequestKwargs;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

use self::service::invalid;
use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

mod harness;
mod output;
mod service;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Input(Box<Payload>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Payload {
    model: String,
    instructions: Option<String>,
    timeout_ms: u64,
    cooldown_millis: String,
    circuit_breaker_enabled: bool,
    deployment_name: Option<String>,
    api_key: Option<String>,
    api_base: Option<String>,
    env_api_key: Option<String>,
    env_api_base: Option<String>,
    prompt: String,
    request_kwargs: Option<RequestKwargs>,
    tiers: BTreeMap<String, Vec<String>>,
    tier_definitions: Option<Vec<Definition>>,
    fallback_tier: Option<String>,
    replies: Vec<Reply>,
    steps: Vec<Step>,
}

impl Default for Payload {
    fn default() -> Self {
        Self {
            model: "jev-latest".to_owned(),
            instructions: None,
            timeout_ms: 3000,
            cooldown_millis: "30000".to_owned(),
            circuit_breaker_enabled: true,
            deployment_name: None,
            api_key: None,
            api_base: None,
            env_api_key: None,
            env_api_base: None,
            prompt: String::new(),
            request_kwargs: None,
            tiers: BTreeMap::new(),
            tier_definitions: None,
            fallback_tier: None,
            replies: Vec::new(),
            steps: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Definition {
    name: String,
    description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Reply {
    status: u16,
    body: Option<String>,
    pad_to_bytes: Option<usize>,
    timeout: bool,
    hang: bool,
    model: Option<String>,
    choice: Option<String>,
    confidence: Option<String>,
    probabilities: IndexMap<String, String>,
    cost: Option<String>,
    provider: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

impl Default for Reply {
    fn default() -> Self {
        Self {
            status: 200,
            body: None,
            pad_to_bytes: None,
            timeout: false,
            hang: false,
            model: None,
            choice: None,
            confidence: None,
            probabilities: IndexMap::new(),
            cost: None,
            provider: None,
            input_tokens: None,
            output_tokens: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Step {
    advance_ms: u64,
    cancel: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Output(Box<Fields>);

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| invalid(&error))?;
    let fields = runtime.block_on(harness::drive(input.0.as_ref()))?;
    Ok(ProbeOutput::JevClassifier(Output(Box::new(fields))))
}
