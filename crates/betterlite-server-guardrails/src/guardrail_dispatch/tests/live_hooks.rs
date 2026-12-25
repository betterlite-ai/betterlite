use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::io::Error as IoError;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::presidio_response::wire::ChatModelResponse;
use betterlite_guardrails::presidio_streams::StreamEvent;
use betterlite_guardrails::presidio_streams::assembly::StreamAssembly;
use betterlite_guardrails::tool_permission_responses::buffer_overflow::StreamBufferLimits;
use betterlite_guardrails::tool_permission_responses::stream_services::StreamServices;
use betterlite_guardrails::vigil_guard::analysis::{AnalyzeMode, AnalyzePayload, Source};
use betterlite_guardrails::vigil_guard::handler_protocol::{AsyncPostHandler, RequestTimeout};
use betterlite_guardrails::vigil_guard::transient::TransportError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::cost::{
    CostError, CostInput, StreamCostCalculator,
};
use betterlite_test_ports::full_listener::FullListener;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::Message;
use http::HeaderMap;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use serde_json::value::RawValue;
use tokio::sync::mpsc;

use super::super::classes::GuardrailClasses;
use super::super::live::LiveGuardrail;
use super::super::stream::{PresidioStream, StreamCall, ToolStream};
use super::{
    PERMISSION, POLICY, SEMANTIC, TestSecrets, caller, compression_live, install, ports, runtime,
    semantic_guard, vendor_classes,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};

const XEC: &str = r#"{"guardrail":"xecguard","mode":"pre_call","api_key":"explicit-key"}"#;
const VIGIL: &str = r#"{"guardrail":"vigil_guard","mode":"pre_call"}"#;
const TYPESAFE: &str = r#"{"guardrail":"typesafe","mode":"pre_call"}"#;
const PRESIDIO_MIXED: &str = concat!(
    r#"{"guardrail":"presidio","mode":["pre_call","logging_only"],"#,
    r#""presidio_filter_scope":"input","default_on":true,"mock_redacted_text":{"text":"MASKED","items":[]}}"#
);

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

pub(in crate::guardrail_dispatch) struct NoAssembly;

impl StreamAssembly for NoAssembly {
    type Error = IoError;

    fn is_anthropic_sse_stream(&self, _chunk: &[u8]) -> bool {
        false
    }
    fn stream_chunk_builder(
        &self,
        _chunks: &[Box<RawValue>],
        _messages: Option<&RawValue>,
    ) -> impl Future<Output = Result<Option<ChatModelResponse>, Self::Error>> + Send {
        ready(Err(IoError::other("unexpected chat stream assembly")))
    }
    fn convert_to_streaming(
        &self,
        _response: &ChatModelResponse,
    ) -> Result<Box<RawValue>, Self::Error> {
        Err(IoError::other("unexpected stream conversion"))
    }
    fn assemble_anthropic_sse_stream(
        &self,
        _chunks: &[Vec<u8>],
    ) -> impl Future<Output = Option<ChatModelResponse>> + Send {
        ready(None)
    }
    fn model_response_text(&self, _response: &ChatModelResponse) -> String {
        panic!("unexpected text extraction")
    }
    fn anthropic_sse_chunks(
        &self,
        _response: &ChatModelResponse,
    ) -> Result<Vec<Vec<u8>>, Self::Error> {
        Err(IoError::other("unexpected SSE conversion"))
    }
}

#[tokio::test]
async fn live_policy_blocks() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "policy", POLICY).await;
    let classes = GuardrailClasses::new(held, store);
    let policy = classes.live("policy").await.unwrap();
    assert!(policy.overrides().apply_guardrail);
    assert!(!policy.overrides().request.pre_call);
    let mut data = serde_json::from_str(r#"{"user_api_key_request_route":"/v1/responses","tools":[{"type":"custom","name":"delete"}]}"#).unwrap();
    let error = policy
        .apply_guardrail(
            GuardrailApiInputs::default(),
            &mut data,
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("delete"));
}

#[tokio::test]
async fn live_compression_defaults() {
    let settings = ports();
    let live = compression_live(settings).await;
    assert_eq!(live.overrides(), HookOverrides::default());
    let inputs = serde_json::from_str::<GuardrailApiInputs>(r#"{"texts":["original"]}"#).unwrap();
    assert_eq!(
        live.apply_guardrail(
            inputs.clone(),
            &mut BTreeMap::new(),
            GuardrailInputType::Request,
            None
        )
        .await
        .unwrap(),
        inputs
    );
}

#[tokio::test]
async fn live_default_hooks() {
    let live = compression_live(ports()).await;
    let mut data = BTreeMap::new();
    live.moderation(None, &mut data, "acompletion")
        .await
        .unwrap();
    assert!(data.is_empty());
    let error = ProxyHookError::Other("original".to_owned());
    assert!(live.post_call_failure(&mut data, &error, None).is_none());
    let response = serde_json::from_str(r#"{"ok":true}"#).unwrap();
    assert!(live.response_headers(&data, &response).is_empty());
}

#[tokio::test]
async fn classes_presidio_hooks() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input","default_on":true}"#,
    )
    .await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("pii").await.unwrap();
    assert_eq!(live.overrides(), PRESIDIO_HOOKS);
    let mut data = BTreeMap::new();
    let outcome = live
        .pre_call(&caller(), &mut data, "acompletion")
        .await
        .unwrap();
    assert_eq!(outcome, PreCallOutcome::Data(data.clone()));
    let expected = serde_json::from_str::<GuardrailValue>(r#"{"ok":true}"#).unwrap();
    let mut response = Some(expected.clone());
    let answered = live
        .post_call_success(None, &mut data, response.as_mut())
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
async fn live_presidio_mixed_logging_only_masks() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "pii", PRESIDIO_MIXED).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("pii").await.unwrap();
    let mut data: BTreeMap<String, GuardrailValue> =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"call me at 555-0100"}]}"#)
            .unwrap();
    let outcome = live
        .pre_call(&caller(), &mut data, "acompletion")
        .await
        .unwrap();
    assert_eq!(outcome, PreCallOutcome::Data(data.clone()));
    let Some(GuardrailValue::Array(messages)) = data.get("messages") else {
        panic!("messages were dropped");
    };
    let Some(GuardrailValue::Object(message)) = messages.first() else {
        panic!("message was dropped");
    };
    assert!(matches!(
        message.get("content"),
        Some(GuardrailValue::Text(text)) if text == "MASKED"
    ));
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
    let refused = live
        .pre_call(&caller(), &mut hit, "acompletion")
        .await
        .unwrap_err();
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
        live.pre_call(&caller(), &mut clean, "acompletion")
            .await
            .unwrap(),
        PreCallOutcome::Unchanged
    );
}

#[tokio::test]
async fn classes_semantic_post_call_success() {
    let live = semantic_guard(SEMANTIC).await;
    let mut data = BTreeMap::new();
    assert_eq!(
        live.post_call_success(None, &mut data, None).await.unwrap(),
        None
    );
    let clean = serde_json::from_str::<GuardrailValue>(
        r#"{"choices":[{"message":{"content":"orthogonal"}}]}"#,
    )
    .unwrap();
    let mut response = Some(clean.clone());
    let answered = live
        .post_call_success(None, &mut data, response.as_mut())
        .await
        .unwrap();
    assert_eq!(answered, Some(clean));
    let hit =
        serde_json::from_str::<GuardrailValue>(r#"{"choices":[{"message":{"content":"hit"}}]}"#)
            .unwrap();
    let mut blocked = Some(hit);
    let refused = live
        .post_call_success(None, &mut data, blocked.as_mut())
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
}

#[tokio::test]
async fn classes_xecguard_hooks() {
    let (classes, live) = vendor_classes("xec", XEC).await;
    assert!(matches!(live.as_ref(), LiveGuardrail::Xecguard(_)));
    assert_eq!(
        classes.callbacks().callbacks().await[0].class_name(),
        "XecGuardGuardrail"
    );
    assert_eq!(live.overrides(), APPLY_HOOKS);
    let mut data = BTreeMap::new();
    assert_eq!(
        live.pre_call(&caller(), &mut data, "acompletion")
            .await
            .unwrap(),
        PreCallOutcome::Unchanged
    );
    assert_eq!(
        live.post_call_success(None, &mut data, None).await.unwrap(),
        None
    );
    let mut response: Option<GuardrailValue> =
        Some(serde_json::from_str(r#"{"ok":true}"#).unwrap());
    assert_eq!(
        live.post_call_success(None, &mut data, response.as_mut())
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn live_xecguard_defaults() {
    let (_classes, live) = vendor_classes("xec", XEC).await;
    let mut data = BTreeMap::new();
    live.moderation(None, &mut data, "acompletion")
        .await
        .unwrap();
    let error = ProxyHookError::Other("original".to_owned());
    assert!(live.post_call_failure(&mut data, &error, None).is_none());
    assert!(
        live.response_headers(&data, &GuardrailValue::Null)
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
    let (held, store) = runtime(settings);
    install(&held, "tools", PERMISSION).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("tools").await.unwrap();
    assert_eq!(live.overrides(), PERMISSION_HOOKS);
    let mut data = BTreeMap::new();
    let outcome = live
        .pre_call(&caller(), &mut data, "acompletion")
        .await
        .unwrap();
    assert_eq!(outcome, PreCallOutcome::Data(data.clone()));
    assert_eq!(
        live.post_call_success(None, &mut data, None).await.unwrap(),
        None
    );
    let expected =
        serde_json::from_str::<GuardrailValue>(r#"{"choices":[{"message":{"content":"hello"}}]}"#)
            .unwrap();
    let mut response = Some(expected.clone());
    let answered = live
        .post_call_success(None, &mut data, response.as_mut())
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
    let (held, store) = runtime(settings);
    install(&held, "policy", POLICY).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("policy").await.unwrap();
    assert_eq!(live.overrides(), APPLY_HOOKS);
    let mut data = BTreeMap::new();
    assert_eq!(
        live.pre_call(&caller(), &mut data, "acompletion")
            .await
            .unwrap(),
        PreCallOutcome::Unchanged
    );
    assert_eq!(
        live.post_call_success(None, &mut data, None).await.unwrap(),
        None
    );
    let mut response: Option<GuardrailValue> =
        Some(serde_json::from_str(r#"{"ok":true}"#).unwrap());
    assert_eq!(
        live.post_call_success(None, &mut data, response.as_mut())
            .await
            .unwrap(),
        None
    );
    live.moderation(None, &mut data, "acompletion")
        .await
        .unwrap();
    let error = ProxyHookError::Other("original".to_owned());
    assert!(
        live.post_call_failure(&mut data, &error, Some("trace"))
            .is_none()
    );
    assert!(
        live.response_headers(&data, &GuardrailValue::Null)
            .is_empty()
    );
}

#[tokio::test]
async fn live_vigil_overrides_and_defaults() {
    let (classes, live) = vendor_classes("vigil", VIGIL).await;
    assert!(matches!(live.as_ref(), LiveGuardrail::VigilGuard(_)));
    assert_eq!(
        classes.callbacks().callbacks().await[0].class_name(),
        "VigilGuardGuardrail"
    );
    assert_eq!(live.overrides(), APPLY_HOOKS);
    let mut data = BTreeMap::new();
    assert_eq!(
        live.pre_call(&caller(), &mut data, "acompletion")
            .await
            .unwrap(),
        PreCallOutcome::Unchanged
    );
    assert_eq!(
        live.post_call_success(None, &mut data, None).await.unwrap(),
        None
    );
    let mut response: Option<GuardrailValue> =
        Some(serde_json::from_str(r#"{"ok":true}"#).unwrap());
    assert_eq!(
        live.post_call_success(None, &mut data, response.as_mut())
            .await
            .unwrap(),
        None
    );
    live.moderation(None, &mut data, "acompletion")
        .await
        .unwrap();
}

#[tokio::test]
async fn live_vigil_defaults() {
    let (_classes, live) = vendor_classes("vigil", VIGIL).await;
    let mut data = BTreeMap::new();
    let error = ProxyHookError::Other("original".to_owned());
    assert!(live.post_call_failure(&mut data, &error, None).is_none());
    assert!(
        live.response_headers(&data, &GuardrailValue::Null)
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
    let (_classes, live) = vendor_classes("compact", TYPESAFE).await;
    assert!(matches!(live.as_ref(), LiveGuardrail::Typesafe(_)));
    assert_eq!(live.overrides(), APPLY_HOOKS);
    let mut data = BTreeMap::new();
    assert_eq!(
        live.pre_call(&caller(), &mut data, "acompletion")
            .await
            .unwrap(),
        PreCallOutcome::Unchanged
    );
    assert_eq!(
        live.post_call_success(None, &mut data, None).await.unwrap(),
        None
    );
    let mut response: Option<GuardrailValue> =
        Some(serde_json::from_str(r#"{"ok":true}"#).unwrap());
    assert_eq!(
        live.post_call_success(None, &mut data, response.as_mut())
            .await
            .unwrap(),
        None
    );
    live.moderation(None, &mut data, "acompletion")
        .await
        .unwrap();
    let error = ProxyHookError::Other("original".to_owned());
    assert!(live.post_call_failure(&mut data, &error, None).is_none());
    assert!(
        live.response_headers(&data, &GuardrailValue::Null)
            .is_empty()
    );
}

async fn live_vigil_credentials_check(id: &str, url: &str, key: &str) {
    let mut settings = ports();
    settings.secrets = Arc::new(TestSecrets {
        presidio: false,
        vendor: true,
    });
    let (held, store) = runtime(settings);
    install(
        &held,
        "fallback",
        r#"{"guardrail":"vigil_guard","mode":"pre_call"}"#,
    )
    .await;
    let configured = concat!(
        r#"{"guardrail":"vigil_guard","mode":"post_call","#,
        r#""api_base":"https://explicit.test","api_key":"explicit-key"}"#
    );
    install(&held, "explicit", configured).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live(id).await.unwrap();
    let LiveGuardrail::VigilGuard(guard) = live.as_ref() else {
        panic!("expected Vigil");
    };
    assert_eq!(guard.settings.api_base.as_str(), url);
    assert_eq!(guard.settings.api_key.expose_secret(), key);
    assert!(live.overrides().apply_guardrail);
    let inputs = GuardrailApiInputs::default();
    let answer = live
        .apply_guardrail(
            inputs.clone(),
            &mut BTreeMap::new(),
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap();
    assert_eq!(answer, inputs);
}

#[tokio::test]
async fn live_vigil_credentials_fallback() {
    live_vigil_credentials_check("fallback", "https://lookup.test", "from-lookup").await;
}

#[tokio::test]
async fn live_vigil_credentials_explicit() {
    live_vigil_credentials_check("explicit", "https://explicit.test", "explicit-key").await;
}

#[tokio::test]
async fn live_vigil_connect_timeout() {
    let listener = FullListener::bind().unwrap();
    let address = listener.address;
    let params = format!(
        r#"{{"guardrail":"vigil_guard","mode":"pre_call","api_base":"http://{address}/","api_key":"key"}}"#
    );
    let (_classes, live) = vendor_classes("vigil", &params).await;
    let LiveGuardrail::VigilGuard(guard) = live.as_ref() else {
        panic!("expected Vigil");
    };
    let payload = AnalyzePayload {
        text: "hello".to_owned(),
        source: Source::UserInput,
        mode: AnalyzeMode::Full,
        metadata: IndexMap::new(),
    };
    let error = AsyncPostHandler::post(
        guard.handler.as_ref(),
        &format!("http://{address}/analyze"),
        &HeaderMap::new(),
        &payload,
        RequestTimeout {
            total: Duration::from_secs(5),
            connect: Duration::from_millis(300),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error, TransportError::ConnectTimeout);
}

#[tokio::test]
async fn live_presidio_stream() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input"}"#,
    )
    .await;
    let classes = GuardrailClasses::new(held, store);
    let guard = classes.live("pii").await.unwrap();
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
    assert!(guard.streaming_iterator(stream).await.unwrap().is_none());
    let Some(StreamEvent::Other(received)) = reader.recv().await else {
        panic!("expected the original event");
    };
    assert_eq!(received.get(), r#"{"type":"response.completed"}"#);
    assert!(reader.recv().await.is_none());
}

#[tokio::test]
async fn live_stream_default_channels() {
    let guard = compression_live(ports()).await;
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
    let Some(StreamEvent::Other(sent)) = reader.recv().await else {
        panic!("expected output channel");
    };
    assert_eq!(sent.get(), r#"{"ok":true}"#);
}

#[tokio::test]
async fn live_tool_permission_stream_default_consumes() {
    let settings = ports();
    let (held, store) = runtime(settings);
    install(&held, "tools", PERMISSION).await;
    let classes = GuardrailClasses::new(held, store);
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
    let (held, store) = runtime(settings);
    install(&held, "tools", PERMISSION).await;
    let classes = GuardrailClasses::new(held, store);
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
    let (held, store) = runtime(settings);
    install(
        &held,
        "pii",
        r#"{"guardrail":"presidio","mode":"pre_call","presidio_filter_scope":"input"}"#,
    )
    .await;
    let classes = GuardrailClasses::new(held, store);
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
