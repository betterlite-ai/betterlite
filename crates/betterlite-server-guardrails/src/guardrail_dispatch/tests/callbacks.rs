use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::callback::LiveCallback;
use super::super::live::LiveGuardrail;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    FailureReply, GuardrailCallback, HeadersContext, ProxyCallback as _,
};
use crate::guardrails::pipeline_executor::hooks::PipelineGuardrail as _;

#[test]
fn callback_native_switches() {
    let mut settings = GuardrailSettings::default();
    settings.switches.use_native_during_call_hook = true;
    settings.switches.use_native_lifecycle_hooks = true;
    settings.switches.records_own_information = true;
    let callback = LiveCallback {
        live: Arc::new(LiveGuardrail::Compression),
        base: Arc::new(GuardrailBase::new(settings, false).unwrap()),
        scoping: CallbackScoping::default(),
        token: PreCallToken("test".to_owned()),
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
}

#[tokio::test]
async fn callback_default_hooks() {
    let settings = GuardrailSettings::default();
    let callback = LiveCallback {
        live: Arc::new(LiveGuardrail::Compression),
        base: Arc::new(GuardrailBase::new(settings, false).unwrap()),
        scoping: CallbackScoping::default(),
        token: PreCallToken("defaults".to_owned()),
    };
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = JsonMap::new();
    callback
        .moderation(&mut data, None, CallType::Acompletion)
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
