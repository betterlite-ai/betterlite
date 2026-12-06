use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_router::classifier_verdict::call::RequestKwargs;
use betterlite_router::complexity_scoring::decision::RoutingDecisionCause;
use betterlite_router::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply,
};
use betterlite_router::llm_classifier::error::ClassifierError;
use betterlite_router::llm_classifier::outcome::ClassifierOutcome;
use betterlite_router::llm_classifier::service::{ClassifierRequest, ClassifierService};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;
use tokio::sync::Notify;

use self::encrypted::encrypted_task;
use self::output::{call_out, outcome_of};
use self::service::{image_message, invalid, service};
use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

mod encrypted;
mod output;
mod service;

// the enum in mod.rs would otherwise carry every field of this payload inline in its largest variant
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Input(Box<Payload>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Payload {
    kind: Kind,
    threshold: Option<String>,
    margin: Option<String>,
    cooldown_millis: String,
    code_weight: String,
    simple_weight: String,
    prompt: String,
    inline_image: bool,
    request_kwargs: Option<RequestKwargs>,
    replies: Vec<Reply>,
    steps: Vec<Step>,
}

impl Default for Payload {
    fn default() -> Self {
        Self {
            kind: Kind::Llm,
            threshold: None,
            margin: None,
            cooldown_millis: "30000".to_owned(),
            code_weight: "0.3".to_owned(),
            simple_weight: "0.0".to_owned(),
            prompt: String::new(),
            inline_image: false,
            request_kwargs: None,
            replies: Vec::new(),
            steps: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    #[default]
    Llm,
    HeuristicFirst,
    Hybrid,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Reply {
    tier: Option<String>,
    cost: Option<String>,
    timeout: bool,
    hang: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Step {
    advance_ms: u64,
    detach: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Output(Box<Fields>);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Fields {
    outcomes: Vec<Outcome>,
    calls: Vec<CallOut>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Outcome {
    tier: Option<String>,
    score: Option<String>,
    signals: Vec<String>,
    cause: Option<RoutingDecisionCause>,
    cost: Option<String>,
    cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CallOut {
    model: String,
    origin: Option<String>,
    session_id: Option<String>,
    logging_off: Option<bool>,
    masked: Json,
    user_parts: Vec<String>,
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| invalid(&error))?;
    let fields = runtime.block_on(drive(input.0.as_ref()))?;
    Ok(ProbeOutput::LlmClassifier(Output(Box::new(fields))))
}

type Detached<'future> =
    Pin<Box<dyn Future<Output = Result<ClassifierOutcome, ClassifierError>> + Send + 'future>>;

async fn drive(payload: &Payload) -> Result<Fields, OperationError> {
    let completion = Arc::new(Completion::new(payload.replies.clone()));
    let clock = Arc::new(AtomicU64::new(0));
    let service = service(payload, Arc::clone(&completion), Arc::clone(&clock))?;
    let messages = if payload.inline_image {
        vec![image_message()?]
    } else {
        Vec::new()
    };
    let steps = if payload.steps.is_empty() {
        vec![Step::default()]
    } else {
        payload.steps.clone()
    };
    let task = encrypted_task(payload)?;
    let request = ClassifierRequest {
        prompt: &payload.prompt,
        system_prompt: None,
        request_kwargs: payload.request_kwargs.as_ref(),
        messages: &messages,
        markers: &[],
        encrypted_task: task.as_ref(),
    };
    let results = run_steps(&service, &completion, &clock, &steps, &request).await?;
    let calls: Vec<CallOut> = completion.calls().iter().map(call_out).collect();
    Ok(Fields {
        outcomes: results.into_iter().flatten().collect(),
        calls,
    })
}

// every step in order; a detached call stays in flight until the scripted provider is released
async fn run_steps(
    service: &ClassifierService,
    completion: &Completion,
    clock: &AtomicU64,
    steps: &[Step],
    request: &ClassifierRequest<'_>,
) -> Result<Vec<Option<Outcome>>, OperationError> {
    let mut results: Vec<Option<Outcome>> = steps.iter().map(|_step| None).collect();
    let mut pending: Vec<(usize, Detached<'_>)> = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        clock.fetch_add(step.advance_ms, Ordering::SeqCst);
        let mut call: Detached<'_> = Box::pin(service.classify(request));
        if step.detach {
            // poll the call once so it reaches its provider await, then keep it in flight
            let polled = poll_fn(|cx| match call.as_mut().poll(cx) {
                Poll::Ready(result) => Poll::Ready(Some(result)),
                Poll::Pending => Poll::Ready(None),
            })
            .await;
            match polled {
                Some(result) => record(&mut results, index, recorded(result)?),
                None => pending.push((index, call)),
            }
        } else {
            record(&mut results, index, recorded(call.await)?);
        }
    }
    completion.release.notify_waiters();
    for (index, call) in pending {
        record(&mut results, index, recorded(call.await)?);
    }
    Ok(results)
}

fn record(results: &mut [Option<Outcome>], index: usize, outcome: Outcome) {
    if let Some(slot) = results.get_mut(index) {
        *slot = Some(outcome);
    }
}

fn recorded(result: Result<ClassifierOutcome, ClassifierError>) -> Result<Outcome, OperationError> {
    match result {
        Ok(outcome) => Ok(outcome_of(&outcome)),
        Err(ClassifierError::Cancelled) => Ok(Outcome {
            tier: None,
            score: None,
            signals: Vec::new(),
            cause: None,
            cost: None,
            cancelled: true,
        }),
        Err(error) => Err(invalid(&error)),
    }
}

struct Completion {
    replies: Mutex<VecDeque<Reply>>,
    calls: Mutex<Vec<ClassifierCall>>,
    release: Notify,
}

impl Completion {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            calls: Mutex::new(Vec::new()),
            release: Notify::new(),
        }
    }

    fn calls(&self) -> Vec<ClassifierCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ClassifierCompletion for Completion {
    async fn complete(
        &self,
        call: &ClassifierCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.clone());
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_default();
        if reply.hang {
            self.release.notified().await;
        }
        if reply.timeout {
            return Err(ClassifierCallError::Timeout);
        }
        let Some(tier) = reply.tier else {
            return Err(ClassifierCallError::Failed {
                message: "the scripted classifier failed".to_owned(),
            });
        };
        Ok(ClassifierReply {
            content: format!("{{\"tier\": \"{tier}\"}}"),
            cost: reply
                .cost
                .as_deref()
                .and_then(|text| Decimal::from_str(text).ok()),
        })
    }
}
