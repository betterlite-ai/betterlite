mod provider;

use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex, PoisonError};

use crate::routing_probe_ipc::OPERATION_DEADLINE;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::compaction_history::contracts::Surface;
use betterlite_router::complexity_pipeline::fixtures::scenario::Scenario;
use betterlite_router::pre_routing_registry::Request;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_decision_headers::{apply_quality_headers, complexity_headers};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server::routing::automatic_router_pipeline::ServerHook;
use betterlite_server::routing::strategy_registration::start_with_classifier;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::server::inputs::StartupOutputs;
use betterlite_server::server::shared_state::shared_from_startup;
use betterlite_server::state::ServerState;
use futures_util::future::join_all;
use rand::{Rng, SeedableRng as _, rngs::StdRng};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::runtime::Builder;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use self::provider::{Provider, Recorded};
use super::ProbeOutput;
use super::error::OperationError;
use super::random::InjectedRandom;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    model_list: Vec<Json>,
    turn: Box<Turn>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Script {
    model_list: Vec<Json>,
    turns: Vec<Turn>,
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
    status: Option<u16>,
    code: Option<String>,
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
        mode: Mode::Sequential,
        surface: Surface::Chat,
    };
    let Some(result) = execute(&script, random)?.outcomes.pop() else {
        return Err(invalid("missing turn"));
    };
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

async fn setup(
    models: &[Json],
    provider: Arc<Provider>,
) -> Result<Arc<ServerState>, OperationError> {
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let document = json!({"model_list":models}).to_string();
    let config = loader.load(&document).map_err(invalid)?;
    let executor =
        chat_executor(&config, &loader.lookup, StdRng::seed_from_u64(1)).map_err(invalid)?;
    let startup = StartupOutputs::in_memory(&executor.model_cost).map_err(invalid)?;
    let shared = shared_from_startup(&config, &executor, startup, &TaskTracker::new(), false)
        .await
        .map_err(invalid)?;
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    parts.entries = transcode(models).map_err(invalid)?;
    let router = ProxyRouter::build(parts).map_err(invalid)?;
    if !shared.router.install(router) {
        return Err(invalid("the in-memory router is already installed"));
    }
    let state = Arc::new(ServerState::new(&config, Arc::new(executor), shared));
    start_with_classifier(&state, provider, None)
        .await
        .map_err(invalid)?;
    Ok(state)
}

async fn drive(input: &Script, random: &mut (dyn Rng + Send)) -> Result<Trace, OperationError> {
    let provider = Arc::new(Provider {
        sent: Mutex::new(Vec::new()),
        cancel: (input.mode == Mode::CancelFirst).then(CancellationToken::new),
    });
    let state = setup(&input.model_list, Arc::clone(&provider)).await?;
    let Some(router) = state.shared.router.get() else {
        return Err(invalid("router not installed"));
    };
    let eligibility = Scenario::default();
    let service = ServerHook {
        state: &state,
        router: &router,
        caller: None,
        eligibility: &eligibility,
        surface: input.surface,
        compaction: None,
        model_hop_armed: false,
        deadline: Instant::now() + OPERATION_DEADLINE,
    };
    let outcomes = turns(&service, input, provider.cancel.as_ref(), random).await?;
    let provider_requests = provider
        .sent
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Ok(Trace {
        outcomes,
        provider_requests,
    })
}

async fn turns(
    service: &ServerHook<'_>,
    input: &Script,
    cancel: Option<&CancellationToken>,
    random: &mut (dyn Rng + Send),
) -> Result<Vec<Output>, OperationError> {
    let mut outcomes: Vec<Output> = Vec::new();
    for (index, turn) in input.turns.iter().enumerate() {
        if input.mode == Mode::Concurrent && index == 1 {
            let calls = input.turns.iter().skip(1).map(|row| async move {
                attempt(
                    service,
                    row,
                    row.request_kwargs.clone(),
                    None,
                    &mut StdRng::seed_from_u64(1),
                )
                .await
            });
            for answer in join_all(calls).await {
                outcomes.push(answer?);
            }
            break;
        }
        let kwargs = match outcomes.last() {
            Some(previous) if input.mode == Mode::Attempts => previous.0.request_kwargs.clone(),
            Some(_) | None => turn.request_kwargs.clone(),
        };
        outcomes.push(attempt(service, turn, kwargs, cancel.filter(|_| index == 0), random).await?);
    }
    Ok(outcomes)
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
    let future = Box::pin(service.hook(call, None, random));
    let result = match cancel {
        Some(token) => token.run_until_cancelled(future).await,
        None => Some(future.await),
    };
    let mut outcome = Outcome {
        headers: decision_headers(&kwargs)?,
        request_kwargs: kwargs,
        status: result.as_ref().map(|_| 200),
        model: None,
        messages_kept: None,
        code: None,
    };
    match result.transpose() {
        Ok(Some(Some(answer))) => {
            outcome.model = Some(answer.model);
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
