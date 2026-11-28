#![cfg(test)]
#![cfg_attr(
    test,
    expect(
        clippy::shadow_unrelated,
        clippy::too_many_lines,
        reason = "each test drives one handler scenario end to end and rebuilds its fixtures per scenario"
    )
)]

mod adapter;
mod execution;
mod logging;
mod reasoning;
mod streaming;

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::future::{Future, ready};
use std::ptr::addr_eq;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::parameters::SupportedParameterSource;
use betterlite_models::full_model_metadata::record::ModelInfo;
use betterlite_models::model_capability_predicates::{CapabilityPredicates, CapabilityRequest};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use indexmap::IndexMap;
use serde_json::Number;
use serde_json::from_str;
use uuid::Uuid;

use crate::api::messages_chat_call::arguments::prepare_completion_arguments;
use crate::api::messages_chat_call::error::{ArgumentsError, MessagesChatCallError};
use crate::api::messages_chat_call::handler::messages_handler;
use crate::api::messages_chat_call::records::{
    ANTHROPIC_MESSAGES_CALL_TYPE, ArgumentsInput, ChatCallOutcome, CompletionArguments,
    LOGGING_OBJECT, LoggingUpdate, MessagesChatArguments, MessagesChatCall, MessagesChatDeps,
    MessagesChatPolicies, ReasoningPolicies,
};
use crate::api::messages_chat_call::seams::{ChatCompletion, InputTranslation, OutputTranslation};
use crate::api::messages_chat_call::values::decision_object;
use crate::api::messages_chat_output::output::MessageResponse;
use crate::api::messages_chat_output::records::ResponseRecord;
use crate::api::messages_chat_prepare::prepare::{DispatchFailure, PolyfillDispatch};
use crate::api::messages_chat_tools_schema::tools::ToolNameMapping;
use crate::api::messages_chat_transform::error::TransformError;
use crate::api::messages_chat_transform::settings::AdapterSettings;
use crate::api::messages_compaction::dispatch::DispatchRequest;
use crate::api::messages_context_clear::result::PolyfillResult;
use crate::api::messages_reasoning_route::AutoSummary;
use crate::api::messages_reasoning_route::seams::{
    BridgeOutcome, BridgePolicy, BridgeRequest, ModelMetadata, ProviderLookup, ProviderResolution,
    ResolvedTarget,
};
use crate::api::messages_stream_split::errors::StreamFailure;
use crate::api::messages_stream_split::{AsyncChunkSource, ChunkSource};
use crate::api::summary_execution::completion::{
    SummaryCall, SummaryCallFailure, SummaryCompletion,
};
use crate::api::summary_execution::extract::CompletionAnswer;
use crate::responses_bridge::ModelInfoError;

const MODEL: &str = "openai/gpt-4o-mini";
const TRANSLATED_MODEL: &str = "gpt-4o-mini";

const HELLO: &str = r#"{"id":"chat_a","model":"gpt-4o-mini","choices":[{"message":{"content":"Hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2}}"#;

struct FixedIds;

impl IdSource for FixedIds {
    fn next_id(&self) -> Uuid {
        Uuid::from_u128(7)
    }
}

struct Declared;

impl SupportedParameterSource for Declared {
    type Error = Infallible;

    fn supported_openai_params(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Result<Option<Vec<String>>, Infallible> {
        Ok(None)
    }
}

struct Unsupported;

impl CapabilityPredicates for Unsupported {
    fn supports_factory(
        &mut self,
        _request: &CapabilityRequest<'_>,
        _key: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }

    fn declared_value_factory(
        &mut self,
        _request: &CapabilityRequest<'_>,
        _key: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        ready(None)
    }

    fn is_explicitly_disabled_factory(
        &mut self,
        _request: &CapabilityRequest<'_>,
        _key: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }

    fn supports_native_streaming(
        &mut self,
        _request: &CapabilityRequest<'_>,
    ) -> impl Future<Output = Json> + Send {
        ready(Json::Null)
    }

    fn supports_response_schema(
        &mut self,
        _request: &CapabilityRequest<'_>,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }
}

struct Quiet {
    cost: ModelCostMap,
}

impl Quiet {
    fn new() -> Self {
        Self {
            cost: ModelCostMap::parse(b"{}").expect("the empty model map parses"),
        }
    }
}

impl ProviderResolution for Quiet {
    fn resolve(&self, _lookup: &ProviderLookup<'_>) -> Option<ResolvedTarget> {
        None
    }
}

impl ModelMetadata for Quiet {
    fn model_info(
        &self,
        _model: Option<&str>,
        _custom_llm_provider: Option<&str>,
    ) -> Option<ModelInfo> {
        None
    }

    fn model_cost(&self) -> &ModelCostMap {
        &self.cost
    }
}

struct NoBridge;

impl BridgePolicy for NoBridge {
    fn bridge(&self, request: &BridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        Err(ModelInfoError::Unknown {
            model: request.model.to_owned(),
        })
    }
}

fn policies<'borrow>(
    settings: AdapterSettings<'borrow>,
    quiet: &'borrow Quiet,
    bridge: &'borrow NoBridge,
) -> MessagesChatPolicies<'borrow> {
    MessagesChatPolicies {
        settings,
        summary: AutoSummary {
            global: false,
            environment: None,
        },
        reasoning: ReasoningPolicies {
            provider: quiet,
            metadata: quiet,
            bridge,
        },
    }
}

fn json_value(source: &str) -> Json {
    from_str(source).expect("the value fixture parses")
}

fn object(source: &str) -> Object {
    match from_str::<PromptJson>(source).expect("the object fixture parses") {
        PromptJson::Object(fields) => fields,
        PromptJson::Null
        | PromptJson::Bool(_)
        | PromptJson::Number(_)
        | PromptJson::Text(_)
        | PromptJson::List(_) => panic!("the object fixture is an object"),
    }
}

fn extra_map(fields: &[(&str, Json)]) -> IndexMap<String, Json> {
    fields
        .iter()
        .map(|(key, item)| ((*key).to_owned(), item.clone()))
        .collect()
}

fn principal(raw: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = from_str(raw).expect("principal fields");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the principal builds")
}

fn arguments(messages: &[Json]) -> MessagesChatArguments<'_> {
    MessagesChatArguments {
        max_tokens: 32,
        messages,
        model: MODEL,
        metadata: None,
        stop_sequences: None,
        stream: None,
        system: None,
        temperature: Some(0.0),
        thinking: None,
        tool_choice: None,
        tools: None,
        top_k: None,
        top_p: None,
        output_format: None,
    }
}

fn messages_call<'call>(
    messages: &'call [Json],
    extras: IndexMap<String, Json>,
    context_management: Option<&'call Json>,
) -> MessagesChatCall<'call> {
    MessagesChatCall {
        arguments: arguments(messages),
        extras,
        context_management,
        is_async: false,
        router: None,
        principal: None,
        logging: None,
        output: OutputTranslation::Adapter,
    }
}

fn numbers() -> Number {
    Number::from_f64(0.0).expect("zero is finite")
}

fn include_usage() -> Json {
    let mut options = IndexMap::new();
    options.insert("include_usage".to_owned(), Json::Bool(true));
    Json::Object(options)
}

fn prompt_include_usage() -> PromptJson {
    let mut options = IndexMap::new();
    options.insert("include_usage".to_owned(), PromptJson::Bool(true));
    PromptJson::Object(options)
}

#[derive(Clone, Default)]
struct Seen {
    provider: Option<String>,
    request: IndexMap<String, Json>,
}

struct Echo {
    answer: Answer,
    seen: Mutex<Vec<Seen>>,
}

// what the scripted translator answers: the request itself, a refusal, or one fixed translated request
enum Answer {
    Request,
    Refuse,
    Scripted {
        translated: Object,
        mapping: ToolNameMapping,
    },
}

impl Echo {
    fn new() -> Self {
        Self {
            answer: Answer::Request,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn refusing() -> Self {
        Self {
            answer: Answer::Refuse,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn scripted(translated: Object) -> Self {
        Self {
            answer: Answer::Scripted {
                translated,
                mapping: ToolNameMapping::new(),
            },
            seen: Mutex::new(Vec::new()),
        }
    }

    fn scripted_with_mapping(translated: Object, mapping: ToolNameMapping) -> Self {
        Self {
            answer: Answer::Scripted {
                translated,
                mapping,
            },
            seen: Mutex::new(Vec::new()),
        }
    }

    fn recorded(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl InputTranslation for Echo {
    async fn translate<Predicates>(
        &self,
        request: &mut Object,
        settings: &AdapterSettings<'_>,
        _predicates: &mut Predicates,
    ) -> Result<Option<(Object, ToolNameMapping)>, TransformError>
    where
        Predicates: CapabilityPredicates + Send,
    {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Seen {
                provider: settings.custom_llm_provider.map(str::to_owned),
                request: decision_object(request),
            });
        match &self.answer {
            Answer::Request => Ok(Some((request.clone(), ToolNameMapping::new()))),
            Answer::Refuse => Ok(None),
            Answer::Scripted {
                translated,
                mapping,
            } => Ok(Some((translated.clone(), mapping.clone()))),
        }
    }
}

struct Scripted {
    items: VecDeque<StreamChunk>,
}

impl ChunkSource for Scripted {
    fn next_chunk(&mut self) -> Result<Option<StreamChunk>, StreamFailure> {
        Ok(self.items.pop_front())
    }
}

#[async_trait]
impl AsyncChunkSource for Scripted {
    async fn next_chunk(&mut self) -> Result<Option<StreamChunk>, StreamFailure> {
        Ok(self.items.pop_front())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct CompletionFailure {
    message: String,
}

struct Completion {
    record: Option<ResponseRecord>,
    chunks: Vec<StreamChunk>,
    seen: Mutex<Vec<CompletionArguments>>,
}

impl Completion {
    fn answering(record: &str) -> Self {
        Self {
            record: Some(from_str(record).expect("the record fixture parses")),
            chunks: Vec::new(),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn streaming(chunks: Vec<StreamChunk>) -> Self {
        Self {
            record: None,
            chunks,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn failing() -> Self {
        Self {
            record: None,
            chunks: Vec::new(),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn field(&self, index: usize, key: &str) -> Option<Json> {
        let arguments = {
            let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            decision_object(&seen.get(index)?.fields)
        };
        arguments.get(key).cloned()
    }

    fn calls(&self) -> usize {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

#[async_trait]
impl ChatCompletion for Completion {
    type Source = Scripted;
    type Error = CompletionFailure;

    async fn complete(
        &self,
        arguments: &CompletionArguments,
    ) -> Result<ResponseRecord, Self::Error> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(CompletionArguments {
                fields: arguments.fields.clone(),
            });
        if let Some(record) = &self.record {
            return Ok(record.clone());
        }
        Err(CompletionFailure {
            message: "the provider refused".to_owned(),
        })
    }

    async fn stream(&self, arguments: &CompletionArguments) -> Result<Self::Source, Self::Error> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(CompletionArguments {
                fields: arguments.fields.clone(),
            });
        if self.chunks.is_empty() {
            return Err(CompletionFailure {
                message: "the provider refused".to_owned(),
            });
        }
        Ok(Scripted {
            items: self.chunks.iter().cloned().collect(),
        })
    }
}

struct Router;

#[async_trait]
impl SummaryCompletion for Router {
    async fn complete(
        &self,
        _call: SummaryCall<'_>,
    ) -> Result<CompletionAnswer, SummaryCallFailure> {
        Ok(CompletionAnswer {
            choices: None,
            usage: None,
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DispatchSeen {
    model: String,
    messages: Vec<Json>,
    system: Option<Json>,
    spec: Option<Json>,
    router: String,
    metadata: Option<IndexMap<String, Json>>,
    principal: bool,
}

struct RecordingDispatch<'routers> {
    calls: Mutex<Vec<DispatchSeen>>,
    result: Mutex<Option<PolyfillResult>>,
    failure: Option<DispatchFailure>,
    proxy: Option<&'routers dyn SummaryCompletion>,
    explicit: Option<&'routers dyn SummaryCompletion>,
}

impl<'routers> RecordingDispatch<'routers> {
    fn new(proxy: Option<&'routers dyn SummaryCompletion>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            result: Mutex::new(None),
            failure: None,
            proxy,
            explicit: None,
        }
    }

    fn explicit(mut self, router: &'routers dyn SummaryCompletion) -> Self {
        self.explicit = Some(router);
        self
    }

    fn answering(self, result: PolyfillResult) -> Self {
        *self.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
        self
    }

    fn failing(mut self, failure: DispatchFailure) -> Self {
        self.failure = Some(failure);
        self
    }

    fn recorded(&self) -> Vec<DispatchSeen> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn router_label(&self, router: Option<&dyn SummaryCompletion>) -> String {
        match router {
            None => "none".to_owned(),
            Some(inner) if self.explicit.is_some_and(|known| addr_eq(inner, known)) => {
                "explicit".to_owned()
            }
            Some(inner) if self.proxy.is_some_and(|known| addr_eq(inner, known)) => {
                "proxy".to_owned()
            }
            Some(_) => "other".to_owned(),
        }
    }
}

#[async_trait]
impl PolyfillDispatch for RecordingDispatch<'_> {
    async fn dispatch(
        &self,
        request: DispatchRequest<'_>,
    ) -> Result<Option<PolyfillResult>, DispatchFailure> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(DispatchSeen {
                model: request.model.to_owned(),
                messages: request.messages.clone(),
                system: request.system.clone(),
                spec: request.context_management_spec.cloned(),
                router: self.router_label(request.llm_router),
                metadata: request.litellm_metadata.map(decision_object),
                principal: request.user_api_key_auth.is_some(),
            });
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        Ok(self
            .result
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take())
    }
}

fn base_deps<'deps, 'routers>(
    policies: MessagesChatPolicies<'deps>,
    dispatcher: &'deps RecordingDispatch<'routers>,
    proxy: Option<&'deps dyn SummaryCompletion>,
    completion: &'deps Completion,
) -> MessagesChatDeps<'deps, Completion, RecordingDispatch<'routers>> {
    MessagesChatDeps {
        policies,
        dispatcher,
        proxy_router: proxy,
        completion,
    }
}

type TestDeps<'deps, 'routers> = MessagesChatDeps<'deps, Completion, RecordingDispatch<'routers>>;

type TestOutcome =
    Result<ChatCallOutcome<Scripted, FixedIds>, MessagesChatCallError<CompletionFailure>>;

async fn run_sync(
    call: &mut MessagesChatCall<'_>,
    deps: &TestDeps<'_, '_>,
    translation: &Echo,
) -> TestOutcome {
    messages_handler(call, deps, translation, &mut Unsupported, FixedIds).await
}

async fn run_async(
    call: &mut MessagesChatCall<'_>,
    deps: &TestDeps<'_, '_>,
    translation: &Echo,
) -> TestOutcome {
    call.is_async = true;
    messages_handler(call, deps, translation, &mut Unsupported, FixedIds).await
}

fn scripted_translation(model: &str) -> Echo {
    Echo::scripted(object(&format!(
        r#"{{"model":"{model}","messages":[{{"role":"user","content":"Hi"}}],"max_tokens":32,"temperature":0.0}}"#
    )))
}

fn translated() -> Echo {
    scripted_translation("gpt-4o-mini")
}

fn stream_translated() -> Echo {
    scripted_translation("responses/gpt-4o-mini")
}

fn responses(outcome: &ChatCallOutcome<Scripted, FixedIds>) -> &MessageResponse {
    match outcome {
        ChatCallOutcome::Response(message) => message,
        ChatCallOutcome::Stream(_) => panic!("the call answered a stream"),
    }
}

#[tokio::test]
async fn completion_argument_presence() {
    let messages = vec![json_value(r#"{"role":"user","content":"Hi"}"#)];
    let empty_metadata = json_value("{}");
    let empty_system = json_value(r#""""#);
    let empty_thinking = json_value("{}");
    let empty_tool_choice = json_value("{}");
    let empty_output_format = json_value("{}");
    let no_sequences: Vec<String> = Vec::new();
    let no_tools: Vec<Json> = Vec::new();
    let mut extras = IndexMap::new();
    extras.insert("output_config".to_owned(), Json::Null);
    extras.insert(
        "custom_llm_provider".to_owned(),
        Json::Number(Number::from(7_i64)),
    );
    let echo = Echo::new();
    let declared = Declared;
    let quiet = Quiet::new();
    let bridge = NoBridge;
    let settings = AdapterSettings::new(&declared);
    let input = ArgumentsInput {
        arguments: MessagesChatArguments {
            metadata: Some(&empty_metadata),
            stop_sequences: Some(&no_sequences),
            system: Some(&empty_system),
            thinking: Some(&empty_thinking),
            tool_choice: Some(&empty_tool_choice),
            tools: Some(&no_tools),
            top_k: Some(0),
            top_p: Some(0.0_f64),
            output_format: Some(&empty_output_format),
            ..arguments(&messages)
        },
        extras: &extras,
        logging_object: false,
    };
    let mut predicates = Unsupported;
    let prepared = prepare_completion_arguments(
        &input,
        &echo,
        &policies(settings, &quiet, &bridge),
        &mut predicates,
    )
    .await
    .expect("the arguments prepare");
    let recorded = echo.recorded().pop().expect("the translation ran");
    let keys: Vec<&str> = recorded.request.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec![
            "model",
            "messages",
            "max_tokens",
            "temperature",
            "top_k",
            "top_p",
            "output_config",
        ]
    );
    assert_eq!(
        recorded.request.get("temperature"),
        Some(&Json::Number(numbers()))
    );
    assert_eq!(
        recorded.request.get("top_k"),
        Some(&Json::Number(Number::from(0_i64)))
    );
    assert_eq!(
        recorded.request.get("top_p"),
        Some(&Json::Number(numbers()))
    );
    assert_eq!(recorded.request.get("output_config"), Some(&Json::Null));
    assert_eq!(recorded.provider, None);
    assert_eq!(
        prepared.kwargs.get("max_tokens"),
        Some(&PromptJson::Number(Number::from(32_i64)))
    );

    let sequences = vec!["END".to_owned()];
    let tools = vec![json_value(r#"{"name":"lookup","input_schema":{}}"#)];
    let echo = Echo::new();
    let mut predicates = Unsupported;
    let prepared = prepare_completion_arguments(
        &ArgumentsInput {
            arguments: MessagesChatArguments {
                stop_sequences: Some(&sequences),
                tools: Some(&tools),
                ..arguments(&messages)
            },
            extras: &IndexMap::new(),
            logging_object: false,
        },
        &echo,
        &policies(settings, &quiet, &bridge),
        &mut predicates,
    )
    .await
    .expect("the list arguments prepare");
    assert_eq!(
        prepared.kwargs.get("stop_sequences"),
        Some(&PromptJson::List(vec![PromptJson::Text("END".to_owned())]))
    );
    assert_eq!(
        prepared.kwargs.get("tools"),
        Some(&PromptJson::List(vec![PromptJson::Object(object(
            r#"{"name":"lookup","input_schema":{}}"#
        ))]))
    );

    let mut predicates = Unsupported;
    let refusal = prepare_completion_arguments(
        &ArgumentsInput {
            arguments: arguments(&messages),
            extras: &IndexMap::new(),
            logging_object: false,
        },
        &Echo::refusing(),
        &policies(settings, &quiet, &bridge),
        &mut predicates,
    )
    .await
    .err()
    .expect("a null translation fails");
    assert_eq!(
        refusal.to_string(),
        "Failed to translate request to OpenAI format"
    );
    assert!(matches!(refusal, ArgumentsError::RequestTranslation));

    let non_finite = prepare_completion_arguments(
        &ArgumentsInput {
            arguments: MessagesChatArguments {
                temperature: Some(f64::NAN),
                ..arguments(&messages)
            },
            extras: &IndexMap::new(),
            logging_object: false,
        },
        &Echo::new(),
        &policies(settings, &quiet, &bridge),
        &mut Unsupported,
    )
    .await
    .err()
    .expect("a non-finite temperature is refused");
    assert!(matches!(
        non_finite,
        ArgumentsError::Unrepresentable {
            field: "temperature"
        }
    ));

    let non_finite = prepare_completion_arguments(
        &ArgumentsInput {
            arguments: MessagesChatArguments {
                top_p: Some(f64::INFINITY),
                ..arguments(&messages)
            },
            extras: &IndexMap::new(),
            logging_object: false,
        },
        &Echo::new(),
        &policies(settings, &quiet, &bridge),
        &mut Unsupported,
    )
    .await
    .err()
    .expect("a non-finite top_p is refused");
    assert!(matches!(
        non_finite,
        ArgumentsError::Unrepresentable { field: "top_p" }
    ));

    let completion = Completion::answering(HELLO);
    let dispatcher = RecordingDispatch::new(None);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        None,
        &completion,
    );
    let mut message_call = messages_call(&messages, IndexMap::new(), None);
    message_call.is_async = true;
    let failure = messages_handler(
        &mut message_call,
        &deps,
        &Echo::refusing(),
        &mut Unsupported,
        FixedIds,
    )
    .await
    .err()
    .expect("the refusal stops the call");
    assert_eq!(
        failure.to_string(),
        "Failed to translate request to OpenAI format"
    );
    assert_eq!(completion.calls(), 0);
}

#[tokio::test]
async fn extras_and_logging_precedence() {
    let messages = vec![json_value(r#"{"role":"user","content":"hi"}"#)];
    let translated = object(
        r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}],"max_tokens":11,"temperature":0.4,"custom_llm_provider":"openai","prompt_cache_key":"derived"}"#,
    );
    let extras = extra_map(&[
        ("temperature", json_value("0.9")),
        ("max_tokens", Json::Number(Number::from(99_i64))),
        ("output_config", json_value(r#"{"effort":"low"}"#)),
        ("safeguards", json_value(r#"{"x":1}"#)),
        ("anthropic_messages", Json::Bool(true)),
        ("user", json_value(r#""alice""#)),
        ("nullish", Json::Null),
        ("prompt_cache_key", json_value(r#""""#)),
    ]);
    let declared = Declared;
    let quiet = Quiet::new();
    let bridge = NoBridge;
    let settings = AdapterSettings::new(&declared);
    let mut predicates = Unsupported;
    let prepared = prepare_completion_arguments(
        &ArgumentsInput {
            arguments: arguments(&messages),
            extras: &extras,
            logging_object: false,
        },
        &Echo::scripted(translated.clone()),
        &policies(settings, &quiet, &bridge),
        &mut predicates,
    )
    .await
    .expect("the arguments prepare");
    assert_eq!(
        prepared.kwargs.get("temperature"),
        Some(&PromptJson::Number(Number::from_f64(0.4).expect("finite")))
    );
    assert_eq!(
        prepared.kwargs.get("max_tokens"),
        Some(&PromptJson::Number(Number::from(11_i64)))
    );
    assert_eq!(
        prepared.kwargs.get("user"),
        Some(&PromptJson::Text("alice".to_owned()))
    );
    assert_eq!(
        prepared.kwargs.get("prompt_cache_key"),
        Some(&PromptJson::Text(String::new()))
    );
    assert_eq!(prepared.kwargs.get("output_config"), None);
    assert_eq!(prepared.kwargs.get("safeguards"), None);
    assert_eq!(prepared.kwargs.get("anthropic_messages"), None);
    assert_eq!(prepared.kwargs.get("nullish"), None);
    assert!(prepared.logging.is_none());

    let mut logging_extras = extra_map(&[
        (LOGGING_OBJECT, Json::Object(IndexMap::new())),
        ("custom_llm_provider", Json::Text("openai".to_owned())),
        ("user", json_value(r#""alice""#)),
    ]);
    logging_extras.insert("prompt_cache_key".to_owned(), Json::Null);
    let mut streamed = arguments(&messages);
    streamed.stream = Some(true);
    let mut predicates = Unsupported;
    let prepared = prepare_completion_arguments(
        &ArgumentsInput {
            arguments: streamed,
            extras: &logging_extras,
            logging_object: true,
        },
        &Echo::scripted(translated),
        &policies(settings, &quiet, &bridge),
        &mut predicates,
    )
    .await
    .expect("the arguments prepare");
    assert_eq!(prepared.kwargs.get("stream"), Some(&PromptJson::Bool(true)));
    assert_eq!(
        prepared.kwargs.get("stream_options"),
        Some(&prompt_include_usage())
    );
    assert_eq!(prepared.kwargs.get(LOGGING_OBJECT), None);
    assert_eq!(
        prepared.logging,
        Some(LoggingUpdate {
            call_type: ANTHROPIC_MESSAGES_CALL_TYPE,
            stream_options: Some(include_usage()),
        })
    );
    assert_eq!(
        prepared.kwargs.get("user"),
        Some(&PromptJson::Text("alice".to_owned()))
    );
    assert_eq!(
        prepared.kwargs.get("prompt_cache_key"),
        Some(&PromptJson::Text("derived".to_owned()))
    );

    let lookalike = extra_map(&[
        (LOGGING_OBJECT, json_value(r#"{"model_call_details":{}}"#)),
        ("custom_llm_provider", Json::Text("openai".to_owned())),
    ]);
    let mut predicates = Unsupported;
    let prepared = prepare_completion_arguments(
        &ArgumentsInput {
            arguments: arguments(&messages),
            extras: &lookalike,
            logging_object: false,
        },
        &Echo::scripted(object(r#"{"model":"gpt-4o-mini","messages":[]}"#)),
        &policies(settings, &quiet, &bridge),
        &mut predicates,
    )
    .await
    .expect("the arguments prepare");
    assert_eq!(
        prepared.kwargs.get(LOGGING_OBJECT),
        Some(&PromptJson::Object({
            let mut fields = IndexMap::new();
            fields.insert(
                "model_call_details".to_owned(),
                PromptJson::Object(IndexMap::new()),
            );
            fields
        }))
    );
    assert!(prepared.logging.is_none());

    let reasoning = object(
        r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"minimal"}"#,
    );
    let mut predicates = Unsupported;
    let prepared = prepare_completion_arguments(
        &ArgumentsInput {
            arguments: arguments(&messages),
            extras: &IndexMap::new(),
            logging_object: false,
        },
        &Echo::scripted(reasoning),
        &policies(settings, &quiet, &bridge),
        &mut predicates,
    )
    .await
    .expect("the reasoning arguments prepare");
    assert_eq!(
        prepared.kwargs.get("reasoning_effort"),
        Some(&PromptJson::Text("low".to_owned()))
    );
}
