use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_router::capability_classifier::decision::redact_prompt_text;
use betterlite_router::capability_classifier::service::CapabilityRequest;
use betterlite_router_ports::classifier_ports::RouterClassifier;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

use self::output::{call_out, outcome_of};
use self::service::{invalid, service};
use self::wire::{CallOut, Fields, Function, Payload};
use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::llm_classifier::encrypted::encrypted_task;
use crate::router_probes::llm_classifier::router::{Scripted, ScriptedRouter};
use crate::router_probes::random::InjectedRandom;

mod output;
mod service;
mod wire;

// the enum in mod.rs would otherwise carry every field of this payload inline in its largest variant
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Input(Box<Payload>);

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
    let fields = runtime.block_on(drive(&input.0))?;
    Ok(ProbeOutput::CapabilityClassifier(Output(Box::new(fields))))
}

async fn drive(payload: &Payload) -> Result<Fields, OperationError> {
    match payload.function {
        Function::Classify => classify(payload).await,
        Function::Decision => Ok(decision(payload)),
    }
}

async fn classify(payload: &Payload) -> Result<Fields, OperationError> {
    let router = Arc::new(ScriptedRouter::new(vec![Scripted {
        content: Some(payload.reply.content.clone()),
        cost: payload.reply.cost.clone(),
        timeout: false,
        hang: false,
    }]));
    let shared: Arc<ScriptedRouter> = Arc::clone(&router);
    let classifier = service(payload, Arc::new(RouterClassifier { router: shared }))?;
    let task = encrypted_task(payload.request_kwargs.as_ref())?;
    let request = CapabilityRequest {
        prompt: &payload.prompt,
        request_kwargs: payload.request_kwargs.as_ref(),
        messages: &[],
        markers: &[],
        encrypted_task: task.as_ref(),
    };
    let classification = classifier
        .classify(&request)
        .await
        .map_err(|error| invalid(&error))?;
    Ok(Fields {
        outcome: Some(outcome_of(&classification)),
        calls: router
            .calls()
            .iter()
            .map(call_out)
            .collect::<Result<Vec<CallOut>, OperationError>>()?,
        decision: None,
    })
}

fn decision(payload: &Payload) -> Fields {
    Fields {
        outcome: None,
        calls: Vec::new(),
        decision: Some(Json::Object(redact_prompt_text(
            payload.decision.clone(),
            payload.request_kwargs.as_ref(),
            false,
        ))),
    }
}
