#![cfg(test)]

mod moderation;

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::Settings;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink, GuardrailStatus, GuardrailTracingDetail,
};
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::super::callback::LiveCallback;
use super::super::classes::GuardrailClasses;
use super::super::live::LiveGuardrail;
use super::super::stream::{PresidioStream, StreamCall, VendorStream};
use super::super::tests::test_ports::{clock, ports, stream_parts};
use super::super::tests::{NoAssembly, PERMISSION, install, row, runtime};
use super::contract_hook::ContractHook;
use super::{HookFuture, SharedEnvironment, VendorHook};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback as _, GuardrailEvent, HeaderHooks, HookOverrides, PostCallHooks,
    PreCallReturn, ProxyCallback as _, RequestHooks, StreamingHooks,
};
use crate::guardrails::pipeline_executor::hooks::{
    OwnGuardrailHooks as _, OwnPostCall, OwnPreCall, PipelineGuardrail,
};

type Calls = Arc<Mutex<Vec<(&'static str, Option<String>)>>>;

#[derive(Deserialize)]
struct Caller {
    user_id: Option<String>,
}

fn caller_id<K>(key: &K) -> Option<String>
where
    K: Serialize,
{
    let text = serde_json::to_string(key).unwrap();
    serde_json::from_str::<Caller>(&text).unwrap().user_id
}

fn identified_caller() -> UserAPIKeyAuth {
    let fields = BTreeMap::from([(
        "user_id".to_owned(),
        JsonData::String("caller-7".to_owned()),
    )]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn recorded_overrides() -> HookOverrides {
    let mut hooks = HookOverrides::default();
    hooks.request.moderation = true;
    hooks.streaming.chunk = true;
    hooks
}

struct Recorder {
    calls: Calls,
}

impl Recorder {
    fn note(&self, hook: &'static str, caller: Option<String>) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((hook, caller));
    }
}

impl VendorHook for Recorder {
    fn class_name(&self) -> &'static str {
        "RecordingGuardrail"
    }

    fn overrides(&self) -> HookOverrides {
        recorded_overrides()
    }

    fn should_run_guardrail(
        &self,
        _base: &GuardrailBase,
        _data: &Object,
        event: GuardrailEventHooks,
    ) -> Result<bool, GuardrailSelectionError> {
        self.note("should_run_guardrail", None);
        Ok(event == GuardrailEventHooks::PostCall)
    }

    fn messages_cover_full_request(&self) -> bool {
        true
    }

    fn pre_call<'call>(
        &'call self,
        key: &'call UserAPIKeyAuth,
        data: &'call mut Object,
        call_type: &'call str,
    ) -> HookFuture<'call, PreCallOutcome> {
        self.note("pre_call", caller_id(key));
        data.insert(
            "call_type".to_owned(),
            GuardrailValue::Text(call_type.to_owned()),
        );
        Box::pin(async { Ok(PreCallOutcome::Text("vendor".to_owned())) })
    }

    fn post_call_success<'call>(
        &'call self,
        key: Option<&'call UserAPIKeyAuth>,
        _data: &'call mut Object,
        response: &'call mut GuardrailValue,
    ) -> HookFuture<'call, Option<GuardrailValue>> {
        self.note("post_call_success", key.and_then(caller_id));
        let replaced = GuardrailValue::Array(vec![response.clone()]);
        Box::pin(async move { Ok(Some(replaced)) })
    }

    fn streaming_chunk<'call>(
        &'call self,
        key: &'call UserAPIKeyAuth,
        response: &'call str,
    ) -> HookFuture<'call, Option<String>> {
        self.note("streaming_chunk", caller_id(key));
        let answer = if response == "fail" {
            Err(GuardrailFailure::Http {
                status: 400,
                detail: "chunk blocked".to_owned(),
            })
        } else {
            Ok(Some(format!("{response}!")))
        };
        Box::pin(async move { answer })
    }

    fn streaming_iterator<'call>(
        &'call self,
        stream: VendorStream<'call>,
    ) -> HookFuture<'call, Option<VendorStream<'call>>> {
        self.note("streaming_iterator", caller_id(stream.key));
        Box::pin(async { Ok(None) })
    }

    fn apply_guardrail<'call>(
        &'call self,
        mut inputs: GuardrailApiInputs,
        _data: &'call mut Object,
        _input_type: GuardrailInputType,
        _log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        self.note("apply_guardrail", None);
        inputs.texts = Some(vec!["masked".to_owned()]);
        Box::pin(async move { Ok(inputs) })
    }
}

fn recorder() -> (Calls, Box<dyn VendorHook>) {
    let calls = Calls::default();
    let hook = Recorder {
        calls: Arc::clone(&calls),
    };
    (calls, Box::new(hook))
}

fn recorded(calls: &Calls) -> Vec<(&'static str, Option<String>)> {
    calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

struct Defaults;

impl VendorHook for Defaults {
    fn class_name(&self) -> &'static str {
        "DefaultGuardrail"
    }

    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }
}

fn vendor_callback(hook: Box<dyn VendorHook>) -> LiveCallback {
    LiveCallback {
        live: Arc::new(LiveGuardrail::Vendor(hook)),
        base: Arc::new(GuardrailBase::new(GuardrailSettings::default(), false).unwrap()),
        token: PreCallToken("seam".to_owned()),
        scoping: CallbackScoping::default(),
        stream_parts: stream_parts(),
        clock: clock(),
    }
}

fn pre_call_only_base() -> GuardrailBase {
    let settings = GuardrailSettings {
        guardrail_name: None,
        supported_event_hooks: None,
        event_hook: Some(LitellmParamsMode::One("pre_call".to_owned())),
        default_on: true,
        mask_request_content: false,
        mask_response_content: false,
        violation_message_template: None,
        end_session_after_n_fails: None,
        on_violation: None,
        realtime_violation_message: None,
        on_sensitive_data: None,
        sensitive_data_route_to_model: None,
        sticky_session_routing: true,
        run_in_parallel: false,
        scan_raw_request: false,
        only_scan_new_messages: false,
        timeout: None,
        switches: GuardrailSwitches::default(),
    };
    GuardrailBase::new(settings, false).unwrap()
}

fn texts(text: &str) -> GuardrailApiInputs {
    GuardrailApiInputs {
        texts: Some(vec![text.to_owned()]),
        images: None,
        tools: None,
        tool_calls: None,
        structured_messages: None,
        model: None,
        stream_holdback_chars: None,
    }
}

#[tokio::test]
async fn seam_live_pre_call_forwards_the_caller() {
    let (calls, hook) = recorder();
    let live = LiveGuardrail::Vendor(hook);
    let mut data = BTreeMap::new();
    let outcome = live
        .pre_call(&identified_caller(), &mut data, "acompletion")
        .await
        .unwrap();
    assert_eq!(outcome, PreCallOutcome::Text("vendor".to_owned()));
    assert_eq!(
        data.get("call_type"),
        Some(&GuardrailValue::Text("acompletion".to_owned()))
    );
    assert_eq!(
        recorded(&calls),
        vec![("pre_call", Some("caller-7".to_owned()))]
    );
}

#[tokio::test]
async fn seam_live_post_call_success_forwards_the_caller() {
    let (calls, hook) = recorder();
    let live = LiveGuardrail::Vendor(hook);
    let mut data = BTreeMap::new();
    let key = identified_caller();
    let missing = live.post_call_success(Some(&key), &mut data, None).await;
    assert_eq!(missing.unwrap(), None);
    assert!(recorded(&calls).is_empty());
    let mut body = GuardrailValue::Text("answer".to_owned());
    let replaced = live
        .post_call_success(Some(&key), &mut data, Some(&mut body))
        .await
        .unwrap();
    assert_eq!(replaced, Some(GuardrailValue::Array(vec![body])));
    assert_eq!(
        recorded(&calls),
        vec![("post_call_success", Some("caller-7".to_owned()))]
    );
}

#[tokio::test]
async fn seam_live_streaming_chunk_forwards_the_caller() {
    let (calls, hook) = recorder();
    let live = LiveGuardrail::Vendor(hook);
    let chunk = live.streaming_chunk(&identified_caller(), "part").await;
    assert_eq!(chunk.unwrap(), Some("part!".to_owned()));
    assert_eq!(
        recorded(&calls),
        vec![("streaming_chunk", Some("caller-7".to_owned()))]
    );
}

#[tokio::test]
async fn seam_live_streaming_iterator_forwards_the_vendor_stream() {
    let (calls, hook) = recorder();
    let live = LiveGuardrail::Vendor(hook);
    let key = UserApiKey::from([(
        "user_id".to_owned(),
        GuardrailValue::Text("caller-7".to_owned()),
    )]);
    let mut data = BTreeMap::new();
    let (_writer, input) = mpsc::channel(1);
    let (output, _reader) = mpsc::channel(1);
    let stream: StreamCall<'_, NoAssembly> = StreamCall::Vendor(VendorStream {
        key: &key,
        data: &mut data,
        input,
        output,
    });
    assert!(live.streaming_iterator(stream).await.unwrap().is_none());
    assert_eq!(
        recorded(&calls),
        vec![("streaming_iterator", Some("caller-7".to_owned()))]
    );
}

#[tokio::test]
async fn seam_live_streaming_iterator_rejects_mismatched_streams() {
    let (_calls, hook) = recorder();
    let live = LiveGuardrail::Vendor(hook);
    let (_writer, input) = mpsc::channel(1);
    let (output, _reader) = mpsc::channel(1);
    let mut fields = BTreeMap::new();
    let presidio = StreamCall::Presidio(PresidioStream {
        data: &mut fields,
        assembly: &NoAssembly,
        input,
        output,
    });
    let Err(error) = live.streaming_iterator(presidio).await else {
        panic!("the vendor accepted a Presidio stream");
    };
    assert_eq!(error.to_string(), "incompatible guardrail stream");
    let (held, store) = runtime(ports());
    install(&held, "tools", PERMISSION).await;
    let tools = GuardrailClasses::new(held, store)
        .live("tools")
        .await
        .unwrap();
    let key = UserApiKey::new();
    let mut data = BTreeMap::new();
    let (_vendor_writer, vendor_input) = mpsc::channel(1);
    let (vendor_output, _vendor_reader) = mpsc::channel(1);
    let vendor: StreamCall<'_, NoAssembly> = StreamCall::Vendor(VendorStream {
        key: &key,
        data: &mut data,
        input: vendor_input,
        output: vendor_output,
    });
    let Err(mismatch) = tools.streaming_iterator(vendor).await else {
        panic!("the tool permission class accepted a vendor stream");
    };
    assert_eq!(mismatch.to_string(), "incompatible guardrail stream");
}

#[rstest]
#[case::vendor_default(LiveGuardrail::Vendor(Box::new(Defaults)))]
#[case::class_without_iterator(LiveGuardrail::Compression)]
#[tokio::test]
async fn seam_streaming_iterator_hands_back_the_channels(#[case] live: LiveGuardrail) {
    let key = UserApiKey::new();
    let mut data = BTreeMap::new();
    let (writer, input) = mpsc::channel(1);
    let (output, mut reader) = mpsc::channel(1);
    let item = StreamItem::Json(GuardrailValue::Text("chunk".to_owned()));
    writer.send(item.clone()).await.unwrap();
    let stream: StreamCall<'_, NoAssembly> = StreamCall::Vendor(VendorStream {
        key: &key,
        data: &mut data,
        input,
        output,
    });
    let Some(StreamCall::Vendor(mut kept)) = live.streaming_iterator(stream).await.unwrap() else {
        panic!("expected the vendor stream back");
    };
    assert_eq!(kept.input.recv().await, Some(item));
    let done = StreamItem::Bytes(b"done".to_vec());
    kept.output.send(done.clone()).await.unwrap();
    assert_eq!(reader.recv().await, Some(done));
}

#[tokio::test]
async fn seam_live_apply_guardrail_forwards() {
    let (calls, hook) = recorder();
    let live = LiveGuardrail::Vendor(hook);
    let mut data = BTreeMap::new();
    let applied = live
        .apply_guardrail(texts("hello"), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(applied, texts("masked"));
    assert_eq!(recorded(&calls), vec![("apply_guardrail", None)]);
}

#[test]
fn seam_live_should_run_guardrail_forwards() {
    let (calls, hook) = recorder();
    let live = LiveGuardrail::Vendor(hook);
    let base = pre_call_only_base();
    let data = BTreeMap::new();
    let pre = live.should_run_guardrail(&base, &data, GuardrailEventHooks::PreCall);
    assert!(!pre.unwrap());
    let post = live.should_run_guardrail(&base, &data, GuardrailEventHooks::PostCall);
    assert!(post.unwrap());
    assert_eq!(recorded(&calls).len(), 2);
}

#[test]
fn seam_live_overrides_come_from_the_vendor() {
    let (_calls, hook) = recorder();
    let live = LiveGuardrail::Vendor(hook);
    assert_eq!(live.overrides(), recorded_overrides());
    assert!(live.messages_cover_full_request());
}

#[rstest]
#[case::vendor_default(LiveGuardrail::Vendor(Box::new(Defaults)))]
#[case::class_without_gate(LiveGuardrail::Compression)]
fn seam_should_run_guardrail_defaults_to_the_base_gate(#[case] live: LiveGuardrail) {
    let base = pre_call_only_base();
    let data = BTreeMap::new();
    let pre = live.should_run_guardrail(&base, &data, GuardrailEventHooks::PreCall);
    assert!(pre.unwrap());
    let post = live.should_run_guardrail(&base, &data, GuardrailEventHooks::PostCall);
    assert!(!post.unwrap());
}

#[tokio::test]
async fn seam_defaults_answer_like_custom_guardrail() {
    let live = LiveGuardrail::Vendor(Box::new(Defaults));
    let key = identified_caller();
    let mut data = BTreeMap::new();
    let pre = live.pre_call(&key, &mut data, "acompletion").await;
    assert_eq!(pre.unwrap(), PreCallOutcome::Unchanged);
    live.moderation(Some(&key), &mut data, "acompletion")
        .await
        .unwrap();
    let mut body = GuardrailValue::Text("answer".to_owned());
    let post = live.post_call_success(Some(&key), &mut data, Some(&mut body));
    assert_eq!(post.await.unwrap(), None);
    assert_eq!(live.streaming_chunk(&key, "part").await.unwrap(), None);
    let applied = live
        .apply_guardrail(texts("hello"), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(applied, texts("hello"));
    assert!(data.is_empty());
    assert!(!live.messages_cover_full_request());
    assert_eq!(live.overrides(), HookOverrides::default());
}

#[test]
fn seam_callback_reports_the_vendor_class_and_overrides() {
    let (_calls, hook) = recorder();
    let callback = vendor_callback(hook);
    assert_eq!(callback.class_name(), "RecordingGuardrail");
    assert_eq!(callback.overrides(), recorded_overrides());
}

#[tokio::test]
async fn seam_callback_pre_call_passes_the_caller() {
    let (calls, hook) = recorder();
    let callback = vendor_callback(hook);
    let mut data = JsonMap::new();
    let outcome = callback
        .pre_call(
            &identified_caller(),
            &mut data,
            HookCallType::Known(CallType::Acompletion),
        )
        .await
        .unwrap();
    assert_eq!(outcome, PreCallReturn::Text("vendor".to_owned()));
    assert_eq!(
        data.get("call_type"),
        Some(&JsonValue::String("acompletion".to_owned()))
    );
    assert_eq!(
        recorded(&calls),
        vec![("pre_call", Some("caller-7".to_owned()))]
    );
}

#[tokio::test]
async fn unmapped_callback_pre_call_hands_the_live_guardrail_the_route_type_name() {
    let (calls, hook) = recorder();
    let callback = vendor_callback(hook);
    let mut data = JsonMap::new();
    let outcome = callback
        .pre_call(
            &identified_caller(),
            &mut data,
            HookCallType::Unlisted("aget_responses"),
        )
        .await
        .unwrap();
    assert_eq!(outcome, PreCallReturn::Text("vendor".to_owned()));
    assert_eq!(
        data.get("call_type"),
        Some(&JsonValue::String("aget_responses".to_owned()))
    );
    assert_eq!(
        recorded(&calls),
        vec![("pre_call", Some("caller-7".to_owned()))]
    );
}

#[tokio::test]
async fn seam_callback_post_call_success_passes_the_caller() {
    let (calls, hook) = recorder();
    let callback = vendor_callback(hook);
    let mut data = JsonMap::new();
    let key = identified_caller();
    let answer = JsonValue::String("answer".to_owned());
    let replaced = callback
        .post_call_success(&mut data, Some(&key), answer.clone())
        .await
        .unwrap();
    assert_eq!(replaced, Some(JsonValue::Array(vec![answer])));
    assert_eq!(
        recorded(&calls),
        vec![("post_call_success", Some("caller-7".to_owned()))]
    );
}

#[tokio::test]
async fn seam_callback_streaming_chunk_returns_the_vendor_text() {
    let (calls, hook) = recorder();
    let callback = vendor_callback(hook);
    let key = identified_caller();
    let chunk = callback.streaming_chunk(&key, "part").await.unwrap();
    assert_eq!(chunk, Some(JsonValue::String("part!".to_owned())));
    let error = callback.streaming_chunk(&key, "fail").await.unwrap_err();
    assert_eq!(
        error,
        ProxyHookError::Http {
            status: 400,
            detail: "chunk blocked".to_owned(),
        }
    );
    assert_eq!(
        recorded(&calls),
        vec![
            ("streaming_chunk", Some("caller-7".to_owned())),
            ("streaming_chunk", Some("caller-7".to_owned())),
        ]
    );
}

#[test]
fn seam_callback_should_run_guardrail_routes_through_the_vendor() {
    let (calls, hook) = recorder();
    let callback = vendor_callback(hook);
    let data = JsonMap::new();
    let pre = callback.should_run_guardrail(&data, GuardrailEvent::PreCall);
    assert!(!pre.unwrap());
    let post = callback.should_run_guardrail(&data, GuardrailEvent::PostCall);
    assert!(post.unwrap());
    assert_eq!(recorded(&calls).len(), 2);
}

fn pipeline_caller() -> UserApiKey {
    UserApiKey::from([
        (
            "user_id".to_owned(),
            GuardrailValue::Text("caller-7".to_owned()),
        ),
        (
            "hash".to_owned(),
            GuardrailValue::Text("token-id".to_owned()),
        ),
    ])
}

#[tokio::test]
async fn seam_pipeline_pre_call_hands_the_caller_to_the_vendor() {
    let (held, store) = runtime(ports());
    let classes = GuardrailClasses::new(held, store);
    let (calls, hook) = recorder();
    let callback = vendor_callback(hook);
    let handle: &dyn PipelineGuardrail = &callback;
    let key = pipeline_caller();
    let mut data = BTreeMap::new();
    let pre = classes
        .pre_call(OwnPreCall {
            guardrail_name: "seam",
            callback: Some(handle),
            data: &mut data,
            user_api_key_dict: &key,
            call_type: "acompletion",
        })
        .await;
    assert_eq!(pre.unwrap(), PreCallOutcome::Text("vendor".to_owned()));
    assert_eq!(
        recorded(&calls),
        vec![("pre_call", Some("caller-7".to_owned()))]
    );
}

#[tokio::test]
async fn seam_pipeline_post_call_success_hands_the_caller_to_the_vendor() {
    let (held, store) = runtime(ports());
    let classes = GuardrailClasses::new(held, store);
    let (calls, hook) = recorder();
    let callback = vendor_callback(hook);
    let handle: &dyn PipelineGuardrail = &callback;
    let key = pipeline_caller();
    let mut data = BTreeMap::new();
    let answer = GuardrailValue::Text("answer".to_owned());
    let mut response = Some(answer.clone());
    let post = classes
        .post_call_success(OwnPostCall {
            guardrail_name: "seam",
            callback: Some(handle),
            data: &mut data,
            user_api_key_dict: &key,
            response: &mut response,
        })
        .await;
    assert_eq!(post.unwrap(), Some(GuardrailValue::Array(vec![answer])));
    assert_eq!(
        recorded(&calls),
        vec![("post_call_success", Some("caller-7".to_owned()))]
    );
}

struct Checked;

impl GuardrailContract for Checked {
    fn apply_guardrail(
        &self,
        mut inputs: GuardrailApiInputs,
        _request_data: &mut Object,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        inputs.model = Some("checked".to_owned());
        ready(Ok(inputs))
    }

    fn messages_cover_full_request(&self) -> bool {
        true
    }
}

struct Plain;

impl GuardrailContract for Plain {}

#[tokio::test]
async fn seam_contract_hook_forwards_apply_guardrail() {
    let overrides = HookOverrides {
        apply_guardrail: true,
        filter_listed_models: false,
        request: RequestHooks::default(),
        post_call: PostCallHooks::default(),
        headers: HeaderHooks::default(),
        streaming: StreamingHooks::default(),
    };
    let hook = ContractHook {
        guard: Checked,
        class_name: "QohashGuardrail",
        overrides,
    };
    assert_eq!(hook.class_name(), "QohashGuardrail");
    assert_eq!(hook.overrides(), overrides);
    let mut data = BTreeMap::new();
    let applied = hook
        .apply_guardrail(texts("hello"), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(applied.model.as_deref(), Some("checked"));
    assert_eq!(applied.texts, texts("hello").texts);
    let live = LiveGuardrail::Vendor(Box::new(hook));
    assert!(live.messages_cover_full_request());
    let plain = ContractHook {
        guard: Plain,
        class_name: "PlainGuardrail",
        overrides: HookOverrides::default(),
    };
    assert!(!plain.messages_cover_full_request());
}

struct Home;

impl EnvironmentLookup for Home {
    fn lookup(&self, name: &str) -> Option<String> {
        match name {
            "SEAM_NAME" => Some("seam".to_owned()),
            _ => None,
        }
    }

    fn system_home(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/srv/seam"))
    }
}

#[test]
fn seam_shared_environment_forwards_lookup() {
    let shared = SharedEnvironment(Arc::new(Home));
    assert_eq!(shared.lookup("SEAM_NAME"), Some("seam".to_owned()));
    assert_eq!(shared.lookup("MISSING"), None);
    assert_eq!(shared.system_home(), Some(PathBuf::from("/srv/seam")));
}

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

#[test]
fn seam_arc_span_sink_forwards_emit() {
    let spans = Arc::new(Spans::default());
    let sink: Box<dyn GuardrailSpanSink + Send + Sync> = Box::new(Arc::clone(&spans));
    let record = GuardrailInvocationRecord {
        guardrail_name: Some("seam".to_owned()),
        guardrail_provider: None,
        guardrail_mode: None,
        guardrail_response: GuardrailValue::Null,
        guardrail_status: GuardrailStatus::GuardrailIntervened,
        start_time: None,
        end_time: None,
        duration: None,
        masked_entity_count: None,
        tracing_detail: GuardrailTracingDetail::default(),
    };
    sink.emit(&record).unwrap();
    assert_eq!(
        *spans.0.lock().unwrap(),
        vec![GuardrailStatus::GuardrailIntervened]
    );
}

#[tokio::test]
async fn seam_mcp_security_stops_startup() {
    let (held, store) = runtime(ports());
    let config = Settings {
        guardrails: vec![row(
            "custom",
            r#"{"guardrail":"mcp_security","mode":"pre_call"}"#,
        )],
        rejected: Vec::new(),
    };
    let failure = start_from_config(&held, &config).await.unwrap_err();
    assert!(
        GuardrailClasses::new(held, store)
            .live("custom")
            .await
            .is_none()
    );
    let message = failure.to_string();
    assert!(message.contains("guard-custom"));
    assert!(message.contains("guardrail mcp_security has no runtime"));
}

#[tokio::test]
async fn seam_pipeline_hooks_refuse_a_caller_that_builds_no_key() {
    let (held, store) = runtime(ports());
    let classes = GuardrailClasses::new(held, store);
    let (calls, hook) = recorder();
    let callback = vendor_callback(hook);
    let handle: &dyn PipelineGuardrail = &callback;
    let key = UserApiKey::from([("api_key".to_owned(), GuardrailValue::SignedInteger(5))]);
    let refused = GuardrailFailure::Http {
        status: 500,
        detail: "api_key must be a string to compute its safe provenance hash".to_owned(),
    };
    let mut data = BTreeMap::new();
    let pre = classes
        .pre_call(OwnPreCall {
            guardrail_name: "seam",
            callback: Some(handle),
            data: &mut data,
            user_api_key_dict: &key,
            call_type: "acompletion",
        })
        .await;
    assert_eq!(pre.err(), Some(refused.clone()));
    let mut response = Some(GuardrailValue::Text("answer".to_owned()));
    let post = classes
        .post_call_success(OwnPostCall {
            guardrail_name: "seam",
            callback: Some(handle),
            data: &mut data,
            user_api_key_dict: &key,
            response: &mut response,
        })
        .await;
    assert_eq!(post.err(), Some(refused));
    assert!(recorded(&calls).is_empty());
}

#[tokio::test]
async fn seam_streaming_chunk_of_a_class_without_the_hook_is_none() {
    let chunk = LiveGuardrail::Compression
        .streaming_chunk(&identified_caller(), "part")
        .await;
    assert_eq!(chunk.unwrap(), None);
}
