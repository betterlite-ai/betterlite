use std::sync::PoisonError;

use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::decisions::Json;
use betterlite_router::compaction_executor::native_compaction_call;
use betterlite_router::compaction_history::contracts::{ModelLimits, Surface};
use betterlite_router::compaction_history::error::{CompactionError, ErrorKind};
use betterlite_router::router_compaction::RouterCompaction;
use betterlite_router::router_compaction::arming::reject_recursive_compactor;
use betterlite_router::router_compaction::error::{RouterCompactionError, SummaryError};
use betterlite_router::router_compaction::port::{CompactionCall, Summarizing, Target};
use betterlite_router::router_predicates::JsonMap;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

use self::fakes::probe;
use self::wire::{Outcome, Reply, Request};
use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

mod fakes;
mod wire;

// the enum in mod.rs would otherwise carry every field of this payload inline in its largest variant
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Input(Box<Request>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Output(Box<Reply>);

fn refused(error: &CompactionError) -> Result<(Outcome, Option<String>), OperationError> {
    let outcome = match error.kind {
        ErrorKind::Rejected => Outcome::BadRequest,
        ErrorKind::Unavailable => Outcome::ContextWindowExceeded,
        ErrorKind::Conversion => {
            return Err(OperationError::InvalidRequest {
                message: error.to_string(),
            });
        }
    };
    Ok((outcome, Some(error.reason.clone())))
}

fn reply(
    result: Result<JsonMap, RouterCompactionError<serde_json::Error>>,
    summary_metadata: Option<Json>,
) -> Result<Reply, OperationError> {
    let (outcome, reason) = match &result {
        Ok(_) => (Outcome::Ok, None),
        Err(RouterCompactionError::Compaction(compaction)) => refused(compaction)?,
        Err(RouterCompactionError::Summary(summary)) => match summary.as_ref() {
            SummaryError::Incomplete(compaction) => refused(compaction)?,
            SummaryError::Timeout(_) => (Outcome::Timeout, None),
            SummaryError::Executor(_) | SummaryError::Dispatch(_) | SummaryError::Response(_) => {
                return Err(OperationError::InvalidRequest {
                    message: summary.to_string(),
                });
            }
        },
        Err(
            failed @ (RouterCompactionError::Admission(_)
            | RouterCompactionError::Count(_)
            | RouterCompactionError::Privacy(_)),
        ) => {
            return Err(OperationError::InvalidRequest {
                message: failed.to_string(),
            });
        }
    };
    Ok(Reply {
        outcome,
        messages: result
            .ok()
            .and_then(|compacted| compacted.get("messages").cloned()),
        reason,
        summary_metadata,
    })
}

async fn compact(request: &Request) -> Result<Reply, OperationError> {
    let fakes = probe(request)?;
    let call = CompactionCall {
        port: &fakes.port,
        target: Target {
            limits: ModelLimits {
                max_input_tokens: Some(request.target_window),
                max_output_tokens: Some(request.target_output),
            },
            pre_call_checks: false,
        },
        privacy: PrivacyContext::default(),
        summarizing: Some(Summarizing {
            state: &fakes.state,
            dispatch: &fakes.dispatch,
            executor: None,
            prefix: &fakes.prefix,
        }),
    };
    let result = RouterCompaction {
        turn_off_message_logging: false,
    }
    .compact_to_fit(&call, fakes.payload, Some(Surface::Chat))
    .await;
    let seen = fakes
        .dispatch
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    reply(
        result,
        seen.and_then(|child| child.get("metadata").cloned()),
    )
}

async fn answer(request: &Request) -> Result<Reply, OperationError> {
    if !request.recursive {
        return compact(request).await;
    }
    let model = request.model.as_str();
    let rejected =
        native_compaction_call(None, None, async { reject_recursive_compactor(model) }).await;
    let result = rejected.map(|()| JsonMap::new());
    reply(result.map_err(RouterCompactionError::Compaction), None)
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| OperationError::InvalidRequest {
            message: format!("the probe runtime could not start: {source}"),
        })?;
    runtime
        .block_on(answer(&input.0))
        .map(|output| ProbeOutput::RouterCompaction(Output(Box::new(output))))
}
