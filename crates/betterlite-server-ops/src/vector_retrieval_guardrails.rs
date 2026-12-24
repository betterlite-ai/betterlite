use std::collections::BTreeSet;
use std::future::{Future, ready};
use std::mem;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_core::api::vector_retrieval_context::Guardrails;
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::{
    DeploymentHookTarget, HookTarget, PreCallOutcome, StampedKeyFields,
};
use betterlite_guardrails::guardrail_deployment::messages_hook::{MessagesHook as _, MessagesHookError};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::{GlobalSkipFlags, ScopeFlags};
use betterlite_guardrails::guardrail_registry::rows::GuardrailRows;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatMessage;
use betterlite_server_guardrails::guardrail_dispatch::classes::GuardrailClasses;
use betterlite_server_guardrails::guardrail_message_scope::exception::{
    FastapiInstall, GuardrailCallback, HttpException, RaisedError, add_guardrail_context, pre_call_rejection,
};
use betterlite_server_guardrails::guardrails::chat_guardrail_translation::rewrites::process_input::{InputScope, process_input_messages};
use betterlite_server_guardrails::guardrails::pipeline_executor::hooks::{
    OwnGuardrailHooks, OwnPreCall, RegisteredEntry, RegisteredGuardrails, StepGuardrail,
};
use betterlite_server_guardrails::guardrails::unified_chat::chat::ChatTranslationError;
use betterlite_server_guardrails::guardrails::unified_guardrail::failures::AdapterFailure as _;
use thiserror::Error;

mod tests;

pub trait Callbacks: OwnGuardrailHooks {
    fn callbacks(&self) -> impl Future<Output = RegisteredGuardrails> + Send;
}

impl<R: GuardrailRows + 'static> Callbacks for GuardrailClasses<R> {
    async fn callbacks(&self) -> RegisteredGuardrails {
        self.pipeline().await
    }
}

pub struct Scanner<'hooks, S>(pub &'hooks S);

#[derive(Debug, Error)]
pub enum ScanError {
    #[error(transparent)]
    Selection(#[from] GuardrailSelectionError),
    #[error(transparent)]
    Apply(Box<GuardrailFailure>),
    #[error("invalid guardrail request or messages")]
    Format(#[from] serde_json::Error),
}

impl<S: Callbacks> Guardrails for Scanner<'_, S> {
    type Callback = RegisteredEntry;
    type Error = ScanError;

    async fn select(&mut self, data: &JsonObject) -> Result<Vec<RegisteredEntry>, ScanError> {
        let fields: Object = serde_json::from_value(serde_json::to_value(data)?)?;
        let mut selected = Vec::new();
        let suppressed = BTreeSet::new();
        for entry in self.0.callbacks().await.0 {
            if entry.0.guardrail_base().should_run_guardrail(
                &fields,
                GuardrailEventHooks::PreCall,
                &suppressed,
            )? {
                selected.push(entry);
            }
        }
        Ok(selected)
    }

    async fn scan(
        &mut self,
        callback: &RegisteredEntry,
        data: &JsonObject,
        messages: Vec<ChatMessage>,
    ) -> Result<Vec<ChatMessage>, ScanError> {
        let fields = serde_json::from_value(serde_json::to_value(data)?)?;
        let context: Vec<GuardrailValue> = serde_json::from_value(serde_json::to_value(messages)?)?;
        let handle = callback.0.as_ref();
        let hooks = Retrieval(StepGuardrail {
            handle,
            own_hooks: self.0,
            name: handle.guardrail_name().unwrap_or_default(),
        });
        let scanned = handle
            .guardrail_base()
            .pre_call_hook_on_messages(&hooks, &fields, &context)
            .await?;
        Ok(serde_json::from_value(serde_json::to_value(scanned)?)?)
    }
}

struct Retrieval<'hook>(StepGuardrail<'hook>);

impl DeploymentHookTarget for Retrieval<'_> {
    async fn pre_call(
        &self,
        target: HookTarget,
        key: &StampedKeyFields,
        data: &mut Object,
        _call_type: CallType,
    ) -> Result<PreCallOutcome, GuardrailFailure> {
        let step = &self.0;
        match target {
            HookTarget::Own => {
                let key_fields = auth_fields(key);
                step.own_hooks
                    .pre_call(OwnPreCall {
                        guardrail_name: step.name,
                        callback: Some(step.handle),
                        data,
                        user_api_key_dict: &key_fields,
                        call_type: "acompletion",
                    })
                    .await
            }
            HookTarget::Unified => {
                let scope = InputScope {
                    flags: ScopeFlags::resolve(
                        &step.handle.skip_flags(),
                        &GlobalSkipFlags::default(),
                    ),
                    guardrail_name: step.handle.guardrail_name(),
                };
                let _skip = process_input_messages(data, step, &scope, None)
                    .await
                    .map_err(|error| ChatTranslationError::Input(error).into_failure())?;
                Ok(PreCallOutcome::Data(mem::take(data)))
            }
        }
    }

    fn post_call_success(
        &self,
        _target: HookTarget,
        _key: &StampedKeyFields,
        _data: &mut Object,
        _response: GuardrailValue,
    ) -> impl Future<Output = Result<Option<GuardrailValue>, GuardrailFailure>> + Send {
        ready(Ok(None))
    }
}

fn auth_fields(key: &StampedKeyFields) -> Object {
    let mut fields = Object::new();
    for (name, value) in [
        ("user_id", &key.user_id),
        ("team_id", &key.team_id),
        ("end_user_id", &key.end_user_id),
        ("api_key", &key.api_key_hash),
        ("request_route", &key.request_route),
    ] {
        if let Some(text) = value {
            fields.insert(name.to_owned(), GuardrailValue::Text(text.clone()));
        }
    }
    fields
}

impl From<MessagesHookError> for ScanError {
    fn from(error: MessagesHookError) -> Self {
        let (raised, guardrail_name, mode) = match error {
            MessagesHookError::Rejected {
                message,
                guardrail_name,
                event_hook,
            } => (
                pre_call_rejection(
                    &message,
                    guardrail_name.as_deref(),
                    FastapiInstall::Installed,
                ),
                guardrail_name,
                event_hook,
            ),
            MessagesHookError::Failed {
                failure,
                guardrail_name,
                event_hook,
            } => {
                let GuardrailFailure::HttpObject { status, detail } = *failure else {
                    return Self::Apply(failure);
                };
                let http = HttpException {
                    status_code: status,
                    detail: GuardrailValue::Object(detail.into_iter().collect()),
                };
                (RaisedError::Http(http), guardrail_name, event_hook)
            }
        };
        enrich(raised, guardrail_name, mode)
    }
}

fn enrich(
    mut raised: RaisedError,
    guardrail_name: Option<String>,
    mode: Option<LitellmParamsMode>,
) -> ScanError {
    let converted = mode
        .map(|value| serde_json::to_value(value).and_then(serde_json::from_value))
        .transpose();
    let context = match converted {
        Ok(event_hook) => GuardrailCallback {
            guardrail_name,
            event_hook,
        },
        Err(source) => return ScanError::Format(source),
    };
    add_guardrail_context(&mut raised, &context, FastapiInstall::Installed);
    let RaisedError::Http(HttpException {
        status_code,
        detail: GuardrailValue::Object(detail),
    }) = raised
    else {
        return ScanError::Apply(Box::new(GuardrailFailure::Other(
            "invalid guardrail rejection".to_owned(),
        )));
    };
    ScanError::Apply(Box::new(GuardrailFailure::HttpObject {
        status: status_code,
        detail: detail.into_iter().collect(),
    }))
}
