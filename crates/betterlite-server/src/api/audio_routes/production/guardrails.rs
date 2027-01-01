use std::collections::BTreeSet;
use std::future::{Future, ready};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::request_metadata_safety::metadata::metadata_name_from_data;
use betterlite_core::guardrails::streaming_rewrite::traits::PostCallHook;
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_deployment::hook_target::{
    DeploymentHookTarget, HookTarget, PreCallOutcome, StampedKeyFields,
};
use betterlite_guardrails::guardrail_deployment::hooks::{
    DeploymentHookError, DeploymentHooks as _,
};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_metadata::logging_caching_headers;
use betterlite_guardrails::streaming_rewrite::callback::StepCallback as _;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use thiserror::Error;
use uuid::Uuid;

use super::super::calls::{AudioFailure, ServedTranscription, generic_failure};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pipeline_executor::hooks::StepGuardrail;
use crate::guardrails::transcription_translation::{
    TranscriptionTranslationError, process_output_response,
};
use crate::guardrails::unified_guardrail::recorder::{
    AppliedGuardrailRecorder as _, MetadataGuardrailRecorder,
};
use crate::state::ServerState;

mod tests;

const APPLIED_HEADER: &str = "x-litellm-applied-guardrails";
const APPLIED: &str = "applied_guardrails";

#[derive(Debug, Error)]
pub(super) enum ScanError {
    #[error("invalid transcription guardrail data")]
    Invalid(#[from] ProxyHookError),
    #[error(transparent)]
    Hook(#[from] DeploymentHookError),
}

pub(super) async fn scan(
    state: &ServerState,
    list: &Json,
    request: &JsonObject,
    mut served: ServedTranscription,
) -> Result<ServedTranscription, ScanError> {
    let mut data: Object = convert(request)?;
    data.insert("guardrails".to_owned(), convert(list)?);
    data.entry("litellm_trace_id".to_owned())
        .or_insert_with(|| GuardrailValue::Text(Uuid::new_v4().to_string()));
    let mut body: GuardrailValue = convert(&served.response)?;
    let classes = state.shared.guardrails.classes.as_ref();
    let suppressed = BTreeSet::new();
    for entry in classes.pipeline().await.0 {
        let handle = entry.0.as_ref();
        let hooks = Transcript(StepGuardrail {
            handle,
            own_hooks: classes,
            name: handle.guardrail_name().unwrap_or_default(),
        });
        if let Some(replacement) = handle
            .guardrail_base()
            .post_call_deployment_hook(&hooks, &suppressed, &mut data, body.clone())
            .await?
        {
            body = replacement;
        }
    }
    served.response = convert(&body)?;
    served.add_guardrail_headers(data, request)?;
    Ok(served)
}

impl ServedTranscription {
    fn add_guardrail_headers(
        &mut self,
        mut data: Object,
        request: &JsonObject,
    ) -> Result<(), ScanError> {
        // Translation can create private metadata that the proxy never sees.
        for location in ["metadata", "litellm_metadata"] {
            if !matches!(request.get(location), Some(Json::Object(_))) {
                data.remove(location);
            }
        }
        let headers = match logging_caching_headers(&data) {
            Ok(headers) => headers,
            Err(error) => {
                tracing::warn!(%error, "the transcription guardrail headers cannot be built");
                return Ok(());
            }
        };

        // Keep individual names until the route combines them with pre-call metadata.
        let key = metadata_name_from_data(request).as_str();
        for (name, value) in headers {
            if name != APPLIED_HEADER {
                self.additional_headers.insert(name, Json::Text(value));
                continue;
            }
            if let Some(GuardrailValue::Object(bucket)) = data.get(key)
                && let Some(names) = bucket.get(APPLIED)
            {
                self.additional_headers.insert(name, convert(names)?);
            }
        }
        Ok(())
    }

    pub(in super::super) fn merge_applied_guardrails(&mut self, data: &mut JsonObject) {
        let Some(Json::List(_)) = self.additional_headers.get(APPLIED_HEADER) else {
            return;
        };
        let key = metadata_name_from_data(data).as_str();
        let Some(names) = self.additional_headers.shift_remove(APPLIED_HEADER) else {
            return;
        };
        if let Some(Json::Object(metadata)) = data.get_mut(key) {
            metadata.insert(APPLIED.to_owned(), names);
        }
    }
}

struct Transcript<'hook>(StepGuardrail<'hook>);

impl DeploymentHookTarget for Transcript<'_> {
    fn pre_call(
        &self,
        _target: HookTarget,
        _key: &StampedKeyFields,
        _data: &mut Object,
        _call_type: CallType,
    ) -> impl Future<Output = Result<PreCallOutcome, GuardrailFailure>> + Send {
        ready(Ok(PreCallOutcome::Unchanged))
    }

    fn post_call_success(
        &self,
        _target: HookTarget,
        key: &StampedKeyFields,
        data: &mut Object,
        response: GuardrailValue,
    ) -> impl Future<Output = Result<Option<GuardrailValue>, GuardrailFailure>> + Send {
        let step = self.0;
        let fields = [
            ("user_id", &key.user_id),
            ("team_id", &key.team_id),
            ("end_user_id", &key.end_user_id),
            ("api_key", &key.api_key_hash),
            ("request_route", &key.request_route),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some((name.to_owned(), GuardrailValue::Text(value.clone()?))))
        .collect();
        async move {
            // Only the live callback knows which lifecycle methods the vendor overrides.
            if step.supports_unified_execution() {
                return translate(&step, data, &fields, response).await.map(Some);
            }
            let mut stored = Some(response);
            let replacement = step
                .async_post_call_success_hook(PostCallHook {
                    data,
                    user_api_key_dict: &fields,
                    response: &mut stored,
                })
                .await?;
            Ok(replacement.or(stored))
        }
    }
}

async fn translate(
    step: &StepGuardrail<'_>,
    data: &mut Object,
    fields: &Object,
    mut response: GuardrailValue,
) -> Result<GuardrailValue, GuardrailFailure> {
    // The SDK logging object carries the ids stamped on the proxy request.
    let ids = ["litellm_call_id", "litellm_trace_id"]
        .into_iter()
        .filter_map(|name| data.get(name).map(|value| (name.to_owned(), value.clone())))
        .collect();
    let mut log = GuardrailLogTarget {
        litellm_params: Some(ids),
        model_call_params: None,
    };
    process_output_response(
        &mut response,
        step,
        Some(&mut log),
        Some(fields),
        Some(&mut *data),
    )
    .await
    .map_err(|TranscriptionTranslationError::Guardrail(failure)| failure)?;
    if !step.records_own_information() {
        MetadataGuardrailRecorder.record(data, step.handle.guardrail_name());
    }
    Ok(response)
}

impl From<ScanError> for AudioFailure {
    fn from(error: ScanError) -> Self {
        let status = match &error {
            ScanError::Invalid(_) | ScanError::Hook(DeploymentHookError::Selection(_)) => None,
            ScanError::Hook(DeploymentHookError::Hook(failure)) => match failure.as_ref() {
                GuardrailFailure::GuardrailRaised { status_code, .. }
                | GuardrailFailure::BlockedPii { status_code, .. }
                | GuardrailFailure::Http {
                    status: status_code,
                    ..
                }
                | GuardrailFailure::HttpObject {
                    status: status_code,
                    ..
                } => Some(*status_code),
                GuardrailFailure::ModifyResponse(_)
                | GuardrailFailure::SensitiveDataRoute(_)
                | GuardrailFailure::Undeliverable(_)
                | GuardrailFailure::Other(_) => None,
            },
        };
        Self::Other(generic_failure(error.to_string(), None, None, status, None))
    }
}
