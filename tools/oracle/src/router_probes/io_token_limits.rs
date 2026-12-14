use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::local_ttl_cache::Settings;
use betterlite_models::decisions::Json;
use betterlite_router::io_token_limits::{Outcome, settle};
use betterlite_router::io_token_reservations::counter::{
    CountObservation, DualIoCounter, IoCounter as _,
};
use betterlite_router::io_token_reservations::reservation::clear_reservation;
use betterlite_router::io_token_reservations::usage::{UsageTokens, resolve_reconcile_usage};
use betterlite_server::routing::routing_value_store::local_store;
use betterlite_tokenizer::reservation::RequestBody;
use futures_executor::block_on;
use serde::{Deserialize, Serialize};

use super::ProbeOutput;
use super::error::OperationError;
use super::random::InjectedRandom;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    request: RequestBody,
    counters: BTreeMap<String, i64>,
    events: Vec<Event>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    Success { usage: Option<Json> },
    Failure,
    Retry,
    ClientRequest,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Output {
    request: RequestBody,
    counters: BTreeMap<String, i64>,
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let local = local_store(&Settings::default(), Arc::new(|| 0.0_f64)).map_err(|error| {
        OperationError::InvalidRequest {
            message: error.to_string(),
        }
    })?;
    let cache = DualIoCounter {
        local,
        remote: None,
    };
    let mut request = input.request.clone();
    let mut counters = input.counters.clone();
    for (key, value) in &counters {
        let _seeded = block_on(cache.increment_counter(key, *value, 60));
    }
    for event in &input.events {
        dispatch(event, &cache, &mut request);
    }
    for (key, value) in &mut counters {
        let CountObservation::Counted(current) = block_on(cache.increment_counter(key, 0, 60))
        else {
            return Err(OperationError::InvalidRequest {
                message: format!("counter {key} unavailable"),
            });
        };
        *value = current;
    }
    Ok(ProbeOutput::IoTokenLimits(Output { request, counters }))
}

fn dispatch(event: &Event, cache: &DualIoCounter, request: &mut RequestBody) {
    match event {
        Event::Success { usage } => {
            let logged = request
                .get("standard_logging_object")
                .and_then(UsageTokens::from_standard_logging);
            let response = usage.as_ref().and_then(UsageTokens::from_usage);
            let outcome = Outcome::Success(resolve_reconcile_usage(response, logged));
            block_on(settle(cache, request, outcome));
        }
        Event::Failure | Event::Retry => {
            block_on(settle(cache, request, Outcome::Failure));
        }
        Event::ClientRequest => clear_reservation(request),
    }
}
