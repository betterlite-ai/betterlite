#![cfg(test)]

use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_core::api::vector_retrieval_context::Guardrails as _;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, PostCallSurface,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatMessage;
use betterlite_server_guardrails::guardrails::pipeline_executor::hooks::{
    HookFuture, PipelineGuardrail, RegisteredEntry, RegisteredGuardrails,
};

use super::{Applied, Callbacks, ScanError, Scanner};
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;

struct Held(Arc<GuardrailBase>);

impl PipelineGuardrail for Held {
    fn guardrail_base(&self) -> &Arc<GuardrailBase> {
        &self.0
    }
    fn guardrail_name(&self) -> Option<&str> {
        self.0.settings.guardrail_name.as_deref()
    }
    fn records_own_information(&self) -> bool {
        false
    }
    fn messages_cover_full_request(&self) -> bool {
        self.guardrail_name() == Some("block")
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
        request_data: &'guardrail mut Object,
        input_type: GuardrailInputType,
        _logging_obj: Option<&'guardrail mut GuardrailLogTarget>,
    ) -> HookFuture<'guardrail, Result<GuardrailApiInputs, GuardrailFailure>> {
        Box::pin(async move {
            assert_eq!(input_type, GuardrailInputType::Request);
            assert!(request_data.contains_key("messages"));
            assert!(request_data.contains_key("litellm_metadata"));
            assert!(!request_data.contains_key("input"));
            assert!(!request_data.contains_key("tools"));
            if self.guardrail_name() == Some("block") {
                return Err(GuardrailFailure::Http {
                    status: 400,
                    detail: "blocked".to_owned(),
                });
            }
            assert_eq!(inputs.texts, Some(vec!["retrieved".to_owned()]));
            inputs.texts = Some(vec!["masked".to_owned()]);
            Ok(inputs)
        })
    }
}

struct Registry;
impl Callbacks for Registry {
    fn callbacks(&self) -> impl Future<Output = RegisteredGuardrails> + Send {
        let mut entries = Vec::new();
        for name in ["disabled", "mask", "block"] {
            let mut base = GuardrailBase::new(GuardrailSettings::default(), true).unwrap();
            base.settings.guardrail_name = Some(name.to_owned());
            base.settings.event_hook = Some(LitellmParamsMode::One("pre_call".to_owned()));
            entries.push(RegisteredEntry(Arc::new(Held(Arc::new(base)))));
        }
        ready(RegisteredGuardrails(entries))
    }
}

#[tokio::test]
async fn runs_selected_classes_on_context_only() {
    let mut scanner = Scanner(Registry);
    let data: JsonObject = serde_json::from_str(
        r#"{"metadata":{"guardrails":["block","mask"]},"input":"original","tools":[{}],"messages":[{"role":"user","content":"original"}]}"#).unwrap();
    let chosen = scanner.select(&data).await.unwrap();
    assert_eq!(chosen.len(), 2);
    let mask = chosen.first().unwrap();
    let block = chosen.last().unwrap();
    assert!(!Applied(mask).messages_cover_full_request());
    assert!(Applied(block).messages_cover_full_request());
    let messages = serde_json::from_str(r#"[{"role":"user","content":"retrieved"}]"#).unwrap();
    let masked = scanner.scan(mask, &data, messages).await.unwrap();
    assert_eq!(
        masked,
        serde_json::from_str::<Vec<ChatMessage>>(r#"[{"role":"user","content":"masked"}]"#)
            .unwrap()
    );
    assert!(matches!(
        scanner.scan(block, &data, masked).await,
        Err(ScanError::Apply(_))
    ));
}
