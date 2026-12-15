#![cfg(test)]

use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_core::api::vector_retrieval_context::Guardrails as _;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, PostCallSurface,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::{GuardrailFailure, SensitiveDataRouteFailure};
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_deployment::hook_target::{
    DeploymentHookTarget as _, HookTarget, PreCallOutcome, StampedKeyFields,
};
use betterlite_guardrails::guardrail_deployment::messages_hook::MessagesHookError;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatMessage;
use betterlite_server_guardrails::guardrails::pipeline_executor::hooks::{
    HookFuture, OwnGuardrailHooks, OwnPostCall, OwnPreCall, PipelineGuardrail, RegisteredEntry,
    RegisteredGuardrails, StepGuardrail,
};

use super::{Callbacks, Retrieval, ScanError, Scanner};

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
                own_apply_guardrail: self.0.settings.switches.uses_apply_guardrail_interface,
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
        for name in [
            "disabled",
            "mask",
            "block",
            "own",
            "reject",
            "route",
            "failure",
            "unchanged",
        ] {
            let mut base = GuardrailBase::new(GuardrailSettings::default(), true).unwrap();
            base.settings.switches.uses_apply_guardrail_interface =
                matches!(name, "mask" | "block");
            base.settings.guardrail_name = Some(name.to_owned());
            base.settings.event_hook = Some(LitellmParamsMode::One("pre_call".to_owned()));
            entries.push(RegisteredEntry(Arc::new(Held(Arc::new(base)))));
        }
        ready(RegisteredGuardrails(entries))
    }
}

#[tokio::test]
async fn runs_selected_classes_on_context_only() {
    let mut scanner = Scanner(&Registry);
    let data: JsonObject = serde_json::from_str(
        r#"{"metadata":{"guardrails":["block","mask"]},"input":"original","tools":[{}],"messages":[{"role":"user","content":"original"}]}"#).unwrap();
    let chosen = scanner.select(&data).await.unwrap();
    assert_eq!(chosen.len(), 2);
    let mask = chosen.first().unwrap();
    let block = chosen.last().unwrap();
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

impl OwnGuardrailHooks for Registry {
    fn pre_call<'hook>(
        &'hook self,
        call: OwnPreCall<'hook>,
    ) -> HookFuture<'hook, Result<PreCallOutcome, GuardrailFailure>> {
        assert_own_request(&call);
        assert_eq!(call.call_type, "acompletion");
        Box::pin(ready(match call.guardrail_name {
            "own" => Ok(PreCallOutcome::Data(
                serde_json::from_str(r#"{"messages":[{"role":"user","content":"hidden"}]}"#)
                    .unwrap(),
            )),
            "reject" => Ok(PreCallOutcome::Text("denied".to_owned())),
            "route" => Err(GuardrailFailure::SensitiveDataRoute(Box::new(
                SensitiveDataRouteFailure {
                    route_to_model: "local".to_owned(),
                    session_id: String::new(),
                    guardrail_name: None,
                    detection_info: Object::new(),
                    message: None,
                    sticky_session_routing: false,
                },
            ))),
            "failure" => Ok(PreCallOutcome::Failure(Box::new(GuardrailFailure::Other(
                "refused".to_owned(),
            )))),
            "unchanged" => Ok(PreCallOutcome::Unchanged),
            unexpected => panic!("unexpected own hook {unexpected}"),
        }))
    }

    fn post_call_success<'hook>(
        &'hook self,
        _call: OwnPostCall<'hook>,
    ) -> HookFuture<'hook, Result<Option<GuardrailValue>, GuardrailFailure>> {
        panic!("retrieval cannot run post-call hooks")
    }
}

#[tokio::test]
async fn own_hooks_scan_only_retrieved_messages() {
    let mut scanner = Scanner(&Registry);
    let data = own_request();
    let messages: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"user","content":"retrieved"}]"#).unwrap();
    let chosen = scanner.select(&data).await.unwrap();
    let [own, _, _, failure, unchanged] = chosen.as_slice() else {
        panic!("missing own hooks")
    };
    let hidden = scanner.scan(own, &data, messages.clone()).await.unwrap();
    assert_eq!(
        hidden,
        serde_json::from_str::<Vec<ChatMessage>>(r#"[{"role":"user","content":"hidden"}]"#)
            .unwrap()
    );
    assert_eq!(
        scanner
            .scan(unchanged, &data, messages.clone())
            .await
            .unwrap(),
        messages
    );
    let refused = scanner.scan(failure, &data, messages).await.unwrap_err();
    assert_eq!(refused.to_string(), "refused");
}

#[tokio::test]
async fn own_rejections_include_guardrail_context() {
    let mut scanner = Scanner(&Registry);
    let data = own_request();
    let messages: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"user","content":"retrieved"}]"#).unwrap();
    let chosen = scanner.select(&data).await.unwrap();
    let [_, reject, route, _, _] = chosen.as_slice() else {
        panic!("missing own hooks")
    };
    for (entry, name, message) in [
        (reject, "reject", "denied"),
        (
            route,
            "route",
            "route asked to reroute the request to local over retrieved content; a request cannot be rerouted after retrieval, so it was blocked",
        ),
    ] {
        let rejected = scanner
            .scan(entry, &data, messages.clone())
            .await
            .unwrap_err();
        assert_rejected(rejected, name, message);
    }
}

fn assert_rejected(error: ScanError, name: &str, message: &str) {
    let ScanError::Apply(failure) = error else {
        panic!("expected a rejection")
    };
    let GuardrailFailure::HttpObject { status, detail } = *failure else {
        panic!("expected an HTTP error")
    };
    assert_eq!(status, 400);
    for (field, expected) in [
        ("guardrail_name", name),
        ("guardrail_mode", "pre_call"),
        ("error", message),
    ] {
        assert_eq!(
            detail.get(field),
            Some(&GuardrailValue::Text(expected.to_owned()))
        );
    }
}

fn assert_own_request(call: &OwnPreCall<'_>) {
    assert_eq!(
        call.callback.unwrap().guardrail_name(),
        Some(call.guardrail_name)
    );
    assert!(!call.data.contains_key("litellm_metadata"));
    assert!(!call.data.contains_key("input"));
    assert!(!call.data.contains_key("tools"));
    assert_eq!(
        call.data.get("messages"),
        Some(&serde_json::from_str(r#"[{"role":"user","content":"retrieved"}]"#).unwrap())
    );
    let expected_key = serde_json::from_str::<Object>(
            r#"{"user_id":"user","team_id":"team","end_user_id":"end","api_key":"hash","request_route":"/chat"}"#
        ).unwrap();
    assert_eq!(call.user_api_key_dict, &expected_key);
}

fn own_request() -> JsonObject {
    serde_json::from_str(
        r#"{"metadata":{"guardrails":["own","reject","route","failure","unchanged"],"user_api_key_user_id":"user","user_api_key_team_id":"team","user_api_key_end_user_id":"end","user_api_key_hash":"hash","user_api_key_request_route":"/chat"},"input":"original","tools":[{}],"messages":[{"role":"user","content":"original"}]}"#
    ).unwrap()
}

#[test]
fn http_failures_keep_provider_detail_and_status() {
    let source = GuardrailFailure::HttpObject {
        status: 403,
        detail: serde_json::from_str(r#"{"guardrail_name":"original","error":"blocked"}"#).unwrap(),
    };
    let error = ScanError::from(MessagesHookError::Failed {
        failure: Box::new(source),
        guardrail_name: Some("guard".to_owned()),
        event_hook: Some(LitellmParamsMode::One("pre_call".to_owned())),
    });
    let ScanError::Apply(failure) = error else {
        panic!("lost HTTP failure")
    };
    assert_eq!(
        *failure,
        GuardrailFailure::HttpObject {
            status: 403,
            detail: serde_json::from_str(
                r#"{"error":"blocked","guardrail_name":"original","guardrail_mode":"pre_call"}"#
            )
            .unwrap(),
        }
    );
}

#[tokio::test]
async fn retrieval_has_no_post_call_hook() {
    let entries = Registry.callbacks().await;
    let hooks = Retrieval(StepGuardrail {
        handle: entries.0.first().unwrap().0.as_ref(),
        own_hooks: &Registry,
        name: "disabled",
    });
    let result = hooks
        .post_call_success(
            HookTarget::Own,
            &StampedKeyFields::default(),
            &mut Object::new(),
            GuardrailValue::Null,
        )
        .await
        .unwrap();
    assert_eq!(result, None);
}
