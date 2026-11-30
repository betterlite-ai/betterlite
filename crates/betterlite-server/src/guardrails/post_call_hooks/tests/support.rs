use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::mcp_guardrail_translation::call_tool_result::CallToolResult;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::PostCallServices;
use super::chunk::{StreamingChunkCall, post_call_streaming_chunk};
use crate::guardrails::callback_caps::caps::{
    CallbackCapabilities, CallbackList, GuardrailCapabilities, RequestCapabilities,
    StreamingCapabilities,
};
use crate::guardrails::callback_caps::errors::{
    GuardrailGateError, ProxyHookError, SensitiveRouteError,
};
use crate::guardrails::callback_caps::traits::{
    CallInfo, GuardrailCallback, GuardrailEvent, HeaderHooks, HeadersContext, HookOverrides,
    PostCallHooks, ProxyCallback, RequestHooks, StreamingHooks,
};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

pub(crate) fn auth() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).expect("an empty key builds")
}

pub(crate) fn map(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("the test map is JSON")
}

pub(crate) fn value(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the test value is JSON")
}

pub(crate) fn capabilities(callbacks: &[Arc<dyn ProxyCallback>]) -> CallbackCapabilities {
    CallbackCapabilities::from_callbacks(callbacks)
}

// a capabilities value that claims a header callback while none overrides the hook
pub(crate) fn with_header_flag(fakes: &[Arc<Fake>]) -> CallbackCapabilities {
    let mut capabilities = without_hook_flags(fakes);
    capabilities.has_post_call_response_headers = true;
    capabilities
}

// every capability flag off while the callbacks themselves still hold a guardrail or a chunk hook
pub(crate) fn without_hook_flags(fakes: &[Arc<Fake>]) -> CallbackCapabilities {
    CallbackCapabilities {
        has_post_call_response_headers: false,
        needs_per_chunk_hook: false,
        guardrails: GuardrailCapabilities::default(),
        request: RequestCapabilities::default(),
        streaming: StreamingCapabilities::default(),
        iterator_overrides: Vec::new(),
        resolved_callbacks: callbacks(fakes),
        listed_models_filters: Vec::new(),
    }
}

pub(crate) async fn run_chunk(
    services: &PostCallServices,
    capabilities: &CallbackCapabilities,
    data: &JsonMap,
    item: StreamItem,
    str_so_far: Option<&str>,
) -> Result<StreamItem, ProxyHookError> {
    let key = auth();
    post_call_streaming_chunk(
        services,
        StreamingChunkCall {
            data,
            response: item,
            user_api_key_dict: &key,
            str_so_far,
        },
        capabilities,
    )
    .await
}

pub(crate) fn callbacks(fakes: &[Arc<Fake>]) -> CallbackList {
    let mut list: CallbackList = Vec::new();
    for held in fakes {
        let callback: Arc<dyn ProxyCallback> = Arc::clone(held);
        list.push(callback);
    }
    list
}

pub(crate) fn text(value: &str) -> GuardrailValue {
    GuardrailValue::Text(value.to_owned())
}

pub(crate) fn object(entries: Vec<(&str, GuardrailValue)>) -> GuardrailValue {
    GuardrailValue::Object(
        entries
            .into_iter()
            .map(|(name, held)| (name.to_owned(), held))
            .collect(),
    )
}

pub(crate) fn headers(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(name, held)| ((*name).to_owned(), (*held).to_owned()))
        .collect()
}

pub(crate) fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|name| (*name).to_owned()).collect()
}

pub(crate) fn sensitive_route_error() -> ProxyHookError {
    ProxyHookError::SensitiveDataRoute(Box::new(SensitiveRouteError {
        session_id: "session".to_owned(),
        route_to_model: "safe-model".to_owned(),
        guardrail_name: Some("flow".to_owned()),
        sticky_session_routing: false,
        detection_info: BTreeMap::new(),
    }))
}

pub(crate) fn chunk(kind: ChunkKind, body: JsonValue) -> StreamItem {
    let body = serde_json::from_value(body).expect("the chunk body is an object");
    StreamItem::Chunk(StreamChunk {
        body,
        kind,
        hidden: JsonObject::new(),
    })
}

pub(crate) fn tool_result(text: &str) -> CallToolResult {
    let body = value(&format!(r#"{{"content":[{{"text":"{text}"}}]}}"#));
    serde_json::from_value(body).expect("the tool result is an MCP result")
}

pub(crate) fn content_text(result: &CallToolResult) -> Option<&str> {
    result.content.first().and_then(|item| item.text.as_deref())
}

// one metadata bucket holding the stored policies and guardrails, plus the call type the hooks read
pub(crate) fn data_with_pipeline(mode: &str, guardrail: &str) -> JsonMap {
    let text = format!(
        r#"{{"metadata":{{"_guardrail_pipelines":[["policy",{{"mode":"{mode}","steps":[{{"guardrail":"{guardrail}"}}]}}]]}},"litellm_logging_obj":{{"call_type":"acompletion"}},"model":"gpt"}}"#
    );
    map(&text)
}

#[derive(Default)]
pub(crate) struct CallLog(Mutex<Vec<String>>);

impl CallLog {
    pub(crate) fn push(&self, entry: String) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }

    pub(crate) fn entries(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Gate {
    #[default]
    Run,
    Skip,
    Fail(GuardrailGateError),
}

pub(crate) struct GuardrailKnobs {
    pub(crate) name: Option<String>,
    pub(crate) parallel: bool,
    pub(crate) gate: Gate,
    pub(crate) events: Mutex<Vec<GuardrailEvent>>,
    pub(crate) gated: Mutex<Vec<JsonMap>>,
}

pub(crate) struct FakeGuardrail {
    pub(crate) knobs: GuardrailKnobs,
}

pub(crate) fn guardrail(name: Option<&str>) -> FakeGuardrail {
    FakeGuardrail {
        knobs: GuardrailKnobs {
            name: name.map(str::to_owned),
            parallel: false,
            gate: Gate::Run,
            events: Mutex::new(Vec::new()),
            gated: Mutex::new(Vec::new()),
        },
    }
}

impl FakeGuardrail {
    pub(crate) fn events(&self) -> Vec<GuardrailEvent> {
        self.knobs
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn gated(&self) -> Vec<JsonMap> {
        self.knobs
            .gated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl GuardrailCallback for FakeGuardrail {
    fn guardrail_name(&self) -> Option<&str> {
        self.knobs.name.as_deref()
    }

    fn run_in_parallel(&self) -> bool {
        self.knobs.parallel
    }

    fn scan_raw_request(&self) -> bool {
        false
    }

    fn use_native_during_call_hook(&self) -> bool {
        false
    }

    fn event_hook_is_set(&self) -> bool {
        true
    }

    fn moderation_check(&self) -> Option<&str> {
        None
    }

    fn should_run_guardrail(
        &self,
        data: &JsonMap,
        event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        self.knobs
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        self.knobs
            .gated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(data.clone());
        match &self.knobs.gate {
            Gate::Run => Ok(true),
            Gate::Skip => Ok(false),
            Gate::Fail(error) => Err(error.clone()),
        }
    }

    fn mark_pre_call_hook_ran(&self, _data: &mut JsonMap) {}
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum PostCallAnswer {
    #[default]
    Keep,
    Replace(JsonValue),
    // writes the class name under this metadata field
    Edit(&'static str),
    Fail(ProxyHookError),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum ChunkAnswer {
    #[default]
    Keep,
    Replace(JsonValue),
    Fail(ProxyHookError),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum HeaderAnswer {
    #[default]
    Nothing,
    Map(BTreeMap<String, String>),
    Fail(ProxyHookError),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum ListedAnswer {
    #[default]
    Nothing,
    Names(Vec<String>),
    Fail(ProxyHookError),
}

#[derive(Clone)]
pub(crate) struct SeenPostCall {
    pub(crate) data: JsonMap,
    pub(crate) response: JsonValue,
}

#[derive(Clone)]
pub(crate) struct HeadersSeen {
    pub(crate) request_headers: Option<BTreeMap<String, String>>,
    pub(crate) call_info: Option<CallInfo>,
}

pub(crate) struct Fake {
    pub(crate) class_name: &'static str,
    pub(crate) guardrail: Option<FakeGuardrail>,
    pub(crate) overrides: HookOverrides,
    pub(crate) native_lifecycle: bool,
    pub(crate) answer: PostCallAnswer,
    pub(crate) chunk: ChunkAnswer,
    pub(crate) headers: HeaderAnswer,
    pub(crate) listed: ListedAnswer,
    pub(crate) log: Arc<CallLog>,
    pub(crate) seen: Mutex<Vec<SeenPostCall>>,
    pub(crate) chunk_texts: Mutex<Vec<String>>,
    pub(crate) headers_seen: Mutex<Vec<HeadersSeen>>,
    pub(crate) listed_seen: Mutex<Vec<Vec<String>>>,
}

pub(crate) fn fake(
    class_name: &'static str,
    guardrail: Option<FakeGuardrail>,
    log: &Arc<CallLog>,
) -> Fake {
    Fake {
        class_name,
        guardrail,
        overrides: HookOverrides::default(),
        native_lifecycle: false,
        answer: PostCallAnswer::Keep,
        chunk: ChunkAnswer::Keep,
        headers: HeaderAnswer::Nothing,
        listed: ListedAnswer::Nothing,
        log: Arc::clone(log),
        seen: Mutex::new(Vec::new()),
        chunk_texts: Mutex::new(Vec::new()),
        headers_seen: Mutex::new(Vec::new()),
        listed_seen: Mutex::new(Vec::new()),
    }
}

pub(crate) fn keeper(class_name: &'static str, name: &str, log: &Arc<CallLog>) -> Fake {
    fake(class_name, Some(guardrail(Some(name))), log)
}

// answers the sequential and parallel guardrails of the ordering tests with {"stage": stage}
pub(crate) fn replacing(
    class_name: &'static str,
    name: &str,
    stage: &str,
    log: &Arc<CallLog>,
) -> Fake {
    let mut held = keeper(class_name, name, log);
    held.answer = PostCallAnswer::Replace(value(&format!(r#"{{"stage":"{stage}"}}"#)));
    held
}

pub(crate) fn parallel_replacing(
    class_name: &'static str,
    name: &str,
    stage: &str,
    log: &Arc<CallLog>,
) -> Fake {
    let mut held = replacing(class_name, name, stage, log);
    if let Some(guardrail) = held.guardrail.as_mut() {
        guardrail.knobs.parallel = true;
    }
    held
}

pub(crate) fn post_call_overrides() -> HookOverrides {
    HookOverrides {
        apply_guardrail: false,
        filter_listed_models: false,
        request: RequestHooks {
            pre_call: false,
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
    }
}

pub(crate) fn chunk_overrides() -> HookOverrides {
    HookOverrides {
        apply_guardrail: false,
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
            chunk: true,
            iterator: false,
        },
    }
}

pub(crate) fn header_overrides(accepts_call_info: bool) -> HookOverrides {
    HookOverrides {
        apply_guardrail: false,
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
            response_headers: true,
            accepts_call_info,
        },
        streaming: StreamingHooks {
            chunk: false,
            iterator: false,
        },
    }
}

pub(crate) fn listing_overrides() -> HookOverrides {
    HookOverrides {
        apply_guardrail: false,
        filter_listed_models: true,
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
    }
}

pub(crate) fn unified_overrides() -> HookOverrides {
    HookOverrides {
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
    }
}

impl Fake {
    pub(crate) fn seen(&self) -> Vec<SeenPostCall> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn chunk_texts(&self) -> Vec<String> {
        self.chunk_texts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn headers_seen(&self) -> Vec<HeadersSeen> {
        self.headers_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn listed_seen(&self) -> Vec<Vec<String>> {
        self.listed_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn edit(&self, data: &mut JsonMap, field: &'static str) {
        let bucket = data
            .entry("metadata".to_owned())
            .or_insert_with(|| JsonValue::Object(JsonMap::new()));
        if let Some(fields) = bucket.as_object_mut() {
            fields.insert(
                field.to_owned(),
                JsonValue::String(self.class_name.to_owned()),
            );
        }
    }
}

#[async_trait]
impl ProxyCallback for Fake {
    fn overrides(&self) -> HookOverrides {
        self.overrides
    }

    fn class_name(&self) -> &str {
        self.class_name
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        self.native_lifecycle
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        self.guardrail
            .as_ref()
            .map(|held| -> &dyn GuardrailCallback { held })
    }

    async fn post_call_success(
        &self,
        data: &mut JsonMap,
        _user_api_key_dict: Option<&UserAPIKeyAuth>,
        response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SeenPostCall {
                data: data.clone(),
                response: response.clone(),
            });
        self.log.push(format!("{}:post_call", self.class_name));
        match &self.answer {
            PostCallAnswer::Keep => Ok(None),
            PostCallAnswer::Replace(replacement) => Ok(Some(replacement.clone())),
            PostCallAnswer::Edit(field) => {
                self.edit(data, field);
                Ok(None)
            }
            PostCallAnswer::Fail(error) => Err(error.clone()),
        }
    }

    async fn streaming_chunk(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        response: &str,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        self.chunk_texts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(response.to_owned());
        self.log.push(format!("{}:chunk", self.class_name));
        match &self.chunk {
            ChunkAnswer::Keep => Ok(None),
            ChunkAnswer::Replace(replacement) => Ok(Some(replacement.clone())),
            ChunkAnswer::Fail(error) => Err(error.clone()),
        }
    }

    async fn response_headers(
        &self,
        _data: &JsonMap,
        _user_api_key_dict: &UserAPIKeyAuth,
        _response: &JsonValue,
        context: &HeadersContext<'_>,
    ) -> Result<BTreeMap<String, String>, ProxyHookError> {
        self.headers_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(HeadersSeen {
                request_headers: context.request_headers.cloned(),
                call_info: context.call_info.cloned(),
            });
        self.log.push(format!("{}:headers", self.class_name));
        match &self.headers {
            HeaderAnswer::Nothing => Ok(BTreeMap::new()),
            HeaderAnswer::Map(headers) => Ok(headers.clone()),
            HeaderAnswer::Fail(error) => Err(error.clone()),
        }
    }

    async fn filter_listed_models(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        model_names: Vec<String>,
    ) -> Result<Vec<String>, ProxyHookError> {
        self.listed_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(model_names.clone());
        self.log.push(format!("{}:listed", self.class_name));
        match &self.listed {
            ListedAnswer::Nothing => Ok(model_names),
            ListedAnswer::Names(names) => Ok(names.clone()),
            ListedAnswer::Fail(error) => Err(error.clone()),
        }
    }
}
