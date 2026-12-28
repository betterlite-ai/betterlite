use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_deployment::hook_target::{
    DeploymentHookTarget, HookTarget, PreCallOutcome, StampedKeyFields,
};
use betterlite_guardrails::guardrail_deployment::hooks::{DeploymentHooks as _, PreCallContext};
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::callback::LiveCallback;
use super::super::classes::GuardrailClasses;
use super::super::live::LiveGuardrail;
use super::test_ports::{clock, stream_parts};
use super::{PERMISSION, POLICY, install, loaded_classes, ports, runtime};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    FailureReply, GuardrailCallback, GuardrailEvent, HeadersContext, PreCallReturn,
    ProxyCallback as _,
};
use crate::guardrails::pipeline_executor::hooks::{
    PipelineGuardrail as _, PipelineGuardrailLookup as _,
};

#[derive(Default)]
struct Probe {
    called: AtomicBool,
}

impl DeploymentHookTarget for Probe {
    fn pre_call(
        &self,
        _target: HookTarget,
        _key: &StampedKeyFields,
        _data: &mut BTreeMap<String, GuardrailValue>,
        _call_type: CallType,
    ) -> impl Future<Output = Result<PreCallOutcome, GuardrailFailure>> + Send {
        self.called.store(true, Ordering::SeqCst);
        ready(Ok(PreCallOutcome::Unchanged))
    }
    fn post_call_success(
        &self,
        _: HookTarget,
        _: &StampedKeyFields,
        _: &mut BTreeMap<String, GuardrailValue>,
        _: GuardrailValue,
    ) -> impl Future<Output = Result<Option<GuardrailValue>, GuardrailFailure>> + Send {
        let outcome: Option<GuardrailValue> = None;
        ready(Ok(outcome))
    }
}

#[test]
fn callback_native_switches() {
    let mut settings = GuardrailSettings::default();
    settings.switches.use_native_during_call_hook = true;
    settings.switches.use_native_lifecycle_hooks = true;
    settings.switches.records_own_information = true;
    let callback = LiveCallback {
        live: Arc::new(LiveGuardrail::Compression),
        base: Arc::new(GuardrailBase::new(settings, false).unwrap()),
        token: PreCallToken("test".to_owned()),
        scoping: CallbackScoping {
            skip_system_message: Some(true),
            skip_tool_message: Some(false),
            scan_only_tool_results: Some(true),
        },
        stream_parts: stream_parts(),
        clock: clock(),
    };
    assert_eq!(callback.class_name(), "Compression");
    assert!(!callback.is_base_logger());
    assert!(!callback.enforces_request_content());
    assert!(callback.use_native_lifecycle_hooks());
    assert!(callback.hook_surface().apply.use_native_lifecycle_hooks);
    assert!(callback.records_own_information());
    let guard: &dyn GuardrailCallback = callback.guardrail().unwrap();
    assert!(guard.use_native_during_call_hook());
    assert!(!guard.event_hook_is_set());
    assert!(guard.moderation_check().is_none());
    assert!(!guard.run_in_parallel());
    assert!(!guard.scan_raw_request());
    assert_eq!(
        guard.skip_flags(),
        GuardrailSkipFlags {
            skip_system_message: Some(true),
            skip_tool_message: Some(false),
            scan_only_tool_results: Some(true),
        }
    );
}

fn default_callback() -> LiveCallback {
    let settings = GuardrailSettings::default();
    LiveCallback {
        live: Arc::new(LiveGuardrail::Compression),
        base: Arc::new(GuardrailBase::new(settings, false).unwrap()),
        token: PreCallToken("defaults".to_owned()),
        scoping: CallbackScoping::default(),
        stream_parts: stream_parts(),
        clock: clock(),
    }
}

#[test]
fn callback_default_settings() {
    let callback = default_callback();
    assert_eq!(callback.class_name(), "Compression");
    assert!(!callback.is_base_logger());
    assert!(!callback.enforces_request_content());
    assert!(!callback.use_native_lifecycle_hooks());
    let guard = callback.guardrail().unwrap();
    assert_eq!(guard.skip_flags(), GuardrailSkipFlags::default());
    assert_eq!(guard.guardrail_name(), None);
    assert!(!guard.run_in_parallel());
    assert!(!guard.scan_raw_request());
    assert!(!guard.use_native_during_call_hook());
    assert!(!guard.event_hook_is_set());
    assert_eq!(guard.moderation_check(), None);
}

#[tokio::test]
async fn callback_default_hooks() {
    let callback = default_callback();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = JsonMap::new();
    callback
        .moderation(&mut data, None, HookCallType::Known(CallType::Acompletion))
        .await
        .unwrap();
    assert!(data.is_empty());
    let error = ProxyHookError::Other("original".to_owned());
    let reply = callback
        .post_call_failure(&mut data, &error, &key, Some("trace"))
        .await
        .unwrap();
    assert_eq!(reply, FailureReply::Original);
    let response = serde_json::from_str(r#"{"ok":true}"#).unwrap();
    let headers = callback
        .response_headers(&data, &key, &response, &HeadersContext::default())
        .await
        .unwrap();
    assert!(headers.is_empty());
    let body: JsonValue = serde_json::from_str(r#"{"ok":true}"#).unwrap();
    assert_eq!(
        callback
            .post_call_success(&mut data, None, body)
            .await
            .unwrap(),
        None
    );
}

#[test]
fn callback_event_conversion() {
    assert_eq!(
        GuardrailEventHooks::from(GuardrailEvent::PreCall),
        GuardrailEventHooks::PreCall
    );
    assert_eq!(
        GuardrailEventHooks::from(GuardrailEvent::PostCall),
        GuardrailEventHooks::PostCall
    );
    assert_eq!(
        GuardrailEventHooks::from(GuardrailEvent::DuringCall),
        GuardrailEventHooks::DuringCall
    );
    assert_eq!(
        GuardrailEventHooks::from(GuardrailEvent::LoggingOnly),
        GuardrailEventHooks::LoggingOnly
    );
    assert_eq!(
        GuardrailEventHooks::from(GuardrailEvent::PreMcpCall),
        GuardrailEventHooks::PreMcpCall
    );
    assert_eq!(
        GuardrailEventHooks::from(GuardrailEvent::DuringMcpCall),
        GuardrailEventHooks::DuringMcpCall
    );
    assert_eq!(
        GuardrailEventHooks::from(GuardrailEvent::PostMcpCall),
        GuardrailEventHooks::PostMcpCall
    );
    assert_eq!(
        GuardrailEventHooks::from(GuardrailEvent::RealtimeInputTranscription),
        GuardrailEventHooks::RealtimeInputTranscription
    );
}

#[tokio::test]
async fn callback_gate_and_marker() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "one", PERMISSION).await;
    let classes = Arc::new(GuardrailClasses::new(held, store));
    let source = classes.callbacks();
    let listed = source.callbacks().await;
    let callback = &listed[0];
    assert!(callback.overrides().request.pre_call);
    assert!(callback.overrides().streaming.iterator);
    assert!(callback.overrides().post_call.success);
    assert!(!callback.overrides().apply_guardrail);
    let guard = callback.guardrail().unwrap();
    assert!(guard.run_in_parallel());
    assert!(guard.scan_raw_request());
    assert!(guard.event_hook_is_set());
    assert!(!guard.use_native_during_call_hook());
    let mut data = JsonMap::new();
    assert!(
        guard
            .should_run_guardrail(&data, GuardrailEvent::PreCall)
            .unwrap()
    );
    assert!(
        !guard
            .should_run_guardrail(&data, GuardrailEvent::DuringCall)
            .unwrap()
    );
    guard.mark_pre_call_hook_ran(&mut data);
    guard.mark_pre_call_hook_ran(&mut data);
    let markers = data["metadata"]["_pre_call_executed_guardrails"]
        .as_array()
        .unwrap();
    assert_eq!(markers.len(), 1);
    assert!(markers[0].as_str().unwrap().ends_with(":guard-one"));
}

#[tokio::test]
async fn callback_skip_flags_keep_overrides() {
    let params = concat!(
        r#"{"guardrail":"vigil_guard","mode":"pre_call","#,
        r#""skip_system_message_in_guardrail":true,"skip_tool_message_in_guardrail":false}"#
    );
    let classes = loaded_classes("vigil", params).await;
    let listed = classes.callbacks().callbacks().await;
    let flags = listed[0].guardrail().unwrap().skip_flags();
    assert_eq!(
        flags,
        GuardrailSkipFlags {
            skip_system_message: Some(true),
            skip_tool_message: Some(false),
            scan_only_tool_results: None,
        }
    );
    let plain = loaded_classes("vigil", r#"{"guardrail":"vigil_guard","mode":"pre_call"}"#).await;
    let plain_listed = plain.callbacks().callbacks().await;
    assert_eq!(
        plain_listed[0].guardrail().unwrap().skip_flags(),
        GuardrailSkipFlags::default()
    );
}

#[tokio::test]
async fn callback_shared_token() {
    let settings = ports();
    let token = settings.token.clone();
    let (held, store) = runtime(settings);
    install(&held, "policy", POLICY).await;
    let classes = Arc::new(GuardrailClasses::new(held, store));
    let listed = classes.callbacks().callbacks().await;
    let guard = listed[0].guardrail().unwrap();
    let mut marked = JsonMap::new();
    guard.mark_pre_call_hook_ran(&mut marked);
    let mut kwargs: BTreeMap<String, GuardrailValue> =
        serde_json::from_value(JsonValue::Object(marked)).unwrap();
    kwargs.insert(
        "guardrails".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Text("guard-policy".to_owned())]),
    );
    let policy = classes.pipeline().await.find("guard-policy").unwrap();
    let base = policy.guardrail_base().as_ref();
    let probe = Probe::default();
    let suppressed = BTreeSet::new();
    let shared = PreCallContext {
        token: &token,
        suppressed: &suppressed,
    };
    let _skipped = base
        .pre_call_deployment_hook(&probe, &shared, kwargs.clone(), Some(CallType::Acompletion))
        .await
        .unwrap();
    assert!(!probe.called.load(Ordering::SeqCst));
    let foreign_token = PreCallToken("other-token".to_owned());
    let foreign = PreCallContext {
        token: &foreign_token,
        suppressed: &suppressed,
    };
    let _called = base
        .pre_call_deployment_hook(&probe, &foreign, kwargs, Some(CallType::Acompletion))
        .await
        .unwrap();
    assert!(probe.called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn callback_live_permission() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "one", PERMISSION).await;
    let classes = Arc::new(GuardrailClasses::new(held, store));
    let source = classes.callbacks();
    let listed = source.callbacks().await;
    let fields = BTreeMap::from([("api_key".to_owned(), JsonData::String("sk-test".to_owned()))]);
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let mut data =
        serde_json::from_str(r#"{"tools":[{"type":"function","function":{"name":"denied"}}]}"#)
            .unwrap();
    let result = listed[0]
        .pre_call(&key, &mut data, HookCallType::Known(CallType::Acompletion))
        .await;
    assert!(matches!(
        result,
        Err(ProxyHookError::Http { status: 400, .. })
    ));
    let body = serde_json::from_str(r#"{"choices":[{"message":{"tool_calls":[{"id":"id","type":"function","function":{"name":"denied","arguments":"{}"}}]}}]}"#).unwrap();
    let result_post = listed[0]
        .post_call_success(&mut data, Some(&key), body)
        .await;
    assert!(matches!(
        result_post,
        Err(ProxyHookError::GuardrailRaised { status: 400, .. })
    ));
}

#[tokio::test]
async fn callback_presidio_roundtrip() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input","default_on":true}"#,
    )
    .await;
    let classes = Arc::new(GuardrailClasses::new(held, store));
    let listed = classes.callbacks().callbacks().await;
    let callback = &listed[0];
    assert_eq!(callback.class_name(), "_OPTIONAL_PresidioPIIMasking");
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = JsonMap::new();
    let pre = callback
        .pre_call(&key, &mut data, HookCallType::Known(CallType::Acompletion))
        .await
        .unwrap();
    assert_eq!(pre, PreCallReturn::Data(JsonMap::new()));
    let body = serde_json::from_str::<JsonValue>(r#"{"ok":true}"#).unwrap();
    let post = callback
        .post_call_success(&mut data, Some(&key), body.clone())
        .await
        .unwrap();
    assert_eq!(post, Some(body));
}

#[tokio::test]
async fn callback_presidio_updates_request_and_restores_response() {
    let settings = ports();
    let (held, store) = runtime(settings);
    let params = concat!(
        r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input","#,
        r#""default_on":true,"output_parse_pii":true,"mock_redacted_text":{"text":"MASKED","items":[]}}"#
    );
    install(&held, "pii", params).await;
    let classes = Arc::new(GuardrailClasses::new(held, store));
    let callbacks = classes.callbacks().callbacks().await;
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"call me at 555-0100"}]}"#)
            .unwrap();
    let outcome = callbacks[0]
        .pre_call(&key, &mut data, HookCallType::Known(CallType::Acompletion))
        .await
        .unwrap();
    assert_eq!(data["messages"][0]["content"], "MASKED");
    assert_eq!(outcome, PreCallReturn::Data(data));
    let mut context =
        serde_json::from_str(r#"{"metadata":{"pii_tokens":{"<PHONE_NUMBER_1>":"555-0100"}}}"#)
            .unwrap();
    let answer = serde_json::from_str(concat!(
        r#"{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"gpt-4o","#,
        r#""choices":[{"index":0,"message":{"role":"assistant","content":"call <PHONE_NUMBER_1>"},"finish_reason":"stop"}]}"#
    )).unwrap();
    let restored = callbacks[1]
        .post_call_success(&mut context, Some(&key), answer)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        restored["choices"][0]["message"]["content"],
        "call 555-0100"
    );
}

#[tokio::test]
async fn callback_reports_invalid_guardrail_fields() {
    let classes = loaded_classes("policy", POLICY).await;
    let callbacks = classes.callbacks().callbacks().await;
    let callback = &callbacks[0];
    let invalid_number = JsonMap::from_iter([(
        "$serde_json::private::Number".to_owned(),
        JsonValue::String("invalid".to_owned()),
    )]);
    let mut data = JsonMap::from_iter([("value".to_owned(), JsonValue::Object(invalid_number))]);
    let error = callback
        .moderation(&mut data, None, HookCallType::Known(CallType::Acompletion))
        .await
        .unwrap_err();
    assert!(matches!(error, ProxyHookError::Http { status: 500, .. }));
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let headers = callback
        .response_headers(&data, &key, &JsonValue::Null, &HeadersContext::default())
        .await
        .unwrap_err();
    assert!(matches!(headers, ProxyHookError::Http { status: 500, .. }));
}
