use std::sync::PoisonError;

use betterlite_anthropic::native_compaction::anthropic::AnthropicCompaction;
use betterlite_anthropic::native_compaction::protocol::{
    CompactionParams, NativeCompactionProvider as _,
};
use betterlite_models::decisions::Json;

use crate::compaction_executor::is_native_compaction_call;
use crate::compaction_history::blocks::field_text;
use crate::compaction_history::budget::{COMPACTOR_BUDGET_RATIO, budget};
use crate::compaction_history::contracts::{OutputAllowance, Surface};
use crate::compaction_history::error::{CompactionError, ErrorKind};
use crate::compaction_state::client_managed;
use crate::router_compaction::error::RouterCompactionError;
use crate::router_compaction::parent::payload_model;
use crate::router_compaction::port::{CompactionCall, CompactionPort};
use crate::router_predicates::JsonMap;
use crate::static_eligibility::tokens::ContextWindowExceeded;

pub mod arming;
pub mod error;
pub mod parent;
pub mod port;
mod rewrite;
pub mod summary;

mod tests;

// LiteLLM's context compaction service; litellm_settings.turn_off_message_logging decides the summary's privacy
pub struct RouterCompaction {
    pub turn_off_message_logging: bool,
}

// _budget's output allowance: the first of the three keys the request sets, which must be a positive integer
fn allowance<PortError>(
    payload: &JsonMap,
    model: &str,
) -> Result<OutputAllowance, RouterCompactionError<PortError>> {
    let chosen = ["max_completion_tokens", "max_output_tokens", "max_tokens"]
        .into_iter()
        .find_map(|key| {
            payload
                .get(key)
                .filter(|value| !matches!(value, Json::Null))
        });
    let max_completion_tokens = match chosen {
        None => None,
        Some(Json::Number(number)) if number.as_i64().is_some() => number.as_i64(),
        Some(_) => {
            return Err(RouterCompactionError::Compaction(CompactionError {
                kind: ErrorKind::Rejected,
                model: model.to_owned(),
                reason: "The output allowance must be a positive integer".to_owned(),
                source: None,
            }));
        }
    };
    Ok(OutputAllowance {
        max_completion_tokens,
        max_output_tokens: None,
        max_tokens: None,
    })
}

// the two failures LiteLLM raises as ContextWindowExceededError, the ones compact_to_fit checks against the window
const fn context_window<PortError>(error: &RouterCompactionError<PortError>) -> bool {
    match error {
        RouterCompactionError::Compaction(compaction) => {
            matches!(compaction.kind, ErrorKind::Unavailable)
        }
        RouterCompactionError::Admission(_) => true,
        RouterCompactionError::Count(_)
        | RouterCompactionError::Summary(_)
        | RouterCompactionError::NoModel
        | RouterCompactionError::NotAList { .. }
        | RouterCompactionError::Payload { .. }
        | RouterCompactionError::Privacy(_) => false,
    }
}

impl RouterCompaction {
    // compact_to_fit: a request compaction cannot serve still goes out when it fits the deployment's whole window
    pub async fn compact_to_fit<Port: CompactionPort>(
        &self,
        call: &CompactionCall<'_, Port>,
        payload: JsonMap,
        surface: Option<Surface>,
    ) -> Result<JsonMap, RouterCompactionError<Port::Error>> {
        let error = match self.fit(call, &payload, surface).await {
            Ok(Some(compacted)) => return Ok(compacted),
            Ok(None) => return Ok(payload),
            Err(error) if context_window(&error) => error,
            Err(error) => return Err(error),
        };
        let model = payload_model(&payload)?;
        let limits = budget(
            model,
            call.target.limits,
            allowance(&payload, model)?,
            1.0_f64,
        )?;
        let Some(window) = limits.window.filter(|_| !is_native_compaction_call()) else {
            return Err(error);
        };
        let count = call
            .port
            .count(&payload)
            .await
            .map_err(RouterCompactionError::Count)?;
        if count <= window {
            return Ok(payload);
        }
        Err(error)
    }

    // _compact_to_fit; None hands the payload on unchanged
    async fn fit<Port: CompactionPort>(
        &self,
        call: &CompactionCall<'_, Port>,
        payload: &JsonMap,
        surface: Option<Surface>,
    ) -> Result<Option<JsonMap>, RouterCompactionError<Port::Error>> {
        let child = is_native_compaction_call();
        let config = call.summarizing.as_ref().and_then(|summarizing| {
            let held = summarizing
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            held.config.clone()
        });
        if !child && (config.is_none() || client_managed(payload)) {
            if config.is_some() && call.target.pre_call_checks {
                admit(call, payload).await?;
            }
            return Ok(None);
        }
        let model = payload_model(payload)?;
        let ratio = config
            .as_ref()
            .map_or(COMPACTOR_BUDGET_RATIO, |settings| settings.trigger_ratio);
        let limits = budget(model, call.target.limits, allowance(payload, model)?, ratio)?;
        let Some(available) = limits.available.filter(|value| *value > 0) else {
            let uncapped = config
                .as_ref()
                .is_some_and(|settings| settings.model.is_none());
            let fits = match limits.window {
                Some(window) if uncapped => {
                    call.port
                        .count(payload)
                        .await
                        .map_err(RouterCompactionError::Count)?
                        <= window
                }
                Some(_) => false,
                None => uncapped,
            };
            if fits {
                return Ok(None);
            }
            return Err(RouterCompactionError::Compaction(CompactionError {
                kind: ErrorKind::Unavailable,
                model: model.to_owned(),
                reason: "A known input window and a smaller output allowance are required"
                    .to_owned(),
                source: None,
            }));
        };
        if child {
            return child_fit(call, payload, model, available)
                .await
                .map(|()| None);
        }
        let needed = call
            .port
            .count(payload)
            .await
            .map_err(RouterCompactionError::Count)?;
        if needed <= available {
            return Ok(None);
        }
        let (Some(found_surface), Some(settings), Some(summarizing)) =
            (surface, config, call.summarizing.as_ref())
        else {
            return Err(RouterCompactionError::Compaction(CompactionError {
                kind: ErrorKind::Unavailable,
                model: model.to_owned(),
                reason: "This request surface cannot be compacted".to_owned(),
                source: None,
            }));
        };
        let rewrite = rewrite::Rewrite {
            call,
            summarizing,
            config: &settings,
            available,
            turn_off_message_logging: self.turn_off_message_logging,
        };
        rewrite.compacted(payload, found_surface).await.map(Some)
    }
}

// _check_client_managed_admission: the context-window arm of Router._pre_call_checks for the picked deployment
async fn admit<Port: CompactionPort>(
    call: &CompactionCall<'_, Port>,
    payload: &JsonMap,
) -> Result<(), RouterCompactionError<Port::Error>> {
    let count = call
        .port
        .count(payload)
        .await
        .map_err(RouterCompactionError::Count)?;
    let countable = ["messages", "input"].into_iter().any(|key| {
        payload
            .get(key)
            .is_some_and(|value| !matches!(value, Json::Null))
    });
    let Some(window) = call.target.limits.max_input_tokens.filter(|_| countable) else {
        return Ok(());
    };
    if count <= window {
        return Ok(());
    }
    let model = payload_model(payload)?;
    Err(RouterCompactionError::Admission(ContextWindowExceeded {
        causes: format!("Model={model}, Max Input Tokens={window}, Got={count}"),
    }))
}

// a compactor's own child request: a native provider with compatible defaults whose request fits its budget
async fn child_fit<Port: CompactionPort>(
    call: &CompactionCall<'_, Port>,
    payload: &JsonMap,
    model: &str,
    available: i64,
) -> Result<(), RouterCompactionError<Port::Error>> {
    let provider = AnthropicCompaction {
        lookup: call.port.lookup(),
    };
    let params = CompactionParams {
        model,
        custom_llm_provider: field_text(payload, "custom_llm_provider"),
    };
    let fits = provider.supports_native_compaction(&params).await
        && provider.compatible_defaults(payload)
        && call
            .port
            .count(payload)
            .await
            .map_err(RouterCompactionError::Count)?
            <= available;
    if fits {
        return Ok(());
    }
    Err(RouterCompactionError::Compaction(CompactionError {
        kind: ErrorKind::Rejected,
        model: model.to_owned(),
        reason:
            "The selected compactor's effective request is incompatible or exceeds its input budget"
                .to_owned(),
        source: None,
    }))
}
