use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_core::api::vector_retrieval_context::HookError;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, PostCallSurface,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_server::vector_retrieval_guardrails::{Callbacks, ScanError};
use betterlite_server_guardrails::guardrails::chat_guardrail_translation::rewrites::error::InputError;
use betterlite_server_guardrails::guardrails::pipeline_executor::hooks::{
    HookFuture, PipelineGuardrail, RegisteredEntry, RegisteredGuardrails,
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::super::error::SdkHttpError;
use super::super::result::Failure;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    #[default]
    Off,
    Mask,
    Block,
}

type Trace = Arc<Mutex<Vec<(String, String)>>>;

pub(super) struct Script {
    trace: Trace,
    entries: Vec<RegisteredEntry>,
}

impl Script {
    pub(super) fn new(mode: Mode) -> Result<Self, SdkHttpError> {
        let trace = Trace::default();
        let mut entries = Vec::new();
        if mode != Mode::Off {
            for name in ["disabled", "mask_a", "mask_b"] {
                let mut base = GuardrailBase::new(GuardrailSettings::default(), true)
                    .map_err(|error| SdkHttpError::Invalid(error.to_string()))?;
                base.settings.guardrail_name = Some(name.to_owned());
                base.settings.event_hook = Some(LitellmParamsMode::One("pre_call".to_owned()));
                base.settings.default_on = name != "disabled";
                let mask = Mask {
                    base: Arc::new(base),
                    mode,
                    trace: Arc::clone(&trace),
                };
                entries.push(RegisteredEntry(Arc::new(mask)));
            }
        }
        Ok(Self { trace, entries })
    }
    pub(super) fn scans(&self) -> Vec<(String, String)> {
        self.trace
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Callbacks for Script {
    fn callbacks(&self) -> impl Future<Output = RegisteredGuardrails> + Send {
        ready(RegisteredGuardrails(self.entries.clone()))
    }
}

struct Mask {
    base: Arc<GuardrailBase>,
    mode: Mode,
    trace: Trace,
}

impl PipelineGuardrail for Mask {
    fn guardrail_base(&self) -> &Arc<GuardrailBase> {
        &self.base
    }
    fn guardrail_name(&self) -> Option<&str> {
        self.base.settings.guardrail_name.as_deref()
    }
    fn records_own_information(&self) -> bool {
        false
    }
    fn messages_cover_full_request(&self) -> bool {
        true
    }
    fn scan_raw_request(&self) -> bool {
        false
    }
    fn hook_surface(&self) -> HookSurface {
        HookSurface {
            apply: ApplySurface {
                own_apply_guardrail: true,
                use_native_lifecycle_hooks: false,
            },
            post_call: PostCallSurface {
                own_success_hook: false,
                own_streaming_iterator_hook: false,
            },
        }
    }

    fn apply_guardrail<'guardrail>(
        &'guardrail self,
        mut inputs: GuardrailApiInputs,
        _request_data: &'guardrail mut Object,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&'guardrail mut GuardrailLogTarget>,
    ) -> HookFuture<'guardrail, Result<GuardrailApiInputs, GuardrailFailure>> {
        Box::pin(async move {
            let name = self.guardrail_name().unwrap_or_default();
            let text = inputs
                .texts
                .as_mut()
                .and_then(|texts| texts.first_mut())
                .ok_or_else(|| GuardrailFailure::Other("missing context text".to_owned()))?;
            self.trace
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((name.to_owned(), text.clone()));
            if name == "mask_a" {
                text.push_str("masked");
            } else if self.mode == Mode::Block {
                return Err(blocked());
            } else if let Some(messages) = inputs.structured_messages.as_mut() {
                if text.contains("\n\nb\n") {
                    messages.clear();
                } else {
                    messages.extend_from_within(..);
                }
            }
            Ok(inputs)
        })
    }
}

pub(super) fn project(error: HookError<ScanError>) -> Result<Failure, SdkHttpError> {
    match error {
        HookError::Search(failure) => Ok(Failure {
            class: "VectorStoreSearchError".to_owned(),
            status: failure.status,
            kind: Some(Some(failure.kind.to_owned())),
            param: Some(failure.param),
            code: Some(Some(failure.code.to_owned())),
            message: failure.message,
        }),
        HookError::Guardrail(ScanError::Apply(source)) => {
            let InputError::Guardrail(GuardrailFailure::HttpObject { status, mut detail }) =
                *source
            else {
                return Err(SdkHttpError::Unprojected(source.to_string()));
            };
            detail.insert(
                "status".to_owned(),
                GuardrailValue::UnsignedInteger(u64::from(status)),
            );
            serde_json::to_value(detail)
                .and_then(serde_json::from_value)
                .map_err(SdkHttpError::Serialize)
        }
        HookError::Guardrail(source) => Err(SdkHttpError::Unprojected(source.to_string())),
        HookError::Log(source) => Err(SdkHttpError::Serialize(source)),
    }
}

fn blocked() -> GuardrailFailure {
    let mut detail = IndexMap::new();
    for (field, value) in [
        ("class", "BadRequestError"),
        ("type", "guardrail_intervention"),
        ("code", "guardrail_blocked"),
        ("message", "litellm.BadRequestError: blocked"),
    ] {
        detail.insert(field.to_owned(), GuardrailValue::Text(value.to_owned()));
    }
    detail.insert("param".to_owned(), GuardrailValue::Null);
    GuardrailFailure::HttpObject {
        status: 400,
        detail,
    }
}
