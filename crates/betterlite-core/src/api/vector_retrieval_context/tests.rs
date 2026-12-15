#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::api::vector_store_search::Settings;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::openai_credentials::Settings as Credentials;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use betterlite_openai::chat::{ChatMessage, MessageContent};
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rstest::rstest;
use thiserror::Error;

use super::search::{Direct, OpenAi, Search};
use super::{Guardrails, Hook, HookError, Log, Options, Prompt};
use crate::api::vector_search_execution::openai::OpenAiSearchConfig;
use crate::api::vector_store_registry::store::VectorStoreRegistry;
use crate::api::vector_store_search::error::VectorStoreSearchError;
use crate::api::vector_store_search::service::{Entry, SearchCall};
use crate::api::vector_stores::{SEARCH_FAILURES, SEARCH_RESULTS};
use crate::api::vector_tool_selection::database::PrismaVectorStoreSelection;

const FIRST: &str = r#"{"data":[{"content":[{"type":"text","text":"a"}]}]}"#;
const SECOND: &str = r#"{"data":[{"content":[{"type":"text","text":"b"}]}]}"#;
const BOTH: &str = r#"{"vector_store_ids":["vs_a","vs_b"],"keep":true}"#;

#[derive(Debug, PartialEq, Eq, Error)]
#[error("litellm.BadRequestError: blocked")]
struct Block {
    status: u16,
    kind: &'static str,
    param: Option<String>,
    code: &'static str,
}

#[derive(Default)]
struct Masks {
    enabled: bool,
    block: bool,
    requests: Vec<JsonObject>,
    scans: Vec<(String, String)>,
}

impl Guardrails for Masks {
    type Callback = &'static str;
    type Error = Block;
    async fn select(&mut self, data: &JsonObject) -> Result<Vec<Self::Callback>, Block> {
        self.requests.push(data.clone());
        Ok(if self.enabled {
            vec!["mask_a", "mask_b"]
        } else {
            Vec::new()
        })
    }
    async fn scan(
        &mut self,
        callback: &Self::Callback,
        data: &JsonObject,
        mut messages: Vec<ChatMessage>,
    ) -> Result<Vec<ChatMessage>, Block> {
        assert_eq!(self.requests, [data.clone()]);
        let message = messages.first_mut().unwrap();
        let Some(MessageContent::Text(text)) = &mut message.content else {
            return Ok(Vec::new());
        };
        self.scans.push(((*callback).to_owned(), text.clone()));
        if *callback == "mask_a" {
            text.push_str("masked");
            return Ok(messages);
        }
        if self.block {
            return Err(Block {
                status: 400,
                kind: "guardrail_intervention",
                param: None,
                code: "guardrail_blocked",
            });
        }
        if text.contains("\n\nb\n") {
            return Ok(Vec::new());
        }
        Ok(vec![message.clone(), message.clone()])
    }
}

struct Router<'call> {
    sdk: &'call mut dyn Search,
    metadata: &'call mut Vec<Json>,
}

#[async_trait]
impl Search for Router<'_> {
    async fn search(
        &mut self,
        registry: &VectorStoreRegistry,
        call: SearchCall<'_>,
    ) -> Result<Json, VectorStoreSearchError> {
        assert_eq!(call.entry, Entry::Asynchronous);
        self.metadata
            .push(call.kwargs.get("metadata").unwrap().clone());
        self.sdk.search(registry, call).await
    }
}

struct Fixture {
    registry: Option<VectorStoreRegistry>,
    prompt: Prompt,
    options: Options,
    mode: Option<Json>,
    masks: Masks,
    router: Option<Vec<Json>>,
    log: Log,
}

impl Fixture {
    fn new() -> Self {
        Self {
            registry: Some(VectorStoreRegistry::default()),
            prompt: Prompt {
                model: "gpt-4o".to_owned(),
                messages: serde_json::from_str(r#"[{"role":"user","content":"q"}]"#).unwrap(),
                non_default_params: serde_json::from_str(BOTH).unwrap(),
            },
            options: Options::default(),
            mode: None,
            masks: Masks::default(),
            router: None,
            log: Log::default(),
        }
    }

    fn store(&mut self, id: &str, status: &str, body: &str) -> Serving {
        let server = serve(
            reply(status, &[("content-type", "application/json")], body),
            Duration::ZERO,
        )
        .unwrap();
        let mut store: LiteLlmManagedVectorStore =
            serde_json::from_str(r#"{"custom_llm_provider":"openai"}"#).unwrap();
        store.vector_store_id = Some(id.to_owned());
        store.litellm_params = Some(
            serde_json::to_value(BTreeMap::from([(
                "api_base",
                format!("http://{}/v1", server.address),
            )]))
            .unwrap(),
        );
        self.registry.as_mut().unwrap().add_store(store);
        server
    }

    async fn run(&mut self) -> Result<Prompt, HookError<Block>> {
        let empty = BTreeMap::<String, String>::new();
        let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &empty).unwrap();
        let ports = OpenAi {
            client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
            config: Arc::new(OpenAiSearchConfig::new(
                Credentials::default(),
                LiteLlmGlobals::default(),
                None,
                None,
            )),
        };
        let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
        let mut state = logging_state(&redactor);
        let env = environment(&state, &redactor);
        let mut sdk = Direct {
            ports: &ports,
            settings: Settings::load(&empty).unwrap(),
            log: LogContext {
                state: &mut state,
                env: &env,
            },
        };
        let mut routed;
        let mut unused = Refuse;
        let (direct, router): (&mut dyn Search, Option<&mut dyn Search>) = match &mut self.router {
            Some(metadata) => {
                routed = Router {
                    sdk: &mut sdk,
                    metadata,
                };
                (&mut unused, Some(&mut routed))
            }
            None => (&mut sdk, None),
        };
        Hook {
            registry: self.registry.as_mut(),
            database: None::<&PrismaVectorStoreSelection<'_>>,
            direct,
            router,
            guardrails: &mut self.masks,
            failure_mode: self.mode.as_ref(),
            redactor: &redactor,
        }
        .prompt(self.prompt.clone(), &mut self.options, &mut self.log)
        .await
    }
}

struct Refuse;

#[async_trait]
impl Search for Refuse {
    async fn search(
        &mut self,
        _registry: &VectorStoreRegistry,
        _call: SearchCall<'_>,
    ) -> Result<Json, VectorStoreSearchError> {
        Err(VectorStoreSearchError::InvalidEmbeddingExecutor)
    }
}

fn environment<'env>(state: &LoggingState, redactor: &'env Redactor) -> PrePostEnv<'env> {
    PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: state.start_time,
    }
}

fn logging_state(redactor: &Redactor) -> LoggingState {
    let init = serde_json::from_str(
        r#"{"model":"vector-store","call_type":"vector_store_search","start_time":"2026-01-01T00:00:00Z","litellm_call_id":"call","function_id":"fn"}"#).unwrap();
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        },
        redactor,
        || "trace".to_owned(),
        Duration::default,
    )
    .unwrap()
}

#[tokio::test]
async fn retrieval_noop() {
    let mut fixture = Fixture::new();
    fixture.options.prompt_id = Some("unused".to_owned());
    fixture.options.prompt_label = Some("label".to_owned());
    fixture.options.prompt_version = Some(1);
    fixture.options.prompt_variables = Some(JsonObject::new());
    fixture.options.ignore_prompt_manager_model = true;
    fixture.options.ignore_optional_params = true;
    fixture.registry = None;
    assert_eq!(fixture.run().await.unwrap(), fixture.prompt);
    fixture.registry = Some(VectorStoreRegistry::default());
    let mut popped = fixture.prompt.clone();
    popped.non_default_params.shift_remove("vector_store_ids");
    assert_eq!(fixture.run().await.unwrap(), popped);
    assert_eq!(fixture.log, Log::default());
    let store = fixture.store("vs_a", "200 OK", FIRST);
    fixture.options.tools =
        Some(serde_json::from_str(r#"[{"vector_store_ids":["vs_a"]}]"#).unwrap());
    fixture.prompt.messages.clear();
    popped.messages.clear();
    assert_eq!(fixture.run().await.unwrap(), popped);
    assert_eq!(fixture.options.tools, Some(Vec::new()));
    assert_eq!(
        fixture.log.diagnostics,
        ["No query found in messages for vector store search"]
    );
    assert!(fixture.masks.requests.is_empty());
    assert!(store.finish().is_err());
}

#[tokio::test]
async fn retrieval_store_order() {
    let mut fixture = Fixture::new();
    let first = fixture.store("vs_a", "200 OK", FIRST);
    let second = fixture.store("vs_b", "200 OK", SECOND);
    fixture.prompt.messages.insert(
        0,
        serde_json::from_str(r#"{"role":"system","content":"start"}"#).unwrap(),
    );
    fixture.mode = Some(Json::Text("invalid".to_owned()));
    let answer = fixture.run().await.unwrap();
    let expected: Vec<ChatMessage> = serde_json::from_str(
        r#"[{"role":"system","content":"start"},{"role":"user","content":"Context:\n\na\n\n"},{"role":"user","content":"Context:\n\nb\n\n"},{"role":"user","content":"q"}]"#).unwrap();
    assert_eq!(answer.messages, expected);
    assert_eq!(
        fixture.log.model_call_details,
        JsonObject::from([(
            SEARCH_RESULTS.to_owned(),
            Json::List(vec![
                serde_json::from_str(FIRST).unwrap(),
                serde_json::from_str(SECOND).unwrap()
            ])
        )])
    );
    assert_eq!(
        fixture.log.diagnostics,
        [
            "Vector store search completed for vector_store_id=vs_a. Added context from 1 results",
            "Vector store search completed for vector_store_id=vs_b. Added context from 1 results"
        ]
    );
    let request = first.finish().unwrap();
    assert_eq!(request.line, "POST /v1/vector_stores/vs_a/search HTTP/1.1");
    assert!(request.body.contains(r#""query":"q""#));
    assert_eq!(
        second.finish().unwrap().line,
        "POST /v1/vector_stores/vs_b/search HTTP/1.1"
    );
}

#[tokio::test]
async fn retrieval_store_params_override() {
    let mut fixture = Fixture::new();
    fixture.router = Some(Vec::new());
    fixture.log.model_call_details.insert(
        "litellm_params".to_owned(),
        serde_json::from_str(r#"{"metadata":{"team":"request"}}"#).unwrap(),
    );
    let first = fixture.store("vs_a", "500 Internal Server Error", "down");
    let second = fixture.store("vs_b", "200 OK", r#"{"data":[]}"#);
    override_store(fixture.registry.as_mut().unwrap());
    let answer = fixture.run().await.unwrap();
    assert_eq!(answer.messages, fixture.prompt.messages);
    let request = first.finish().unwrap();
    assert_eq!(
        request.line,
        "POST /v1/vector_stores/vs_override/search HTTP/1.1"
    );
    assert!(request.body.contains(r#""query":"override""#));
    second.finish().unwrap();
    assert_eq!(
        fixture.router.unwrap(),
        [
            serde_json::from_str::<Json>(r#"{"team":"store"}"#).unwrap(),
            serde_json::from_str(r#"{"team":"request"}"#).unwrap()
        ]
    );
    let details = fixture.log.model_call_details;
    assert_eq!(
        details.get(SEARCH_RESULTS),
        Some(&serde_json::from_str(r#"[{"data":[]}]"#).unwrap())
    );
    assert_eq!(
        details.get(SEARCH_FAILURES),
        Some(
            &serde_json::from_str(
                r#"[{"vector_store_id":"vs_a","custom_llm_provider":"original","error":"down"}]"#
            )
            .unwrap()
        )
    );
    assert_eq!(fixture.masks.requests.len(), 1);
}

#[rstest]
#[case::annotate(None)]
#[case::invalid(Some("bad"))]
#[case::error(Some("error"))]
#[tokio::test]
async fn retrieval_failure_modes(#[case] mode: Option<&str>) {
    let mut fixture = Fixture::new();
    fixture.mode = mode.map(|name| Json::Text(name.to_owned()));
    fixture.router = Some(Vec::new());
    fixture
        .log
        .model_call_details
        .insert("litellm_params".to_owned(), Json::Bool(false));
    let first = fixture.store("vs_a", "500 Internal Server Error", "down");
    let second = fixture.store("vs_b", "200 OK", SECOND);
    let answer = fixture.run().await;
    first.finish().unwrap();
    second.finish().unwrap();
    assert_eq!(
        fixture.router.unwrap(),
        [
            Json::Object(JsonObject::new()),
            Json::Object(JsonObject::new())
        ]
    );
    assert_eq!(
        fixture.log.diagnostics.first().unwrap(),
        "Vector store search failed for vector_store_id=vs_a, continuing without its context: down"
    );
    assert_eq!(
        fixture.log.model_call_details.get(SEARCH_RESULTS),
        Some(&Json::List(vec![serde_json::from_str(SECOND).unwrap()]))
    );
    assert_eq!(
        fixture.log.model_call_details.get(SEARCH_FAILURES),
        Some(
            &serde_json::from_str(
                r#"[{"vector_store_id":"vs_a","custom_llm_provider":"openai","error":"down"}]"#
            )
            .unwrap()
        )
    );
    if mode == Some("error") {
        assert!(fixture.masks.requests.is_empty());
        assert_grounding_failure(&answer.unwrap_err());
    } else {
        let expected: Vec<ChatMessage> = serde_json::from_str(
            r#"[{"role":"user","content":"Context:\n\nb\n\n"},{"role":"user","content":"q"}]"#,
        )
        .unwrap();
        assert_eq!(answer.unwrap().messages, expected);
        assert_eq!(
            fixture.log.diagnostics.len(),
            if mode.is_none() { 2 } else { 3 }
        );
    }
}

fn assert_grounding_failure(error: &HookError<Block>) {
    assert_eq!(
        error.to_string(),
        "litellm.BadRequestError: The request could not be grounded in every configured vector store. 1 vector store search(es) failed: vs_a: down"
    );
    let HookError::Search(failure) = error else {
        panic!("expected search failure")
    };
    assert_eq!(failure.model, "gpt-4o");
    assert_eq!(failure.status, 400);
    assert_eq!(failure.kind, "invalid_request_error");
    assert_eq!(failure.param, None);
    assert_eq!(failure.code, "vector_store_search_failed");
    assert_eq!(failure.failures.len(), 1);
}

#[tokio::test]
async fn augmentation_exception_fallback() {
    let mut fixture = Fixture::new();
    fixture.mode = Some(Json::Text("error".to_owned()));
    let store = fixture.store("vs_a", "200 OK", FIRST);
    fixture.options.tools = Some(
        serde_json::from_str(r#"[{"vector_store_ids":["vs_a"],"rewrite_query":false}]"#).unwrap(),
    );
    let answer = fixture.run().await.unwrap();
    assert_eq!(answer.messages, fixture.prompt.messages);
    assert_eq!(
        answer.non_default_params,
        JsonObject::from([("keep".to_owned(), Json::Bool(true))])
    );
    assert!(
        fixture.log.diagnostics.first().unwrap().starts_with(
            r#"Error in VectorStorePreCallHook for vector_store_ids=["vs_a", "vs_b"]: "#
        )
    );
    assert!(fixture.log.model_call_details.is_empty());
    assert!(fixture.masks.requests.is_empty());
    assert!(store.finish().is_err());
}

#[rstest]
#[case::mask(false)]
#[case::block(true)]
#[tokio::test]
async fn context_guardrail_sequence(#[case] block: bool) {
    let mut fixture = Fixture::new();
    fixture.masks.enabled = true;
    fixture.masks.block = block;
    let first = fixture.store("vs_a", "200 OK", FIRST);
    let second = fixture.store("vs_b", "200 OK", SECOND);
    let answer = fixture.run().await;
    first.finish().unwrap();
    second.finish().unwrap();
    assert_eq!(
        fixture.masks.requests,
        [serde_json::from_str::<JsonObject>(r#"{"model":"gpt-4o","keep":true}"#).unwrap()]
    );
    let mut scans = vec![
        ("mask_a".to_owned(), "Context:\n\na\n\n".to_owned()),
        ("mask_b".to_owned(), "Context:\n\na\n\nmasked".to_owned()),
    ];
    if block {
        let error = answer.unwrap_err();
        assert_eq!(error.to_string(), "litellm.BadRequestError: blocked");
        assert!(matches!(
            error,
            HookError::Guardrail(Block {
                status: 400,
                kind: "guardrail_intervention",
                param: None,
                code: "guardrail_blocked"
            })
        ));
    } else {
        scans.push(("mask_a".to_owned(), "Context:\n\nb\n\n".to_owned()));
        scans.push(("mask_b".to_owned(), "Context:\n\nb\n\nmasked".to_owned()));
        let expected: Vec<ChatMessage> = serde_json::from_str(
        r#"[{"role":"user","content":"Context:\n\na\n\nmasked"},{"role":"user","content":"Context:\n\na\n\nmasked"},{"role":"user","content":"q"}]"#).unwrap();
        assert_eq!(answer.unwrap().messages, expected);
    }
    assert_eq!(fixture.masks.scans, scans);
}

fn override_store(registry: &mut VectorStoreRegistry) {
    let record = registry.stores.first_mut().unwrap();
    record.custom_llm_provider = Some("original".to_owned());
    let params = record
        .litellm_params
        .as_mut()
        .unwrap()
        .as_object_mut()
        .unwrap();
    params.insert(
        "query".to_owned(),
        serde_json::to_value("override").unwrap(),
    );
    params.insert(
        "vector_store_id".to_owned(),
        serde_json::to_value("vs_override").unwrap(),
    );
    params.insert(
        "custom_llm_provider".to_owned(),
        serde_json::to_value("openai").unwrap(),
    );
    params.insert(
        "metadata".to_owned(),
        serde_json::from_str(r#"{"team":"store"}"#).unwrap(),
    );
}
