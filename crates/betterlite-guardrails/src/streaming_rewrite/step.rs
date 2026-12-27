use std::sync::{Arc, Mutex};

use betterlite_auth::auth_identity::records::Principal;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;

use super::callback::StepCallback;
use super::legacy::LegacyHookStreamAdapter;
use super::observer::{Records, StreamRewriteObserver};
use crate::guardrail_base::contract::GuardrailContract;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::GuardrailLogTarget;
use crate::guardrail_message_scope::scoped_indices::{GlobalSkipFlags, GuardrailSkipFlags};
use crate::guardrail_translation::{BaseTranslation, GuardrailToApply, TranslationCall};

pub struct StreamingStep<'step> {
    pub guardrail: &'step str,
    pub streaming_chunks: &'step mut Vec<StreamItem>,
    pub hook_input: &'step mut RequestData,
    pub user_api_key_dict: &'step UserApiKey,
    pub principal: &'step Principal,
    pub tool_calls: &'step Arc<DualLocalCache>,
    pub logging_obj: Option<&'step mut GuardrailLogTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    Applied,
    Discarded { reason: String },
}

fn release_original_chunks(
    guardrail_name: &str,
    reason: &str,
    streaming_chunks: &mut Vec<StreamItem>,
    originals: Vec<StreamItem>,
) {
    *streaming_chunks = originals;
    tracing::warn!(
        guardrail = guardrail_name,
        reason,
        "guardrail rewrote the streamed response but the rewrite could not be written back to the stream; the whole rewrite was discarded and the original stream released"
    );
}

// record_applied is add_guardrail_to_applied_guardrails_header, which the callback utilities own
pub async fn run_streaming_step<Callback, Translation>(
    callback: &Callback,
    endpoint_translation: &Translation,
    mut step: StreamingStep<'_>,
    record_applied: fn(&mut RequestData, &str),
) -> Result<StepOutcome, GuardrailFailure>
where
    Callback: StepCallback,
    Translation: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    let records_own = callback.records_own_information();
    let outcome = if callback.supports_unified_execution() {
        observe_step(callback, endpoint_translation, &mut step).await?
    } else {
        let adapter = LegacyHookStreamAdapter {
            inner: callback,
            endpoint_translation,
            user_api_key_dict: step.user_api_key_dict,
            principal: step.principal,
            tool_calls: step.tool_calls,
        };
        observe_step(&adapter, endpoint_translation, &mut step).await?
    };
    if outcome == StepOutcome::Applied && !records_own {
        record_applied(step.hook_input, step.guardrail);
    }
    Ok(outcome)
}

async fn scan_stream<Scanner, Translation>(
    endpoint_translation: &Translation,
    observer: &GuardrailToApply<StreamRewriteObserver<'_, Scanner>>,
    step: &mut StreamingStep<'_>,
) -> Result<(), GuardrailFailure>
where
    Scanner: GuardrailContract,
    Translation: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    step.hook_input.remove("response");
    let call = TranslationCall {
        user_api_key_dict: Some(step.user_api_key_dict),
        request_data: Some(&mut *step.hook_input),
        logging_obj: step.logging_obj.as_deref_mut(),
        stream_transform_sink: None,
        deliver_ended_stream_rewrites: Translation::DELIVERS_ENDED_STREAM_REWRITES,
    };
    endpoint_translation
        .process_streaming_response(&mut *step.streaming_chunks, observer, call)
        .await
}

fn discard_undeliverable(
    error: GuardrailFailure,
    step: &mut StreamingStep<'_>,
    originals: Vec<StreamItem>,
) -> Result<StepOutcome, GuardrailFailure> {
    let undeliverable = match error {
        GuardrailFailure::Undeliverable(undeliverable) => undeliverable,
        other @ (GuardrailFailure::ModifyResponse(_)
        | GuardrailFailure::GuardrailRaised { .. }
        | GuardrailFailure::BlockedPii { .. }
        | GuardrailFailure::SensitiveDataRoute(_)
        | GuardrailFailure::Http { .. }
        | GuardrailFailure::HttpObject { .. }
        | GuardrailFailure::Other(_)) => return Err(other),
    };
    let reason = undeliverable.reason;
    release_original_chunks(
        step.guardrail,
        &reason,
        &mut *step.streaming_chunks,
        originals,
    );
    Ok(StepOutcome::Discarded { reason })
}

async fn observe_step<Scanner, Translation>(
    scanner: &Scanner,
    endpoint_translation: &Translation,
    step: &mut StreamingStep<'_>,
) -> Result<StepOutcome, GuardrailFailure>
where
    Scanner: GuardrailContract,
    Translation: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    let observer = GuardrailToApply {
        guardrail: Arc::new(StreamRewriteObserver {
            inner: scanner,
            records: Mutex::new(Records::default()),
        }),
        guardrail_name: Some(step.guardrail.to_owned()),
        principal: step.principal.clone(),
        tool_calls: Arc::clone(step.tool_calls),
        skip_flags: GuardrailSkipFlags::default(),
        global_flags: GlobalSkipFlags::default(),
    };
    let originals = step.streaming_chunks.clone();
    let result = scan_stream(endpoint_translation, &observer, &mut *step).await;
    if let Err(error) = result {
        return discard_undeliverable(error, step, originals);
    }
    let Some(reason) = observer
        .guardrail
        .discard_reason(Translation::DELIVERS_ENDED_STREAM_REWRITES)
    else {
        return Ok(StepOutcome::Applied);
    };
    release_original_chunks(
        step.guardrail,
        &reason,
        &mut *step.streaming_chunks,
        originals,
    );
    Ok(StepOutcome::Discarded { reason })
}
