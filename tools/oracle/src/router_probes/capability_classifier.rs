use std::str::FromStr as _;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_router::capability_classifier::call::{CapabilityCall, CapabilityCompletion};
use betterlite_router::capability_classifier::decision::redact_prompt_text;
use betterlite_router::capability_classifier::service::CapabilityRequest;
use betterlite_router::llm_classifier::call::{ClassifierCallError, ClassifierReply};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

use self::output::{call_out, outcome_of};
use self::service::{invalid, service};
use self::wire::{Fields, Function, Payload, Reply};
use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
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
    let completion = Arc::new(Completion::new(&payload.reply));
    let classifier = service(payload, Arc::clone(&completion))?;
    let request = CapabilityRequest {
        prompt: &payload.prompt,
        request_kwargs: payload.request_kwargs.as_ref(),
        messages: &[],
        markers: &[],
        encrypted_task: None,
    };
    let classification = classifier
        .classify(&request)
        .await
        .map_err(|error| invalid(&error))?;
    Ok(Fields {
        outcome: Some(outcome_of(&classification)),
        calls: completion.calls().iter().map(call_out).collect(),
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

// the scripted provider: it names the one call it received and answers with the case's verdict
struct Completion {
    content: String,
    cost: Option<Decimal>,
    calls: Mutex<Vec<CapabilityCall>>,
}

impl Completion {
    fn new(reply: &Reply) -> Self {
        Self {
            content: reply.content.clone(),
            cost: reply
                .cost
                .as_deref()
                .and_then(|text| Decimal::from_str(text).ok()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<CapabilityCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl CapabilityCompletion for Completion {
    async fn complete(
        &self,
        call: &CapabilityCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.clone());
        Ok(ClassifierReply {
            content: self.content.clone(),
            cost: self.cost,
        })
    }
}
