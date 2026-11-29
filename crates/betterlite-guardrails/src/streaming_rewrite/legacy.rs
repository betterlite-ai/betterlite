use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::failure::UndeliverableStreamRewrite;
use betterlite_core::guardrails::streaming_rewrite::shapes::{
    RequestData, tool_call_mismatch_reason,
};
use betterlite_core::guardrails::streaming_rewrite::traits::{
    NamedGuardrail, PostCallHook, UserApiKey,
};

use super::callback::StepCallback;
use super::observer::tool_shapes;
use super::recorder::ScannedTextRecorder;
use crate::generic_guardrail_contracts::GuardrailInputType;
use crate::guardrail_base::contract::GuardrailContract;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use crate::guardrail_message_scope::scoped_indices::{GlobalSkipFlags, GuardrailSkipFlags};
use crate::guardrail_translation::{BaseTranslation, GuardrailToApply, TranslationCall};

// Runs a callback's post-call success hook and rescans what it returned; LiteLLM's _LegacyHookStreamAdapter
pub struct LegacyHookStreamAdapter<'adapter, Callback, Translation> {
    pub inner: &'adapter Callback,
    pub endpoint_translation: &'adapter Translation,
    pub user_api_key_dict: &'adapter UserApiKey,
    pub principal: &'adapter Principal,
}

impl<Callback: NamedGuardrail, Translation> NamedGuardrail
    for LegacyHookStreamAdapter<'_, Callback, Translation>
{
    fn guardrail_name(&self) -> Option<&str> {
        self.inner.guardrail_name()
    }
}

impl<Callback, Translation> GuardrailContract for LegacyHookStreamAdapter<'_, Callback, Translation>
where
    Callback: StepCallback,
    Translation: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        request_data: &mut BTreeMap<String, GuardrailValue>,
        _input_type: GuardrailInputType,
        logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        async move {
            let replacement = self.run_post_call_hook(request_data).await?;
            let Some(rewrite) = replacement else {
                return Ok(inputs);
            };
            let guardrail_name = self.guardrail_name().unwrap_or("unknown").to_owned();
            let Some(rescanned) = self.rescan(rewrite, logging_obj, &guardrail_name).await? else {
                return Err(GuardrailFailure::Undeliverable(UndeliverableStreamRewrite {
                    guardrail_name,
                    reason:
                        "the legacy hook's response could not be rescanned by this endpoint's translation"
                            .to_owned(),
                }));
            };
            if let Some(reason) = undeliverable_reason(&inputs, &rescanned) {
                return Err(GuardrailFailure::Undeliverable(
                    UndeliverableStreamRewrite {
                        guardrail_name,
                        reason,
                    },
                ));
            }
            match rescanned.texts {
                Some(texts) if !texts.is_empty() => Ok(GuardrailApiInputs {
                    texts: Some(texts),
                    ..inputs
                }),
                _ => Ok(inputs),
            }
        }
    }

    fn messages_cover_full_request(&self) -> bool {
        self.inner.messages_cover_full_request()
    }
}

impl<Callback, Translation> LegacyHookStreamAdapter<'_, Callback, Translation>
where
    Callback: StepCallback,
    Translation: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    async fn run_post_call_hook(
        &self,
        request_data: &mut RequestData,
    ) -> Result<Option<GuardrailValue>, GuardrailFailure> {
        let stored_response = request_data
            .get("response")
            .cloned()
            .unwrap_or(GuardrailValue::Null);
        let translated = self
            .endpoint_translation
            .post_call_hook_response(stored_response);
        let mut hooked = if matches!(translated, GuardrailValue::Null) {
            None
        } else {
            Some(translated)
        };
        let replacement = self
            .inner
            .async_post_call_success_hook(PostCallHook {
                data: request_data,
                user_api_key_dict: self.user_api_key_dict,
                response: &mut hooked,
            })
            .await?;
        Ok(replacement.or(hooked))
    }

    async fn rescan(
        &self,
        response: GuardrailValue,
        logging_obj: Option<&mut GuardrailLogTarget>,
        guardrail_name: &str,
    ) -> Result<Option<GuardrailApiInputs>, GuardrailFailure> {
        let recorder = Arc::new(ScannedTextRecorder {
            guardrail_name: guardrail_name.to_owned(),
            inputs: Mutex::new(None),
        });
        let applied = GuardrailToApply {
            guardrail: Arc::clone(&recorder),
            guardrail_name: Some(guardrail_name.to_owned()),
            principal: self.principal.clone(),
            skip_flags: GuardrailSkipFlags::default(),
            global_flags: GlobalSkipFlags::default(),
        };
        let call = TranslationCall {
            user_api_key_dict: Some(self.user_api_key_dict),
            request_data: None,
            logging_obj,
            stream_transform_sink: None,
            deliver_ended_stream_rewrites: false,
        };
        self.endpoint_translation
            .process_output_response(response, &applied, call)
            .await?;
        let recorded = recorder
            .inputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(recorded)
    }
}

fn undeliverable_reason(
    sent: &GuardrailApiInputs,
    rescanned: &GuardrailApiInputs,
) -> Option<String> {
    let returned_text_count = rescanned.texts.as_ref().map_or(0, Vec::len);
    let sent_text_count = sent.texts.as_ref().map_or(0, Vec::len);
    if returned_text_count != sent_text_count {
        return Some(format!(
            "the legacy hook returned {returned_text_count} texts for a stream that carried {sent_text_count}"
        ));
    }
    tool_call_mismatch_reason(
        tool_shapes(sent).as_deref(),
        tool_shapes(rescanned).as_deref(),
    )
}
