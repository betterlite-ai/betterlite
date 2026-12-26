use std::collections::BTreeMap;
use std::future::ready;
use std::io;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::UNIX_EPOCH;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::base::UnreachableFallback;
use betterlite_config::sections::guardrail_params::decision_check::DecisionModelCheck;
use betterlite_core::api::decisions_send::format::DecisionsOutput;
use betterlite_guardrails::decision_model_guard::DecisionModelGuardrail;
use betterlite_guardrails::decision_model_guard::call::{DecisionCall, Decisions, Route};
use betterlite_guardrails::decision_model_guard::init::DecisionModelArgs;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink, GuardrailStatus,
};
use betterlite_models::decisions::openai::{DecisionAnswer, DecisionQuestion, DecisionResponse};
use betterlite_models::decisions::{Extra, HiddenParams};
use betterlite_models::judge_primitives::target::JudgeVia;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::{Deserialize, Serialize};
use serde_json::{Number, json};
use tokio::runtime::Builder;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Case {
    input_type: GuardrailInputType,
    texts: Vec<String>,
    max_input_chars: NonZeroUsize,
    unreachable_fallback: UnreachableFallback,
    checks: Vec<DecisionModelCheck>,
    replies: BTreeMap<String, Option<BTreeMap<String, Number>>>,
}

#[derive(Serialize)]
struct Record {
    #[serde(rename = "guardrail_provider")]
    provider: Option<String>,
    #[serde(rename = "guardrail_status")]
    status: GuardrailStatus,
    #[serde(rename = "guardrail_response")]
    response: GuardrailValue,
}

#[derive(Serialize)]
struct Call {
    input: String,
    model: String,
    questions: Vec<DecisionQuestion>,
    num_retries: u32,
    timeout: Option<f64>,
    fallbacks: Vec<String>,
}

#[derive(Default, Serialize)]
struct Trace {
    records: Mutex<Vec<Record>>,
    calls: Mutex<Vec<Call>>,
}

impl GuardrailSpanSink for Trace {
    fn emit(&self, record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Record {
                provider: record.guardrail_provider.clone(),
                status: record.guardrail_status,
                response: record.guardrail_response.clone(),
            });
        Ok(())
    }
}

struct Router<'case> {
    case: &'case Case,
    trace: Arc<Trace>,
}

impl Decisions for Router<'_> {
    type Error = io::Error;

    fn judge_target(&self, _model: &str) -> JudgeVia {
        JudgeVia::Router
    }

    fn decide(
        &self,
        call: DecisionCall<'_>,
    ) -> impl Future<Output = Result<DecisionsOutput, Self::Error>> + Send {
        let Route::Router { fallbacks } = call.route else {
            return ready(Err(io::Error::other("expected a router call")));
        };
        self.trace
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Call {
                input: call.input.to_owned(),
                model: call.model.to_owned(),
                questions: call.questions.to_vec(),
                num_retries: call.num_retries,
                timeout: call.timeout,
                fallbacks: Vec::from(fallbacks),
            });
        let Some(Some(reply)) = self.case.replies.get(call.input) else {
            return ready(Err(io::Error::other("offline")));
        };
        let answers = reply
            .iter()
            .map(|(name, probability)| DecisionAnswer::Predicate {
                name: Some(name.clone()),
                probability: probability.clone(),
            })
            .collect();
        let usage = serde_json::from_value(
            json!({"input_tokens":1_u8,"output_tokens":1_u8,"total_tokens":2_u8}),
        )
        .map_err(io::Error::from);
        ready(usage.map(|counts| {
            DecisionsOutput::OpenAi(DecisionResponse {
                model: call.model.to_owned(),
                answers,
                usage: counts,
                hidden_params: HiddenParams::new(),
                extra: Extra::new(),
            })
        }))
    }
}

impl Helper for Op {
    type Input = Case;

    fn run(input: &Case) -> HelperResult {
        let mut args =
            DecisionModelArgs::new("screen", "judge", input.checks.clone()).or_value_error()?;
        args.max_input_chars = input.max_input_chars;
        args.unreachable_fallback = input.unreachable_fallback;
        args.timeout = Some(2.5_f64);
        let trace = Arc::new(Trace::default());
        let router = Router {
            case: input,
            trace: Arc::clone(&trace),
        };
        let guardrail =
            DecisionModelGuardrail::new(args, router, || UNIX_EPOCH, Arc::clone(&trace))
                .or_value_error()?;
        let inputs: GuardrailApiInputs = serde_json::from_value(json!({"texts": input.texts}))?;
        let runtime = Builder::new_current_thread().build()?;
        let result = runtime.block_on(guardrail.apply_guardrail(
            inputs,
            &mut BTreeMap::new(),
            input.input_type,
            None,
        ));
        let (status, detail, texts) = match result {
            Ok(output) => (200_u16, None, output.texts),
            Err(GuardrailFailure::HttpObject { status, detail }) => (status, Some(detail), None),
            Err(error) => return Err(error).or_value_error(),
        };
        Ok(json!({
            "status":status,
            "detail":detail,
            "texts":texts,
            "records":trace.records,
            "calls":trace.calls,
        }))
    }
}
