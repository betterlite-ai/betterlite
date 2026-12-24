pub mod call;
pub mod init;
mod tests;
mod text;
mod verdict;

use std::collections::BTreeMap;
use std::iter::from_fn;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::base::UnreachableFallback;
use betterlite_config::sections::guardrail_params::decision_check::DecisionCheckAction;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use futures_util::stream::{self, StreamExt as _};
use indexmap::IndexMap;
use serde::Serialize;
use tokio::sync::Semaphore;

use self::call::{CallError, Caller, Decisions};
use self::init::{DecisionModelArgs, StartError};
use self::verdict::{Scores, Verdict};
use crate::generic_guardrail_contracts::GuardrailInputType;
use crate::guardrail_base::GuardrailBase;
use crate::guardrail_base::contract::GuardrailContract;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use crate::guardrail_records::metadata::add_guardrail_record;
use crate::guardrail_records::record::{
    GuardrailRecordContext, GuardrailRecordInput, GuardrailSpanSink, GuardrailStatus,
};
use crate::hook_registry::wire::DECISION_MODEL;
use crate::unified_dispatch::flags::{STREAMING_END_OF_STREAM_ONLY, STREAMING_SAMPLING_RATE};

pub struct DecisionModelGuardrail<C> {
    base: GuardrailBase,
    args: DecisionModelArgs,
    caller: Caller<C>,
    clock: fn() -> SystemTime,
    sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
}

#[derive(Serialize)]
struct Report<'run> {
    model: &'run str,
    checks: &'run [Verdict<'run>],
}

impl<C: Decisions> DecisionModelGuardrail<C> {
    pub fn new<S>(
        args: DecisionModelArgs,
        calls: C,
        clock: fn() -> SystemTime,
        sink: Arc<S>,
    ) -> Result<Self, StartError>
    where
        S: GuardrailSpanSink + Send + Sync + 'static,
    {
        args.validate()?;
        let base = GuardrailBase::new(args.settings(), true)?;
        let caller = Caller::new(calls, &args.checks);
        Ok(Self {
            base,
            args,
            caller,
            clock,
            sink,
        })
    }

    #[must_use]
    pub const fn streaming_settings(&self) -> (bool, u64) {
        (
            self.args.streaming_end_of_stream_only,
            self.args.streaming_sampling_rate,
        )
    }

    async fn screen(
        &self,
        text: &str,
        limit: &Semaphore,
        scores: &mut Scores<'_>,
        first_error: &mut Option<CallError<C::Error>>,
    ) {
        let mut parts = text::chunks(text, self.args.max_input_chars);
        let calls = stream::iter(from_fn(|| {
            Some(self.caller.ask(&self.args, parts.next()?, limit))
        }));
        let mut results = calls.buffered(self.args.max_concurrent_decision_calls.get());
        while let Some(result) = results.next().await {
            match result {
                Ok(answers) => scores.add(&answers),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
    }

    fn record(
        &self,
        context: &mut GuardrailRecordContext<'_>,
        started: f64,
        checks: &[Verdict<'_>],
        status: GuardrailStatus,
    ) -> Result<(), GuardrailFailure> {
        let report = Report {
            model: &self.args.decision_model,
            checks,
        };
        let response = serde_json::to_value(report)
            .and_then(serde_json::from_value)
            .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
        let end = (self.clock)()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let record = GuardrailRecordInput {
            guardrail_provider: Some(DECISION_MODEL.to_owned()),
            guardrail_response: response,
            guardrail_status: status,
            start_time: Some(started),
            end_time: Some(end.as_secs_f64()),
            event_type: None,
            duration: None,
            masked_entity_count: None,
            tracing_detail: None,
        };
        add_guardrail_record(context, record)
            .map_err(|error| GuardrailFailure::Other(error.to_string()))
    }

    fn finish(
        &self,
        context: &mut GuardrailRecordContext<'_>,
        started: f64,
        checks: &[Verdict<'_>],
        error: Option<&CallError<C::Error>>,
    ) -> Result<(), GuardrailFailure> {
        let blocked: Vec<_> = checks
            .iter()
            .filter(|check| check.flagged && check.action == DecisionCheckAction::Block)
            .map(|check| GuardrailValue::Text(check.name.to_owned()))
            .collect();
        if !blocked.is_empty() {
            self.record(
                context,
                started,
                checks,
                GuardrailStatus::GuardrailIntervened,
            )?;
            return Err(self.blocked(blocked));
        }
        if let Some(cause) = error {
            self.record(
                context,
                started,
                checks,
                GuardrailStatus::GuardrailFailedToRespond,
            )?;
            return self.failure(cause);
        }
        let status = if checks.iter().any(|check| check.flagged) {
            GuardrailStatus::GuardrailFlagged
        } else {
            GuardrailStatus::Success
        };
        self.record(context, started, checks, status)
    }

    fn blocked(&self, names: Vec<GuardrailValue>) -> GuardrailFailure {
        let detail = IndexMap::from([
            (
                "error".to_owned(),
                GuardrailValue::Text("Violated decision model guardrail policy".to_owned()),
            ),
            (
                "guardrail_name".to_owned(),
                GuardrailValue::Text(self.args.guardrail_name.clone()),
            ),
            ("flagged_checks".to_owned(), GuardrailValue::Array(names)),
        ]);
        GuardrailFailure::HttpObject {
            status: 400,
            detail,
        }
    }

    fn failure(&self, error: &CallError<C::Error>) -> Result<(), GuardrailFailure> {
        let name = &self.args.guardrail_name;
        if self.args.unreachable_fallback == UnreachableFallback::FailOpen {
            tracing::warn!(
                "decision_model guardrail {name}: fail_open configured, allowing the request. Error: {error}"
            );
            return Ok(());
        }
        tracing::error!("decision_model guardrail {name}: {error}");
        let message = GuardrailValue::Text("Decision model guardrail failed to respond".to_owned());
        Err(GuardrailFailure::HttpObject {
            status: 502,
            detail: IndexMap::from([("error".to_owned(), message)]),
        })
    }
}

impl<C: Decisions> GuardrailContract for DecisionModelGuardrail<C> {
    async fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        request_data: &mut BTreeMap<String, GuardrailValue>,
        _input_type: GuardrailInputType,
        logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> Result<GuardrailApiInputs, GuardrailFailure> {
        let texts = text::screen_texts(&inputs);
        if texts.is_empty() {
            return Ok(inputs);
        }
        let started = (self.clock)()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let limit = self
            .caller
            .semaphore(self.args.max_concurrent_decision_calls)
            .await
            .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
        let mut scores = Scores::new(&self.args.checks);
        let mut error = None;
        for text in texts {
            self.screen(&text, &limit, &mut scores, &mut error).await;
            if scores
                .verdicts(&self.args)
                .iter()
                .any(|check| check.flagged && check.action == DecisionCheckAction::Block)
            {
                break;
            }
        }
        let checks = scores.verdicts(&self.args);
        let mut context = GuardrailRecordContext {
            base: &self.base,
            request_data,
            log_target: logging_obj,
            sink: self.sink.as_ref(),
        };
        self.finish(&mut context, started.as_secs_f64(), &checks, error.as_ref())?;
        Ok(inputs)
    }

    fn get_supported_event_hooks(&self) -> Option<Vec<GuardrailEventHooks>> {
        self.base.settings.supported_event_hooks.clone()
    }

    fn get_config_model(&self) -> Option<GuardrailValue> {
        Some(GuardrailValue::Object(BTreeMap::from([
            (
                "model".to_owned(),
                GuardrailValue::Text("DecisionModelGuardrailConfigModel".to_owned()),
            ),
            (
                "ui_friendly_name".to_owned(),
                GuardrailValue::Text("Decision Model".to_owned()),
            ),
        ])))
    }

    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        let (end_of_stream_only, sampling_rate) = self.streaming_settings();
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(end_of_stream_only),
            ),
            (
                STREAMING_SAMPLING_RATE.to_owned(),
                GuardrailValue::UnsignedInteger(sampling_rate),
            ),
        ])
    }
}
