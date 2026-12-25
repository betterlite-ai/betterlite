use std::sync::PoisonError;

use betterlite_anthropic::native_compaction::anthropic::AnthropicCompaction;
use betterlite_anthropic::native_compaction::protocol::{
    CompactionParams, NativeCompactionProvider as _,
};
use betterlite_config::sections::router_compaction::ContextCompactionConfig;
use betterlite_models::decisions::Json;

use crate::compaction_executor::is_native_compaction_call;
use crate::compaction_history::blocks::field_text;
use crate::compaction_history::budget::{COMPACTOR_BUDGET_RATIO, budget};
use crate::compaction_history::contracts::{OutputAllowance, Surface};
use crate::compaction_history::error::{CompactionError, ErrorKind};
use crate::compaction_state::client_managed;
use crate::router_compaction::error::{RouterCompactionError, SummaryError, refusal};
use crate::router_compaction::parent::NO_MODEL;
use crate::router_compaction::port::{CompactionCall, CompactionPort};
use crate::router_predicates::JsonMap;
use crate::static_eligibility::tokens::ContextWindowExceeded;

pub mod arming;
pub mod armings;
pub mod error;
pub mod parent;
pub mod port;
mod rewrite;
pub mod summary;

mod tests;

pub struct RouterCompaction {
    pub turn_off_message_logging: bool,
}

fn allowance(payload: &JsonMap, model: &str) -> Result<OutputAllowance, CompactionError> {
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
            let reason = "The output allowance must be a positive integer";
            return Err(refusal(ErrorKind::Rejected, model, reason));
        }
    };
    Ok(OutputAllowance {
        max_completion_tokens,
        max_output_tokens: None,
        max_tokens: None,
    })
}

impl RouterCompaction {
    // a request compaction cannot serve still goes out when it fits the deployment's whole window
    pub async fn compact_to_fit<Port>(
        &self,
        call: &CompactionCall<'_, Port>,
        payload: JsonMap,
        surface: Option<Surface>,
    ) -> Result<JsonMap, RouterCompactionError<Port::Error>>
    where
        Port: CompactionPort,
    {
        let turn_off = self.turn_off_message_logging;
        let error = match call.fit(&payload, surface, turn_off).await {
            Ok(Some(compacted)) => return Ok(compacted),
            Ok(None) => return Ok(payload),
            Err(error) if call.exceeds_window(&error) => error,
            Err(error) => return Err(error),
        };
        let model = field_text(&payload, "model")
            .ok_or_else(|| refusal(ErrorKind::Conversion, "", NO_MODEL))?;
        let allowed = allowance(&payload, model)?;
        let whole = budget(model, call.target.limits, allowed, 1.0_f64)?;
        match whole.window {
            Some(window)
                if !is_native_compaction_call() && call.count(&payload).await? <= window =>
            {
                Ok(payload)
            }
            Some(_) | None => Err(error),
        }
    }
}

impl<Port: CompactionPort> CompactionCall<'_, Port> {
    pub async fn count(
        &self,
        payload: &JsonMap,
    ) -> Result<i64, RouterCompactionError<Port::Error>> {
        self.port
            .count(payload)
            .await
            .map_err(RouterCompactionError::Count)
    }

    async fn fit(
        &self,
        payload: &JsonMap,
        surface: Option<Surface>,
        turn_off_message_logging: bool,
    ) -> Result<Option<JsonMap>, RouterCompactionError<Port::Error>> {
        let config = self.summarizing.as_ref().and_then(|summarizing| {
            let held = summarizing
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            held.config.clone()
        });
        if is_native_compaction_call() {
            self.child_fit(payload, config.as_ref()).await?;
            return Ok(None);
        }
        let armed = config.as_ref().filter(|_| !client_managed(payload));
        let (Some(settings), Some(summarizing)) = (armed, self.summarizing.as_ref()) else {
            if config.is_some() && self.target.pre_call_checks {
                self.admit(payload).await?;
            }
            return Ok(None);
        };
        let model = field_text(payload, "model")
            .ok_or_else(|| refusal(ErrorKind::Conversion, "", NO_MODEL))?;
        let Some(budgeted) = self.available(payload, model, Some(settings)).await? else {
            return Ok(None);
        };
        if self.count(payload).await? <= budgeted {
            return Ok(None);
        }
        let reason = "This request surface cannot be compacted";
        let found_surface =
            surface.ok_or_else(|| refusal(ErrorKind::Unavailable, model, reason))?;
        let rewrite = rewrite::Rewrite {
            call: self,
            summarizing,
            config: settings,
            available: budgeted,
            turn_off_message_logging,
        };
        rewrite.compacted(payload, found_surface).await.map(Some)
    }

    // the ContextWindowExceededError compact_to_fit catches: _unavailable's, the admission check's or the summary call's
    fn exceeds_window(&self, error: &RouterCompactionError<Port::Error>) -> bool {
        match error {
            RouterCompactionError::Compaction(found) => found.kind == ErrorKind::Unavailable,
            RouterCompactionError::Admission(_) => true,
            RouterCompactionError::Summary(summary) => match summary.as_ref() {
                SummaryError::Dispatch(failed) => self
                    .summarizing
                    .as_ref()
                    .is_some_and(|summarizing| summarizing.dispatch.exceeds_window(failed)),
                SummaryError::Executor(_)
                | SummaryError::Timeout(_)
                | SummaryError::Incomplete(_)
                | SummaryError::Response(_) => false,
            },
            RouterCompactionError::Count(_) | RouterCompactionError::Privacy(_) => false,
        }
    }

    async fn available(
        &self,
        payload: &JsonMap,
        model: &str,
        config: Option<&ContextCompactionConfig>,
    ) -> Result<Option<i64>, RouterCompactionError<Port::Error>> {
        let ratio = config.map_or(COMPACTOR_BUDGET_RATIO, |settings| settings.trigger_ratio);
        let limits = budget(model, self.target.limits, allowance(payload, model)?, ratio)?;
        if let Some(found) = limits.available.filter(|value| *value > 0) {
            return Ok(Some(found));
        }
        let uncapped = config.is_some_and(|settings| settings.model.is_none());
        let passes = match limits.window {
            Some(window) => uncapped && self.count(payload).await? <= window,
            None => uncapped,
        };
        if passes {
            return Ok(None);
        }
        let reason = "A known input window and a smaller output allowance are required";
        let refused = refusal(ErrorKind::Unavailable, model, reason);
        Err(RouterCompactionError::Compaction(refused))
    }

    async fn admit(&self, payload: &JsonMap) -> Result<(), RouterCompactionError<Port::Error>> {
        let count = self.count(payload).await?;
        let countable = ["messages", "input"].into_iter().any(|key| {
            payload
                .get(key)
                .is_some_and(|value| !matches!(value, Json::Null))
        });
        let window = self.target.limits.max_input_tokens.unwrap_or(i64::MAX);
        if !countable || count <= window {
            return Ok(());
        }
        let model = field_text(payload, "model")
            .ok_or_else(|| refusal(ErrorKind::Conversion, "", NO_MODEL))?;
        Err(RouterCompactionError::Admission(ContextWindowExceeded {
            causes: format!("Model={model}, Max Input Tokens={window}, Got={count}"),
        }))
    }

    async fn child_fit(
        &self,
        payload: &JsonMap,
        config: Option<&ContextCompactionConfig>,
    ) -> Result<(), RouterCompactionError<Port::Error>> {
        let model = field_text(payload, "model")
            .ok_or_else(|| refusal(ErrorKind::Conversion, "", NO_MODEL))?;
        let provider = AnthropicCompaction {
            lookup: self.port.lookup(),
        };
        let params = CompactionParams {
            model,
            custom_llm_provider: field_text(payload, "custom_llm_provider"),
        };
        let usable = provider.supports_native_compaction(&params).await
            && provider.compatible_defaults(payload);
        match self.available(payload, model, config).await? {
            Some(budgeted) if !usable || self.count(payload).await? > budgeted => {
                let reason = "The selected compactor's effective request is incompatible or exceeds its input budget";
                let refused = refusal(ErrorKind::Rejected, model, reason);
                Err(RouterCompactionError::Compaction(refused))
            }
            Some(_) | None => Ok(()),
        }
    }
}
