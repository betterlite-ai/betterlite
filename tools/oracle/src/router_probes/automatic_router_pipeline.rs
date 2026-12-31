mod fixtures;

use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::routing_probe_ipc::OPERATION_DEADLINE;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::compaction_history::contracts::Surface;
use betterlite_router::pre_routing_registry::Request;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_decision_headers::{apply_quality_headers, complexity_headers};
use betterlite_server::routing::automatic_router_pipeline::ServerHook;
use futures_util::future::join_all;
use rand::{Rng, SeedableRng as _, rngs::StdRng};
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use self::fixtures::{Recorded, fixture};
use super::ProbeOutput;
use super::error::OperationError;
use super::random::InjectedRandom;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    model_list: Vec<Json>,
    turn: Box<Turn>,
    reload_delay_ms: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Script {
    model_list: Vec<Json>,
    turns: Vec<Turn>,
    caller_hash: Option<String>,
    pin_key: Option<String>,
    mode: Mode,
    surface: Surface,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    model: String,
    request_kwargs: JsonMap,
    messages: Option<Vec<Message>>,
    input: Option<Json>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Sequential,
    Attempts,
    Concurrent,
    CancelFirst,
}

#[derive(Debug, Serialize)]
pub(crate) struct Trace {
    outcomes: Vec<Output>,
    pin: Option<Json>,
    provider_requests: Vec<Recorded>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Output(Box<Outcome>);

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Outcome {
    model: Option<String>,
    messages_kept: Option<bool>,
    decision: Option<JsonMap>,
    attributions: usize,
    status: Option<u16>,
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reload_completed: Option<bool>,
    headers: BTreeMap<String, String>,
    request_kwargs: JsonMap,
}

pub(crate) fn run(
    input: &Input,
    random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let script = Script {
        model_list: input.model_list.clone(),
        turns: vec![(*input.turn).clone()],
        caller_hash: None,
        pin_key: None,
        mode: Mode::Sequential,
        surface: Surface::Chat,
    };
    let Some(mut result) = execute(&script, random)?.outcomes.pop() else {
        return Err(invalid("missing turn"));
    };
    result.0.reload_completed = Some(fixtures::reload_completed(input.reload_delay_ms)?);
    Ok(ProbeOutput::AutomaticRouterPipeline(result))
}

pub(crate) fn execute(
    input: &Script,
    random: &mut (dyn Rng + Send),
) -> Result<Trace, OperationError> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(invalid)?;
    runtime.block_on(drive(input, random))
}

async fn drive(input: &Script, random: &mut (dyn Rng + Send)) -> Result<Trace, OperationError> {
    let environment = fixture(input).await?;
    let state = &environment.state;
    let provider = &environment.provider;
    let Some(router) = state.shared.router.get() else {
        return Err(invalid("router not installed"));
    };
    let service = ServerHook {
        state,
        router: &router,
        caller: environment.caller.as_ref(),
        eligibility: provider.as_ref(),
        surface: input.surface,
        compaction: None,
        model_hop_armed: false,
        on_decision: None,
        deadline: Instant::now() + OPERATION_DEADLINE,
    };
    let (outcomes, pin) = turns(&service, input, provider.cancel.as_ref(), random).await?;
    let provider_requests = provider
        .sent
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Ok(Trace {
        outcomes,
        pin,
        provider_requests,
    })
}

async fn turns(
    service: &ServerHook<'_>,
    input: &Script,
    cancel: Option<&CancellationToken>,
    random: &mut (dyn Rng + Send),
) -> Result<(Vec<Output>, Option<Json>), OperationError> {
    let mut outcomes: Vec<Output> = Vec::new();
    let mut pin = None;
    let mut turns = input.turns.iter();
    if input.mode == Mode::Concurrent {
        let calls = turns.by_ref().take(2).map(|row| async move {
            let mut draw = StdRng::seed_from_u64(1);
            attempt(service, row, row.request_kwargs.clone(), None, &mut draw).await
        });
        for answer in join_all(calls).await {
            outcomes.push(answer?);
        }
        let key = input
            .pin_key
            .as_ref()
            .ok_or_else(|| invalid("missing pin key"))?;
        pin = service.state.shared.cache.async_get_cache(key, false).await;
    }
    for (index, turn) in turns.enumerate() {
        let kwargs = match outcomes.last() {
            Some(previous) if input.mode == Mode::Attempts => previous.0.request_kwargs.clone(),
            Some(_) | None => turn.request_kwargs.clone(),
        };
        outcomes.push(attempt(service, turn, kwargs, cancel.filter(|_| index == 0), random).await?);
    }
    Ok((outcomes, pin))
}

async fn attempt(
    service: &ServerHook<'_>,
    turn: &Turn,
    mut kwargs: JsonMap,
    cancel: Option<&CancellationToken>,
    random: &mut (dyn Rng + Send),
) -> Result<Output, OperationError> {
    let request = Request::default();
    let call = HookCall {
        model: &turn.model,
        request_kwargs: &mut kwargs,
        messages: turn.messages.as_deref(),
        input: turn.input.as_ref(),
        specific_deployment: false,
        request: &request,
    };
    let count = AtomicUsize::new(0);
    let observe = || {
        count.fetch_add(1, Ordering::Relaxed);
    };
    let observed = ServerHook {
        on_decision: Some(&observe),
        ..*service
    };
    let future = Box::pin(observed.hook(call, None, random));
    let result = match cancel {
        Some(token) => token.run_until_cancelled(future).await,
        None => Some(future.await),
    };
    output(turn, kwargs, result, count.into_inner())
}

fn output(
    turn: &Turn,
    kwargs: JsonMap,
    result: Option<Result<Option<PreRoutingResponse>, HookError>>,
    attributions: usize,
) -> Result<Output, OperationError> {
    let mut outcome = Outcome {
        attributions,
        decision: None,
        headers: decision_headers(&kwargs)?,
        request_kwargs: kwargs,
        status: result.as_ref().map(|_| 200),
        model: None,
        messages_kept: None,
        code: None,
        reload_completed: None,
    };
    match result.transpose() {
        Ok(Some(Some(answer))) => {
            outcome.model = Some(answer.model);
            outcome.decision = answer.routing_decision;
            outcome.messages_kept = Some(answer.messages == turn.messages);
        }
        Ok(Some(None) | None) => {}
        Err(HookError::Raised { class }) => {
            let meta = class.metadata();
            outcome.status = Some(meta.status_code);
            outcome.code = meta.openai_code;
        }
        Err(error) => return Err(invalid(error)),
    }
    Ok(Output(Box::new(outcome)))
}

fn decision_headers(kwargs: &JsonMap) -> Result<BTreeMap<String, String>, OperationError> {
    let request = transcode(kwargs).map_err(invalid)?;
    let mut quality = BTreeMap::new();
    apply_quality_headers(&mut quality, &request);
    let mut headers = complexity_headers(&request);
    headers.extend(transcode::<_, BTreeMap<String, String>>(&quality).map_err(invalid)?);
    Ok(headers)
}

fn invalid<E>(error: E) -> OperationError
where
    E: Display,
{
    OperationError::InvalidRequest {
        message: error.to_string(),
    }
}
