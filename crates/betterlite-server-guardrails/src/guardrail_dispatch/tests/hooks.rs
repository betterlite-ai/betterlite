use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::presidio_streams::StreamEvent;
use betterlite_guardrails::tool_permission_responses::buffer_overflow::StreamBufferLimits;
use betterlite_guardrails::tool_permission_responses::stream_services::StreamServices;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::cost::{
    CostError, CostInput, StreamCostCalculator,
};
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::Message;
use rust_decimal::Decimal;
use serde_json::value::RawValue;
use tokio::sync::mpsc;

use super::super::classes::GuardrailClasses;
use super::super::live::LiveGuardrail;
use super::super::stream::{PresidioStream, StreamCall, ToolStream};
use super::{
    Embeddings, NoAssembly, NoRows, PERMISSION, POLICY, VendorSecrets, compression_live, install,
    ports, runtime,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailEvent, HeaderHooks, HookOverrides, PostCallHooks, PreCallReturn, ProxyCallback as _,
    ProxyCallbackSource as _, RequestHooks, StreamingHooks,
};

const SEMANTIC: &str = concat!(
    r#"{"guardrail":"semantic_guard","mode":"pre_call","embedding_model":"guard-model","#,
    r#""custom_routes":[{"route_name":"alerts","utterances":["example"]}]}"#
);

const XEC: &str = r#"{"guardrail":"xecguard","mode":"pre_call","api_key":"explicit-key"}"#;
const VIGIL: &str = r#"{"guardrail":"vigil_guard","mode":"pre_call"}"#;
const TYPESAFE: &str = r#"{"guardrail":"typesafe","mode":"pre_call"}"#;

const PRESIDIO_HOOKS: HookOverrides = HookOverrides {
    apply_guardrail: true,
    filter_listed_models: false,
    request: RequestHooks {
        pre_call: true,
        moderation: false,
    },
    post_call: PostCallHooks {
        success: true,
        failure: false,
    },
    headers: HeaderHooks {
        response_headers: false,
        accepts_call_info: false,
    },
    streaming: StreamingHooks {
        chunk: false,
        iterator: true,
    },
};

const PERMISSION_HOOKS: HookOverrides = HookOverrides {
    apply_guardrail: false,
    filter_listed_models: false,
    request: RequestHooks {
        pre_call: true,
        moderation: false,
    },
    post_call: PostCallHooks {
        success: true,
        failure: false,
    },
    headers: HeaderHooks {
        response_headers: false,
        accepts_call_info: false,
    },
    streaming: StreamingHooks {
        chunk: false,
        iterator: true,
    },
};

const SEMANTIC_HOOKS: HookOverrides = HookOverrides {
    apply_guardrail: false,
    filter_listed_models: false,
    request: RequestHooks {
        pre_call: true,
        moderation: false,
    },
    post_call: PostCallHooks {
        success: true,
        failure: false,
    },
    headers: HeaderHooks {
        response_headers: false,
        accepts_call_info: false,
    },
    streaming: StreamingHooks {
        chunk: false,
        iterator: false,
    },
};

const APPLY_HOOKS: HookOverrides = HookOverrides {
    apply_guardrail: true,
    filter_listed_models: false,
    request: RequestHooks {
        pre_call: false,
        moderation: false,
    },
    post_call: PostCallHooks {
        success: false,
        failure: false,
    },
    headers: HeaderHooks {
        response_headers: false,
        accepts_call_info: false,
    },
    streaming: StreamingHooks {
        chunk: false,
        iterator: false,
    },
};

struct NoCosts;

impl StreamCostCalculator for NoCosts {
    fn completion_cost(
        &self,
        _input: &CostInput<'_>,
        _provider: Option<&str>,
    ) -> Result<Option<Decimal>, CostError> {
        Ok(None)
    }

    fn prompt_completion_cost(
        &self,
        _model: &str,
        _usage: &Usage,
    ) -> Result<(Decimal, Decimal), CostError> {
        Ok((Decimal::ZERO, Decimal::ZERO))
    }
}

struct NoCounter;

#[async_trait]
impl UsageTokenCounter for NoCounter {
    async fn count_response_text(&self, _model: &str, _text: &str) -> Result<i64, CountError> {
        Ok(0)
    }

    async fn count_text(&self, _text: &str) -> Result<i64, CountError> {
        Ok(0)
    }

    async fn count_messages(
        &self,
        _model: &str,
        _messages: Option<&[Message]>,
    ) -> Result<i64, CountError> {
        Ok(0)
    }
}

static NO_COSTS: NoCosts = NoCosts;
static NO_COUNTER: NoCounter = NoCounter;
static IDS: UuidV4 = UuidV4;

fn stream_services() -> StreamServices<'static> {
    StreamServices {
        costs: &NO_COSTS,
        counter: &NO_COUNTER,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
        ids: &IDS,
        now: 0,
    }
}

const fn stream_limits() -> StreamBufferLimits {
    StreamBufferLimits {
        max_chunks: 4,
        max_bytes: 1_000,
    }
}

async fn semantic_guard(params: &str) -> Arc<LiveGuardrail> {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "routing", params).await;
    let classes = Arc::new(GuardrailClasses::new(held, settings).unwrap());
    classes
        .embedder()
        .set(Arc::new(Embeddings::default()))
        .unwrap_or_else(|_error| panic!("fresh slot was occupied"));
    classes.live("routing").await.unwrap()
}

async fn xecguard_classes() -> (Arc<GuardrailClasses<NoRows>>, Arc<LiveGuardrail>) {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "xec", XEC).await;
    let classes = Arc::new(GuardrailClasses::new(held, settings).unwrap());
    let live = classes.live("xec").await.unwrap();
    (classes, live)
}

async fn vigil_classes() -> (Arc<GuardrailClasses<NoRows>>, Arc<LiveGuardrail>) {
    let mut settings = ports();
    settings.secrets = Arc::new(VendorSecrets);
    let held = runtime(&settings);
    install(&held, "vigil", VIGIL).await;
    let classes = Arc::new(GuardrailClasses::new(held, settings).unwrap());
    let live = classes.live("vigil").await.unwrap();
    (classes, live)
}

async fn typesafe_live() -> Arc<LiveGuardrail> {
    let mut settings = ports();
    settings.secrets = Arc::new(VendorSecrets);
    let held = runtime(&settings);
    install(&held, "compact", TYPESAFE).await;
    let classes = Arc::new(GuardrailClasses::new(held, settings).unwrap());
    classes.by_name("guard-compact").await.unwrap()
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
async fn classes_presidio_hooks() {
    let settings = ports();
    let held = runtime(&settings);
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input","default_on":true}"#,
    )
    .await;
    let classes = GuardrailClasses::new(held, settings).unwrap();
    let live = classes.live("pii").await.unwrap();
    assert_eq!(live.overrides(), PRESIDIO_HOOKS);
    let mut data = BTreeMap::new();
    assert_eq!(
        live.pre_call(&mut data, "acompletion").await.unwrap(),
        PreCallOutcome::Unchanged
    );
    let expected = serde_json::from_str::<GuardrailValue>(r#"{"ok":true}"#).unwrap();
    let mut response = Some(expected.clone());
    let answered = live
        .post_call_success(&mut data, response.as_mut())
        .await
        .unwrap();
    assert_eq!(answered, Some(expected));
    let inputs = serde_json::from_str::<GuardrailApiInputs>(r#"{"model":"kept"}"#).unwrap();
    let applied = live
        .apply_guardrail(inputs, &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(applied.model.as_deref(), Some("kept"));
    assert_eq!(applied.texts, Some(Vec::new()));
}

#[tokio::test]
async fn classes_semantic_overrides() {
    let live = semantic_guard(SEMANTIC).await;
    assert_eq!(live.overrides(), SEMANTIC_HOOKS);
    let inputs = serde_json::from_str::<GuardrailApiInputs>(r#"{"texts":["kept"]}"#).unwrap();
    let mut data = BTreeMap::new();
    let applied = live
        .apply_guardrail(inputs.clone(), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(applied, inputs);
}

#[tokio::test]
async fn classes_semantic_pre_call() {
    let live = semantic_guard(SEMANTIC).await;
    let mut hit = serde_json::from_str::<BTreeMap<String, GuardrailValue>>(
        r#"{"messages":[{"role":"user","content":"hit"}]}"#,
    )
    .unwrap();
    let refused = live.pre_call(&mut hit, "acompletion").await.unwrap_err();
    assert!(matches!(
        refused,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
    assert!(refused.to_string().contains("alerts"));
    let mut clean = serde_json::from_str::<BTreeMap<String, GuardrailValue>>(
        r#"{"messages":[{"role":"user","content":"orthogonal"}]}"#,
    )
    .unwrap();
    assert_eq!(
        live.pre_call(&mut clean, "acompletion").await.unwrap(),
        PreCallOutcome::Unchanged
    );
}

#[tokio::test]
async fn classes_semantic_post_call_success() {
    let live = semantic_guard(SEMANTIC).await;
    let mut data = BTreeMap::new();
    assert_eq!(live.post_call_success(&mut data, None).await.unwrap(), None);
    let clean = serde_json::from_str::<GuardrailValue>(
        r#"{"choices":[{"message":{"content":"orthogonal"}}]}"#,
    )
    .unwrap();
    let mut response = Some(clean.clone());
    let answered = live
        .post_call_success(&mut data, response.as_mut())
        .await
        .unwrap();
    assert_eq!(answered, Some(clean));
    let hit =
        serde_json::from_str::<GuardrailValue>(r#"{"choices":[{"message":{"content":"hit"}}]}"#)
            .unwrap();
    let mut response = Some(hit);
    let refused = live
        .post_call_success(&mut data, response.as_mut())
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
}

#[tokio::test]
async fn classes_xecguard_hooks() {
    let (classes, live) = xecguard_classes().await;
    assert!(matches!(live.as_ref(), LiveGuardrail::Xecguard(_)));
    assert_eq!(
        classes.callbacks().callbacks().await[0].class_name(),
        "XecGuardGuardrail"
    );
    assert_eq!(live.overrides(), APPLY_HOOKS);
    let mut data = BTreeMap::new();
    assert_eq!(
        live.pre_call(&mut data, "acompletion").await.unwrap(),
        PreCallOutcome::Unchanged
    );
    assert_eq!(live.post_call_success(&mut data, None).await.unwrap(), None);
    let mut response: Option<GuardrailValue> =
        Some(serde_json::from_str(r#"{"ok":true}"#).unwrap());
    assert_eq!(
        live.post_call_success(&mut data, response.as_mut())
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn live_xecguard_defaults() {
    let (_classes, live) = xecguard_classes().await;
    let mut data = BTreeMap::new();
    live.moderation(&mut data, "acompletion").await.unwrap();
    let error = ProxyHookError::Other("original".to_owned());
    assert!(
        live.post_call_failure(&mut data, &error, None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        live.response_headers(&data, &GuardrailValue::Null)
            .await
            .unwrap()
            .is_empty()
    );
    let inputs = serde_json::from_str::<GuardrailApiInputs>(r#"{"model":"kept"}"#).unwrap();
    let applied = live
        .apply_guardrail(inputs.clone(), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(applied, inputs);
}

#[tokio::test]
async fn live_tool_permission_hooks() {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "tools", PERMISSION).await;
    let classes = GuardrailClasses::new(held, settings).unwrap();
    let live = classes.live("tools").await.unwrap();
    assert_eq!(live.overrides(), PERMISSION_HOOKS);
    let mut data = BTreeMap::new();
    assert_eq!(
        live.pre_call(&mut data, "acompletion").await.unwrap(),
        PreCallOutcome::Unchanged
    );
    assert_eq!(live.post_call_success(&mut data, None).await.unwrap(), None);
    let expected =
        serde_json::from_str::<GuardrailValue>(r#"{"choices":[{"message":{"content":"hello"}}]}"#)
            .unwrap();
    let mut response = Some(expected.clone());
    let answered = live
        .post_call_success(&mut data, response.as_mut())
        .await
        .unwrap();
    assert_eq!(answered, Some(expected));
    let inputs = serde_json::from_str::<GuardrailApiInputs>(r#"{"texts":["kept"]}"#).unwrap();
    let applied = live
        .apply_guardrail(inputs.clone(), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(applied, inputs);
}

#[tokio::test]
async fn live_policy_overrides_and_defaults() {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "policy", POLICY).await;
    let classes = GuardrailClasses::new(held, settings).unwrap();
    let live = classes.live("policy").await.unwrap();
    assert_eq!(live.overrides(), APPLY_HOOKS);
    let mut data = BTreeMap::new();
    assert_eq!(
        live.pre_call(&mut data, "acompletion").await.unwrap(),
        PreCallOutcome::Unchanged
    );
    assert_eq!(live.post_call_success(&mut data, None).await.unwrap(), None);
    let mut response: Option<GuardrailValue> =
        Some(serde_json::from_str(r#"{"ok":true}"#).unwrap());
    assert_eq!(
        live.post_call_success(&mut data, response.as_mut())
            .await
            .unwrap(),
        None
    );
    live.moderation(&mut data, "acompletion").await.unwrap();
    let error = ProxyHookError::Other("original".to_owned());
    assert!(
        live.post_call_failure(&mut data, &error, Some("trace"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        live.response_headers(&data, &GuardrailValue::Null)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn live_vigil_overrides_and_defaults() {
    let (classes, live) = vigil_classes().await;
    assert!(matches!(live.as_ref(), LiveGuardrail::VigilGuard(_)));
    assert_eq!(
        classes.callbacks().callbacks().await[0].class_name(),
        "VigilGuardGuardrail"
    );
    assert_eq!(live.overrides(), APPLY_HOOKS);
    let mut data = BTreeMap::new();
    assert_eq!(
        live.pre_call(&mut data, "acompletion").await.unwrap(),
        PreCallOutcome::Unchanged
    );
    assert_eq!(live.post_call_success(&mut data, None).await.unwrap(), None);
    let mut response: Option<GuardrailValue> =
        Some(serde_json::from_str(r#"{"ok":true}"#).unwrap());
    assert_eq!(
        live.post_call_success(&mut data, response.as_mut())
            .await
            .unwrap(),
        None
    );
    live.moderation(&mut data, "acompletion").await.unwrap();
}

#[tokio::test]
async fn live_vigil_defaults() {
    let (_classes, live) = vigil_classes().await;
    let mut data = BTreeMap::new();
    let error = ProxyHookError::Other("original".to_owned());
    assert!(
        live.post_call_failure(&mut data, &error, None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        live.response_headers(&data, &GuardrailValue::Null)
            .await
            .unwrap()
            .is_empty()
    );
    let inputs = serde_json::from_str::<GuardrailApiInputs>(r#"{"model":"kept"}"#).unwrap();
    let applied = live
        .apply_guardrail(inputs.clone(), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(applied, inputs);
}

#[tokio::test]
async fn classes_typesafe_overrides_and_defaults() {
    let live = typesafe_live().await;
    assert!(matches!(live.as_ref(), LiveGuardrail::Typesafe(_)));
    assert_eq!(live.overrides(), APPLY_HOOKS);
    let mut data = BTreeMap::new();
    assert_eq!(
        live.pre_call(&mut data, "acompletion").await.unwrap(),
        PreCallOutcome::Unchanged
    );
    assert_eq!(live.post_call_success(&mut data, None).await.unwrap(), None);
    let mut response: Option<GuardrailValue> =
        Some(serde_json::from_str(r#"{"ok":true}"#).unwrap());
    assert_eq!(
        live.post_call_success(&mut data, response.as_mut())
            .await
            .unwrap(),
        None
    );
    live.moderation(&mut data, "acompletion").await.unwrap();
    let error = ProxyHookError::Other("original".to_owned());
    assert!(
        live.post_call_failure(&mut data, &error, None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        live.response_headers(&data, &GuardrailValue::Null)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn callback_presidio_roundtrip() {
    let settings = ports();
    let held = runtime(&settings);
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input","default_on":true}"#,
    )
    .await;
    let classes = Arc::new(GuardrailClasses::new(held, settings).unwrap());
    let listed = classes.callbacks().callbacks().await;
    let callback = &listed[0];
    assert_eq!(callback.class_name(), "_OPTIONAL_PresidioPIIMasking");
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = JsonMap::new();
    let pre = callback
        .pre_call(&key, &mut data, CallType::Acompletion)
        .await
        .unwrap();
    assert_eq!(pre, PreCallReturn::Unchanged);
    let body = serde_json::from_str::<JsonValue>(r#"{"ok":true}"#).unwrap();
    let post = callback
        .post_call_success(&mut data, Some(&key), body.clone())
        .await
        .unwrap();
    assert_eq!(post, Some(body));
}

#[tokio::test]
async fn live_stream_default_channels() {
    let guard = compression_live(&ports()).await;
    let (writer, input) = mpsc::channel(1);
    let (output, mut reader) = mpsc::channel(1);
    let event = RawValue::from_string(r#"{"type":"response.completed"}"#.to_owned()).unwrap();
    writer.send(Ok(StreamEvent::Other(event))).await.unwrap();
    drop(writer);
    let mut fields = BTreeMap::new();
    let stream = StreamCall::Presidio(PresidioStream {
        data: &mut fields,
        assembly: &NoAssembly,
        input,
        output,
    });
    let returned = guard.streaming_iterator(stream).await.unwrap();
    let Some(StreamCall::Presidio(mut kept)) = returned else {
        panic!("expected untouched stream");
    };
    let Some(Ok(StreamEvent::Other(received))) = kept.input.recv().await else {
        panic!("expected original event");
    };
    assert_eq!(received.get(), r#"{"type":"response.completed"}"#);
    kept.output
        .send(StreamEvent::Other(
            RawValue::from_string(r#"{"ok":true}"#.to_owned()).unwrap(),
        ))
        .await
        .unwrap();
    let Some(Ok(StreamEvent::Other(sent))) = reader.recv().await else {
        panic!("expected output channel");
    };
    assert_eq!(sent.get(), r#"{"ok":true}"#);
}

#[tokio::test]
async fn live_tool_permission_stream_default_consumes() {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "tools", PERMISSION).await;
    let classes = GuardrailClasses::new(held, settings).unwrap();
    let guard = classes.live("tools").await.unwrap();
    let (writer, input) = mpsc::channel(1);
    drop(writer);
    let (output, mut reader) = mpsc::channel(1);
    let services = stream_services();
    let stream: StreamCall<'_, NoAssembly> = StreamCall::ToolPermission(ToolStream {
        limits: stream_limits(),
        services: &services,
        input,
        output,
    });
    assert!(guard.streaming_iterator(stream).await.unwrap().is_none());
    assert!(reader.recv().await.is_none());
}

#[tokio::test]
async fn live_stream_incompatible_tool_on_presidio() {
    let settings = ports();
    let held = runtime(&settings);
    install(&held, "tools", PERMISSION).await;
    let classes = GuardrailClasses::new(held, settings).unwrap();
    let guard = classes.live("tools").await.unwrap();
    let (writer, input) = mpsc::channel(1);
    drop(writer);
    let (output, _reader) = mpsc::channel(1);
    let mut fields = BTreeMap::new();
    let stream = StreamCall::Presidio(PresidioStream {
        data: &mut fields,
        assembly: &NoAssembly,
        input,
        output,
    });
    let Err(error) = guard.streaming_iterator(stream).await else {
        panic!("accepted mismatched stream");
    };
    assert_eq!(error.to_string(), "incompatible guardrail stream");
}

#[tokio::test]
async fn live_stream_incompatible_presidio_on_tool() {
    let settings = ports();
    let held = runtime(&settings);
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input"}"#,
    )
    .await;
    let classes = GuardrailClasses::new(held, settings).unwrap();
    let guard = classes.live("pii").await.unwrap();
    let (writer, input) = mpsc::channel(1);
    drop(writer);
    let (output, _reader) = mpsc::channel(1);
    let services = stream_services();
    let stream: StreamCall<'_, NoAssembly> = StreamCall::ToolPermission(ToolStream {
        limits: stream_limits(),
        services: &services,
        input,
        output,
    });
    let Err(error) = guard.streaming_iterator(stream).await else {
        panic!("accepted mismatched stream");
    };
    assert_eq!(error.to_string(), "incompatible guardrail stream");
}
