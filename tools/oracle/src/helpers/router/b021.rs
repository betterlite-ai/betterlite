mod ports;

use std::sync::{Arc, PoisonError};

use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::{HookCall, PreRouting};
use betterlite_router::pre_routing_registry::bindings::Bindings;
use betterlite_router::pre_routing_registry::support::{Offline, load};
use betterlite_router::pre_routing_registry::{Request, Snapshot};
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_value_store::{RoutingValueStore, StoreSettings};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::runtime::Builder;

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

use self::ports::HelperPorts;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    model_list: Vec<Json>,
    turns: Vec<Turn>,
    mode: Mode,
}

// one async_pre_routing_hook call: a chat or messages call passes messages, a responses call its input
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    model: String,
    request_kwargs: JsonMap,
    messages: Option<Vec<Message>>,
    input: Option<Json>,
}

// attempts share one request the way a fallback's retries do; cancel_first drops the first call before it runs
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Sequential,
    Attempts,
    Concurrent,
    CancelFirst,
}

#[derive(Debug, Serialize)]
struct Outcome {
    model: Option<String>,
    messages_kept: Option<bool>,
    status: Option<u16>,
    request_kwargs: JsonMap,
}

struct World<'world> {
    snapshot: &'world Snapshot<Offline>,
    bindings: &'world Bindings<'world>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(turns(input))
    }
}

async fn turns(input: &Input) -> HelperResult {
    let document = json!({ "model_list": input.model_list }).to_string();
    let snapshot = load(&document).map_err(|error| failure(error.to_string()))?;
    let settings = StoreSettings {
        max_size_in_memory: Some(16),
        default_ttl_seconds: None,
        max_size_per_item: None,
        loaded_max_size_per_item_kib: 1024,
    };
    let store = RoutingValueStore::new(settings, Arc::new(|| 0.0_f64))
        .map_err(|error| failure(error.to_string()))?;
    let bindings = Bindings::Local(&store);
    let world = World {
        snapshot: &snapshot,
        bindings: &bindings,
    };
    let outcomes = match input.mode {
        Mode::Sequential => in_order(&world, &input.turns, false).await?,
        Mode::Attempts => in_order(&world, &input.turns, true).await?,
        Mode::Concurrent => {
            let calls = input
                .turns
                .iter()
                .map(|turn| attempt(&world, turn, turn.request_kwargs.clone()));
            join_all(calls)
                .await
                .into_iter()
                .collect::<Result<_, _>>()?
        }
        Mode::CancelFirst => cancel_first(&world, &input.turns).await?,
    };
    serde_json::to_value(outcomes).map_err(|error| failure(error.to_string()))
}

// shared: every attempt reads the request the previous attempt left, as the router's retries do
async fn in_order(
    world: &World<'_>,
    turns: &[Turn],
    shared: bool,
) -> Result<Vec<Outcome>, Box<HelperError>> {
    let mut outcomes: Vec<Outcome> = Vec::with_capacity(turns.len());
    for turn in turns {
        let kwargs = match outcomes.last() {
            Some(previous) if shared => previous.request_kwargs.clone(),
            Some(_) | None => turn.request_kwargs.clone(),
        };
        outcomes.push(attempt(world, turn, kwargs).await?);
    }
    Ok(outcomes)
}

async fn cancel_first(world: &World<'_>, turns: &[Turn]) -> Result<Vec<Outcome>, Box<HelperError>> {
    let mut outcomes = Vec::with_capacity(turns.len());
    let mut rest = turns.iter();
    if let Some(first) = rest.next() {
        let unserved = attempt(world, first, first.request_kwargs.clone());
        drop(unserved);
        outcomes.push(Outcome {
            model: None,
            messages_kept: None,
            status: None,
            request_kwargs: first.request_kwargs.clone(),
        });
    }
    for turn in rest {
        outcomes.push(attempt(world, turn, turn.request_kwargs.clone()).await?);
    }
    Ok(outcomes)
}

async fn attempt(
    world: &World<'_>,
    turn: &Turn,
    mut kwargs: JsonMap,
) -> Result<Outcome, Box<HelperError>> {
    let ports = HelperPorts::default();
    let pipeline = PreRouting {
        snapshot: world.snapshot,
        bindings: world.bindings,
        ports: &ports,
        global_redaction: false,
    };
    let request = Request::default();
    let call = HookCall {
        model: &turn.model,
        request_kwargs: &mut kwargs,
        messages: turn.messages.as_deref(),
        input: turn.input.as_ref(),
        specific_deployment: false,
        request: &request,
    };
    let (model, messages_kept, status) = match pipeline.hook(call, None).await {
        Ok(Some(response)) => (
            Some(response.model),
            Some(response.messages == turn.messages),
            None,
        ),
        Ok(None) => (None, None, None),
        Err(HookError::Raised { class }) => {
            let refused = *ports.refused.lock().unwrap_or_else(PoisonError::into_inner);
            (
                None,
                None,
                Some(refused.unwrap_or_else(|| class.metadata().status_code)),
            )
        }
        Err(
            error @ (HookError::Lookup(_)
            | HookError::Quality(_)
            | HookError::Adaptive(_)
            | HookError::Decision(_)),
        ) => return Err(failure(error.to_string())),
    };
    Ok(Outcome {
        model,
        messages_kept,
        status,
        request_kwargs: kwargs,
    })
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "InvalidRequest".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
