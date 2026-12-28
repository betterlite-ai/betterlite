use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;

use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink, GuardrailStatus,
};

use super::super::classes::GuardrailClasses;
use super::{
    PERMISSION, POLICY, SEMANTIC, caller, install, install_named, ports, runtime, semantic_classes,
};
use crate::guardrails::pipeline_executor::hooks::{
    OwnGuardrailHooks as _, OwnPostCall, OwnPreCall, PipelineGuardrailLookup as _,
};

#[derive(Default)]
struct Spans(Mutex<Vec<GuardrailStatus>>);

impl GuardrailSpanSink for Spans {
    fn emit(&self, record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record.guardrail_status);
        Ok(())
    }
}

fn records(data: &BTreeMap<String, GuardrailValue>) -> Vec<GuardrailValue> {
    let Some(GuardrailValue::Object(metadata)) = data.get("metadata") else {
        panic!("missing guardrail metadata");
    };
    let Some(GuardrailValue::Array(entries)) =
        metadata.get("standard_logging_guardrail_information")
    else {
        panic!("missing guardrail record");
    };
    entries.clone()
}

fn record_text(record: &GuardrailValue, field: &str) -> String {
    let GuardrailValue::Object(fields) = record else {
        panic!("record is not an object");
    };
    let Some(GuardrailValue::Text(text)) = fields.get(field) else {
        panic!("record field {field} is not text");
    };
    text.clone()
}

fn assert_record(
    data: &BTreeMap<String, GuardrailValue>,
    name: &str,
    status: &str,
) -> GuardrailValue {
    let listed = records(data);
    assert_eq!(listed.len(), 1);
    let record = listed[0].clone();
    assert_eq!(record_text(&record, "guardrail_name"), name);
    assert_eq!(record_text(&record, "guardrail_status"), status);
    record
}

fn message_request() -> BTreeMap<String, GuardrailValue> {
    serde_json::from_str(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hello"}]}"#)
        .unwrap()
}

fn denied_request() -> BTreeMap<String, GuardrailValue> {
    serde_json::from_str(r#"{"tools":[{"type":"function","function":{"name":"denied"}}]}"#).unwrap()
}

fn denied_response() -> GuardrailValue {
    serde_json::from_str(r#"{"choices":[{"message":{"tool_calls":[{"id":"id","type":"function","function":{"name":"denied","arguments":"{}"}}]}}]}"#).unwrap()
}

fn assert_tool_blocked(failure: &GuardrailFailure) {
    let GuardrailFailure::GuardrailRaised { status_code, .. } = failure else {
        panic!("expected a guardrail intervention");
    };
    assert_eq!(*status_code, 400);
}

#[tokio::test]
async fn pipeline_own_hooks() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "one", PERMISSION).await;
    let classes = GuardrailClasses::new(Arc::clone(&held), store);
    let selected = classes.pipeline().await.find("guard-one").unwrap();
    held.handler()
        .write()
        .await
        .delete_in_memory_guardrail("one");
    assert!(classes.by_name("guard-one").await.is_none());
    let mut data = denied_request();
    let key = BTreeMap::new();
    let pre = classes
        .pre_call(OwnPreCall {
            guardrail_name: "guard-one",
            callback: Some(selected.as_ref()),
            data: &mut data,
            user_api_key_dict: &key,
            call_type: "acompletion",
        })
        .await;
    assert!(matches!(
        pre,
        Err(GuardrailFailure::HttpObject { status: 400, .. })
    ));
    let mut post_data = BTreeMap::new();
    let mut response = Some(denied_response());
    let post = classes
        .post_call_success(OwnPostCall {
            guardrail_name: "guard-one",
            callback: Some(selected.as_ref()),
            data: &mut post_data,
            user_api_key_dict: &key,
            response: &mut response,
        })
        .await
        .unwrap_err();
    assert_tool_blocked(&post);
}

#[tokio::test]
async fn pipeline_undecorated_hooks_leave_metadata_alone() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "policy", POLICY).await;
    let classes = GuardrailClasses::new(held, store);
    let key = BTreeMap::new();
    let mut data = message_request();
    let pre = classes
        .pre_call(OwnPreCall {
            guardrail_name: "guard-policy",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            call_type: "acompletion",
        })
        .await
        .unwrap();
    assert!(matches!(pre, PreCallOutcome::Unchanged));
    let mut response = Some(denied_response());
    let post = classes
        .post_call_success(OwnPostCall {
            guardrail_name: "guard-policy",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            response: &mut response,
        })
        .await
        .unwrap();
    assert_eq!(post, None);
    assert_eq!(data, message_request());
    assert_eq!(response, Some(denied_response()));
}

#[tokio::test]
async fn pipeline_pre_call_returns_data() {
    let settings = ports();
    let (held, store) = runtime(settings);
    let non_raw = r#"{"guardrail":"tool_permission","mode":"pre_call","default_on":true}"#;
    install(&held, "tools", non_raw).await;
    let classes = GuardrailClasses::new(held, store);
    let registered = classes.pipeline().await;
    let callback = registered.find("guard-tools").unwrap();
    let live = classes.live("tools").await.unwrap();
    let mut direct = message_request();
    let outcome = live
        .pre_call(&caller(), &mut direct, "acompletion")
        .await
        .unwrap();
    let PreCallOutcome::Data(returned) = outcome else {
        panic!("ToolPermission returns the request data");
    };
    assert_eq!(returned, direct);
    let key = BTreeMap::new();
    let mut data = message_request();
    let result = classes
        .pre_call(OwnPreCall {
            guardrail_name: "guard-tools",
            callback: Some(callback.as_ref()),
            data: &mut data,
            user_api_key_dict: &key,
            call_type: "acompletion",
        })
        .await
        .unwrap();
    let PreCallOutcome::Data(pipeline) = result else {
        panic!("pipeline returns modified data");
    };
    assert_eq!(pipeline, data);
    assert_record(&data, "guard-tools", "success");
}

#[tokio::test]
async fn pipeline_pre_call_records_semantic_failure() {
    let classes = semantic_classes(SEMANTIC).await;
    let key = BTreeMap::new();
    let mut data: BTreeMap<String, GuardrailValue> =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"hit"}]}"#).unwrap();
    let failure = classes
        .pre_call(OwnPreCall {
            guardrail_name: "guard-routing",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            call_type: "acompletion",
        })
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
    let record = assert_record(&data, "guard-routing", "guardrail_intervened");
    let response = record_text(&record, "guardrail_response");
    assert!(response.contains("alerts"));
}

#[tokio::test]
async fn pipeline_post_call_records_tool_permission_success() {
    let mut settings = ports();
    let spans = Arc::new(Spans::default());
    settings.sink = Arc::<Spans>::clone(&spans);
    let (held, store) = runtime(settings);
    install(&held, "one", PERMISSION).await;
    let classes = GuardrailClasses::new(held, store);
    let key = BTreeMap::new();
    let mut data = BTreeMap::new();
    let body: GuardrailValue =
        serde_json::from_str(r#"{"choices":[{"message":{"content":"hello"}}]}"#).unwrap();
    let mut response = Some(body.clone());
    let answered = classes
        .post_call_success(OwnPostCall {
            guardrail_name: "guard-one",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            response: &mut response,
        })
        .await
        .unwrap();
    assert_eq!(answered, Some(body));
    assert_record(&data, "guard-one", "success");
    assert_eq!(*spans.0.lock().unwrap(), [GuardrailStatus::Success]);
}

#[tokio::test]
async fn pipeline_post_call_records_tool_permission_failure() {
    let mut settings = ports();
    let spans = Arc::new(Spans::default());
    settings.sink = Arc::<Spans>::clone(&spans);
    let (held, store) = runtime(settings);
    install(&held, "one", PERMISSION).await;
    let classes = GuardrailClasses::new(held, store);
    let key = BTreeMap::new();
    let mut data = BTreeMap::new();
    let denied = denied_response();
    let mut response = Some(denied);
    let failure = classes
        .post_call_success(OwnPostCall {
            guardrail_name: "guard-one",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            response: &mut response,
        })
        .await
        .unwrap_err();
    assert_tool_blocked(&failure);
    assert_record(&data, "guard-one", "guardrail_intervened");
    assert_eq!(
        *spans.0.lock().unwrap(),
        [GuardrailStatus::GuardrailIntervened]
    );
}

#[tokio::test]
async fn pipeline_post_call_records_semantic_failure() {
    let classes = semantic_classes(SEMANTIC).await;
    let key = BTreeMap::new();
    let mut data = BTreeMap::new();
    let hit: GuardrailValue =
        serde_json::from_str(r#"{"choices":[{"message":{"content":"hit"}}]}"#).unwrap();
    let mut response = Some(hit);
    let failure = classes
        .post_call_success(OwnPostCall {
            guardrail_name: "guard-routing",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            response: &mut response,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
    let record = assert_record(&data, "guard-routing", "guardrail_intervened");
    let text = record_text(&record, "guardrail_response");
    assert!(text.contains("alerts"));
}

#[tokio::test]
async fn pipeline_duplicate_name_skips_failed_build() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install_named(&held, "first", "shared", SEMANTIC).await;
    install_named(&held, "second", "shared", PERMISSION).await;
    let classes = GuardrailClasses::new(held, store);
    let registered = classes.pipeline().await;
    assert!(registered.find("shared").is_some());
    assert!(classes.by_name("shared").await.is_some());
    let key = BTreeMap::new();
    let mut data = denied_request();
    let failure = classes
        .pre_call(OwnPreCall {
            guardrail_name: "shared",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            call_type: "acompletion",
        })
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
}

#[tokio::test]
async fn pipeline_duplicate_name_post_call() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install_named(&held, "first", "shared", SEMANTIC).await;
    install_named(&held, "second", "shared", PERMISSION).await;
    let classes = GuardrailClasses::new(held, store);
    let key = BTreeMap::new();
    let mut data = BTreeMap::new();
    let mut response = Some(denied_response());
    let refused = classes
        .post_call_success(OwnPostCall {
            guardrail_name: "shared",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            response: &mut response,
        })
        .await
        .unwrap_err();
    assert_tool_blocked(&refused);
}

#[tokio::test]
async fn pipeline_own_hooks_unavailable() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "routing", SEMANTIC).await;
    let classes = GuardrailClasses::new(held, store);
    let key = BTreeMap::new();
    let mut data = BTreeMap::new();
    let pre = classes
        .pre_call(OwnPreCall {
            guardrail_name: "guard-routing",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            call_type: "acompletion",
        })
        .await
        .unwrap_err();
    assert!(matches!(pre, GuardrailFailure::Other(message) if message.contains("guard-routing")));
    let mut response: Option<GuardrailValue> = None;
    let post = classes
        .post_call_success(OwnPostCall {
            guardrail_name: "guard-routing",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            response: &mut response,
        })
        .await
        .unwrap_err();
    assert!(matches!(post, GuardrailFailure::Other(message) if message.contains("guard-routing")));
    let unknown = classes
        .pre_call(OwnPreCall {
            guardrail_name: "missing",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            call_type: "acompletion",
        })
        .await
        .unwrap_err();
    assert!(matches!(unknown, GuardrailFailure::Other(message) if message.contains("missing")));
}

#[tokio::test]
async fn pipeline_own_hooks_deleted() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "policy", POLICY).await;
    let classes = GuardrailClasses::new(Arc::clone(&held), store);
    let _built = classes.live("policy").await.unwrap();
    held.handler()
        .write()
        .await
        .delete_in_memory_guardrail("policy");
    let key = BTreeMap::new();
    let mut data = BTreeMap::new();
    let pre = classes
        .pre_call(OwnPreCall {
            guardrail_name: "guard-policy",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            call_type: "acompletion",
        })
        .await
        .unwrap_err();
    assert!(matches!(pre, GuardrailFailure::Other(message) if message.contains("guard-policy")));
    let mut response: Option<GuardrailValue> = None;
    let post = classes
        .post_call_success(OwnPostCall {
            guardrail_name: "guard-policy",
            callback: None,
            data: &mut data,
            user_api_key_dict: &key,
            response: &mut response,
        })
        .await
        .unwrap_err();
    assert!(matches!(post, GuardrailFailure::Other(message) if message.contains("guard-policy")));
}

#[tokio::test]
async fn pipeline_registered() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "tools", PERMISSION).await;
    install(&held, "policy", POLICY).await;
    let classes = GuardrailClasses::new(held, store);
    let registered = classes.pipeline().await;
    assert!(registered.find("missing").is_none());
    let tools = registered.find("guard-tools").unwrap();
    assert_eq!(tools.guardrail_name(), Some("guard-tools"));
    assert_eq!(
        tools.guardrail_base().settings.guardrail_name.as_deref(),
        Some("guard-tools")
    );
    assert!(!tools.hook_surface().apply.own_apply_guardrail);
    assert!(tools.hook_surface().post_call.own_success_hook);
    assert!(tools.hook_surface().post_call.own_streaming_iterator_hook);
    assert!(tools.scan_raw_request());
    let policy = registered.find("guard-policy").unwrap();
    assert!(policy.hook_surface().apply.own_apply_guardrail);
    assert!(!policy.hook_surface().post_call.own_success_hook);
    assert!(!policy.scan_raw_request());
    assert!(!policy.messages_cover_full_request());
    assert!(!policy.records_own_information());
    let mut data = serde_json::from_str(r#"{"user_api_key_request_route":"/v1/responses","tools":[{"type":"custom","name":"delete"}]}"#).unwrap();
    let refusal = policy
        .apply_guardrail(
            GuardrailApiInputs::default(),
            &mut data,
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap_err();
    assert!(refusal.to_string().contains("delete"));
}
