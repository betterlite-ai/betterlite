#![cfg(test)]

use super::responses::{Launcher, Source, whole_response};
use super::vector::Embeddings;
use super::{Owners, call_types, container_model};
use crate::call_ports::controls::FallbackControlsAdapter;
use crate::call_ports::deployments::{DeploymentsConfig, GenericDeploymentsAdapter};
use crate::call_ports::endpoints::EndpointModelsAdapter;
use crate::call_ports::fallbacks::BlockingFallbacksAdapter;
use crate::call_ports::fallbacks::GenericFallbacksAdapter;
use crate::call_ports::pre_call::{PreCallChecksAdapter, PreCallConfig};
use crate::call_ports::providers::GenericProvidersAdapter;
use crate::call_ports::refusal::{RefusalChecksAdapter, RefusalConfig};
use crate::completion_ports::prompts::UnmanagedPrompts;
use crate::completion_ports::tests::support::{
    Target, completion, entry, fallbacks_adapter, parts, text,
};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallInput;
use betterlite_core::api::passthrough_call::{PassthroughBody, PassthroughReply};
use betterlite_core::api::response_id_codecs::container::build_container_id;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::HiddenParams;
use betterlite_models::decisions::Json;
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_provider::api::vector_store_contracts::config::{
    EmbeddingEntry, Params, VectorStoreEmbeddingExecutor,
};
use betterlite_provider::api::vector_store_contracts::error::VectorStoreEmbeddingError;
use betterlite_router::chat_stream_fallback::ports::Launch;
use betterlite_router::responses_stream_fallback::ports::FallbackLauncher as _;
use betterlite_router::responses_stream_fallback::ports::{
    FallbackResponse, FallbackStream, PrimaryStream,
};
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolParams};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericStream;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_generic::ports::GenericAttempt;

use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Answer, Assistants, EmbeddingFactory, Executor};
use betterlite_sdk::router_call_types::{CallRoute, RouterCallType, RouterCallTypes, route_for};
use betterlite_sdk::router_generic::ports::{
    MessagesCall, MessagesCallAnswer, MessagesEntry, MessagesEntryCall,
};
use betterlite_sdk::router_generic::{RouterGeneric, RouterGenericParts};
use betterlite_sdk::router_passthrough::ALLM_PASSTHROUGH_ROUTE;
use betterlite_sdk::router_single_calls::RouterSingleCalls;
use betterlite_transcribe::vector_store_contracts::router::VectorStoreRouter as _;
use bytes::Bytes;
use std::sync::Arc;

struct Fake;
#[async_trait]
impl MessagesCall for Fake {
    async fn call(
        &self,
        _input: MessagesNativeCallInput,
    ) -> Result<MessagesCallAnswer, ErrorClass> {
        panic!("messages must use the entry")
    }
}
#[async_trait]
impl MessagesEntry for Fake {
    async fn with_streaming_fallbacks(&self, call: MessagesEntryCall<'_>) -> Answer {
        Ok(GenericOutcome::Json(text(call.call_type)))
    }
}
#[async_trait]
impl Assistants for Fake {
    async fn assistants(&self, request: GenericRequest) -> Answer {
        assert_eq!(request.args["client"], text("caller"));
        Ok(GenericOutcome::Json(text("assistants branch")))
    }
}
impl EmbeddingFactory for Fake {
    fn build(
        &self,
        _request: &RequestMap,
    ) -> Result<Arc<dyn VectorStoreEmbeddingExecutor>, GenericError> {
        Ok(Arc::new(Self))
    }
}
#[async_trait]
impl VectorStoreEmbeddingExecutor for Fake {
    async fn embed(
        &self,
        _entry: EmbeddingEntry,
        _model: &str,
        _query: &str,
        _configuration: &Params,
    ) -> Result<EmbeddingResponse, VectorStoreEmbeddingError> {
        panic!("the provider fake does not need embeddings")
    }
}

#[async_trait]
impl GenericCallExecutor for Fake {
    async fn call(&self, mut request: GenericRequest) -> Answer {
        if request.call_type == "aresponses"
            && request.args.get("stream") == Some(&Json::Bool(true))
        {
            return Ok(GenericOutcome::Stream(Box::new(Feed(Some(EVENT.to_vec())))));
        }
        if request.call_type == ALLM_PASSTHROUGH_ROUTE {
            assert_eq!(request.args["client"], text("caller"));
            assert_eq!(request.args["model"], text("unconfigured"));
            return Ok(GenericOutcome::Http(PassthroughReply {
                status: 207,
                headers: Vec::new(),
                body: PassthroughBody::Full(Box::new(Bytes::new())),
            }));
        }
        request
            .args
            .insert("called".to_owned(), Json::Text(request.call_type));
        Ok(GenericOutcome::Json(Json::Object(request.args)))
    }
}

fn services(router: Arc<ProxyRouter>, source: &Arc<dyn RouterSource>) -> RouterGenericParts {
    let walk = fallbacks_adapter(Arc::clone(&router));
    let config = Arc::clone(&walk.config);
    RouterGenericParts {
        completion: completion(
            router,
            Arc::new(Target::default()),
            Arc::new(walk),
            Arc::new(UnmanagedPrompts),
        ),
        fallbacks: Arc::new(GenericFallbacksAdapter {
            source: Arc::clone(source),
            config,
        }),
        deployments: Arc::new(GenericDeploymentsAdapter {
            source: Arc::clone(source),
            config: Arc::new(DeploymentsConfig::default()),
        }),
        providers: Arc::new(GenericProvidersAdapter {
            source: Arc::clone(source),
        }),
        endpoints: Arc::new(EndpointModelsAdapter {
            source: Arc::clone(source),
        }),
        controls: Arc::new(FallbackControlsAdapter {
            source: Arc::clone(source),
        }),
        refusal: Arc::new(RefusalChecksAdapter {
            source: Arc::clone(source),
            config: Arc::new(RefusalConfig::default()),
        }),
        messages: Arc::new(Fake),
        entry: Arc::new(Fake),
    }
}
fn table() -> Arc<RouterCallTypes> {
    let mut inputs = parts(vec![entry("chat", "dep", "openai/gpt-4o")]);
    inputs.search_tools.push(SearchToolEntry {
        search_tool_id: None,
        search_tool_name: Some(String::from("chat")),
        search_tool_info: None,
        litellm_params: SearchToolParams {
            search_provider: Some(String::from("test-search")),
            api_base: None,
            api_key: None,
            extra: RequestMap::new(),
        },
    });
    let router = Arc::new(ProxyRouter::build(inputs).unwrap());
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let ports = services(router, &source);
    let fake: Executor = Arc::new(Fake);
    let entries: Vec<_> = RouterCallType::ALL
        .iter()
        .filter(|kind| kind.as_str() != "anthropic_messages")
        .map(|kind| (kind.as_str().to_owned(), Arc::clone(&fake)))
        .collect();
    let generic = Arc::new(RouterGeneric::new(ports.clone(), entries.clone()).unwrap());
    let owners = Owners {
        assistants: Arc::new(Fake),
        embeddings: Arc::new(Fake),
    };
    call_types(source, generic, &ports, entries, owners).unwrap()
}

#[tokio::test]
async fn adapter_for_each_name() {
    let calls = table();
    for &kind in RouterCallType::ALL {
        let name = kind.as_str();
        let route = route_for(kind);
        let model = if route == CallRoute::Passthrough {
            "unconfigured"
        } else {
            "chat"
        };
        let request = RequestMap::from([
            ("model".to_owned(), text(model)),
            ("client".to_owned(), text("caller")),
        ]);
        let answer = calls
            .call(name, request)
            .await
            .unwrap_or_else(|error| panic!("{name} failed with {error}"));
        assert_answer(name, route, answer);
    }
}
fn assert_answer(name: &str, route: CallRoute, answer: GenericOutcome) {
    match answer {
        GenericOutcome::Http(reply) => {
            assert_eq!(route, CallRoute::Passthrough);
            assert_eq!(reply.status, 207);
        }
        GenericOutcome::Json(Json::Null) => assert_eq!(route, CallRoute::NoRoute),
        GenericOutcome::Json(Json::Text(branch)) => {
            assert_eq!(
                branch,
                if route == CallRoute::Assistants {
                    "assistants branch"
                } else {
                    "anthropic_messages"
                }
            );
        }
        GenericOutcome::Json(Json::Object(args)) => assert_forwarded(name, route, &args),
        GenericOutcome::Json(Json::Number(_) | Json::List(_) | Json::Bool(_))
        | GenericOutcome::Stream(_)
        | GenericOutcome::Bytes(_) => panic!("wrong answer form"),
    }
}

fn assert_forwarded(name: &str, route: CallRoute, args: &RequestMap) {
    assert_eq!(args["called"], text(name));
    assert_eq!(
        args.contains_key("client"),
        matches!(route, CallRoute::Generic | CallRoute::SyncVectorStoreFile)
    );
    match route {
        CallRoute::Search => assert_eq!(args["search_provider"], text("test-search")),
        CallRoute::SyncManagedAgent | CallRoute::ManagedAgents | CallRoute::SyncVectorStoreFile => {
            assert_eq!(args["model"], text("chat"));
        }
        CallRoute::NoRoute | CallRoute::Assistants | CallRoute::Passthrough => {
            panic!("unexpected provider call")
        }
        CallRoute::SyncGeneric
        | CallRoute::SyncVectorStore
        | CallRoute::Moderation
        | CallRoute::Generic
        | CallRoute::Dispatch
        | CallRoute::VectorStore
        | CallRoute::VectorStoreFile
        | CallRoute::Container
        | CallRoute::ResponsesStream
        | CallRoute::ResponsesById
        | CallRoute::Interactions => assert_eq!(args["model"], text("openai/gpt-4o")),
    }
}
#[tokio::test]
async fn container_decodes_before_call() {
    let id = build_container_id(Some("azure"), None, "raw");
    let request = RequestMap::from([
        ("container_id".to_owned(), text(&id)),
        ("custom_llm_provider".to_owned(), text("openai")),
    ]);
    let result = table().call("aretrieve_container", request).await.unwrap();
    let GenericOutcome::Json(Json::Object(args)) = result else {
        panic!("no container")
    };
    assert_eq!(args["container_id"], text("raw"));
    assert_eq!(args["custom_llm_provider"], text("azure"));
}

#[tokio::test]
async fn moderation_catalog() {
    let calls = table();
    for model in ["chat", "unconfigured"] {
        let request = RequestMap::from([("model".to_owned(), text(model))]);
        let result = calls.call("moderation", request).await.unwrap();
        let GenericOutcome::Json(Json::Object(args)) = result else {
            panic!("no moderation answer")
        };
        assert!(args.contains_key("litellm_trace_id"));
        if model == "chat" {
            assert!(args.contains_key("model_info"));
            assert_eq!(args["model"], text("openai/gpt-4o"));
        } else {
            assert!(!args.contains_key("model_info"));
            assert_eq!(args["model"], text(model));
        }
    }
}

#[test]
fn container_model_precedence() {
    let id = build_container_id(Some("azure"), Some("dep"), "raw");
    let mut args = RequestMap::from([
        ("container_id".to_owned(), text(&id)),
        ("custom_llm_provider".to_owned(), text("other")),
        ("model_id".to_owned(), text(" forwarded ")),
    ]);
    assert_eq!(container_model(&mut args).as_deref(), Some("dep"));
    assert_eq!(args["custom_llm_provider"], text("other"));
    assert_eq!(container_model(&mut args).as_deref(), Some("forwarded"));
    args.insert("model_id".to_owned(), text(" "));
    assert_eq!(container_model(&mut args), None);
}

#[tokio::test]
async fn embedding_catalog() {
    let input = parts(vec![entry("chat", "dep", "openai/gpt-4o")]);
    let router = Arc::new(ProxyRouter::build(input).unwrap());
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let config = Arc::clone(&fallbacks_adapter(Arc::clone(&router)).config);
    let checks = Arc::new(PreCallChecksAdapter {
        source: Arc::clone(&source),
        config: Arc::new(PreCallConfig::default()),
    });
    let blocking = Arc::new(BlockingFallbacksAdapter {
        source: Arc::clone(&source),
        config,
    });
    let chat = services(router, &source).completion;
    let single = RouterSingleCalls::new(chat, blocking, checks, Vec::new()).unwrap();
    let adapter = Embeddings {
        source,
        single: Arc::new(single),
    };
    assert_eq!(
        adapter.resolved_litellm_models("chat", None),
        ["openai/gpt-4o"]
    );
    let served = adapter.model_list();
    assert_eq!(served[0].model_name, "chat");
    assert_eq!(
        served[0].litellm_params.model.as_deref(),
        Some("openai/gpt-4o")
    );
    let failure = adapter
        .embedding(EmbeddingEntry::Aembedding, "chat", &[], Params::new())
        .await
        .unwrap_err();
    assert!(failure.message.contains("aembedding"));
}

const EVENT: &[u8] = br#"{"type":"probe"}"#;
struct Feed(Option<Vec<u8>>);

#[async_trait]
impl GenericStream for Feed {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        Ok(self.0.take())
    }
    async fn close(&mut self) {
        self.0 = None;
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        Some(vec![serde_json::from_str(r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"chat","choices":[]}"#).unwrap()])
    }
    fn messages(&self) -> Option<Vec<Json>> {
        Some(Vec::new())
    }
    fn model(&self) -> Option<String> {
        Some(String::from("chat"))
    }
    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::from([("tag".to_owned(), text("primary"))])
    }
    fn has_buffered_provider_output(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn responses_source() {
    let mut source = Source(Box::new(Feed(Some(EVENT.to_vec()))));
    assert_eq!(source.collected_chunks()[0].id, "c");
    assert!(source.completed_response().is_none());
    assert_eq!(source.hidden_params()["tag"], text("primary"));
    let item = FallbackStream::next_item(&mut source)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(item.hidden.unwrap()["tag"], text("primary"));
    assert!(
        PrimaryStream::next_item(&mut source)
            .await
            .unwrap()
            .is_none()
    );
    let mut invalid = Source(Box::new(Feed(Some(Vec::new()))));
    let Err(error) = PrimaryStream::next_item(&mut invalid).await else {
        panic!("accepted malformed event")
    };
    assert!(class_message(&error.class).contains("EOF"));
}

#[tokio::test]
async fn responses_close() {
    let mut primary = Source(Box::new(Feed(Some(EVENT.to_vec()))));
    PrimaryStream::close(&mut primary).await;
    assert!(
        PrimaryStream::next_item(&mut primary)
            .await
            .unwrap()
            .is_none()
    );
    let mut fallback = Source(Box::new(Feed(Some(EVENT.to_vec()))));
    FallbackStream::close(&mut fallback).await;
    assert!(
        FallbackStream::next_item(&mut fallback)
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn responses_whole() {
    let body = serde_json::from_str(
        r#"{"id":"response","created_at":1,"output":[],"_hidden_params":{"tag":"ok"}}"#,
    )
    .unwrap();
    let FallbackResponse::NonStreaming {
        response,
        hidden_params,
    } = whole_response(body).unwrap()
    else {
        panic!("unexpected stream")
    };
    assert_eq!(response.id, "response");
    assert_eq!(hidden_params["tag"], text("ok"));
}

#[tokio::test]
async fn responses_stream() {
    let calls = table();
    for close_early in [false, true] {
        let args = RequestMap::from([
            ("model".to_owned(), text("chat")),
            ("stream".to_owned(), Json::Bool(true)),
        ]);
        let result = calls.call("aresponses", args).await.unwrap();
        let GenericOutcome::Stream(mut stream) = result else {
            panic!("missing stream")
        };
        assert_eq!(stream.model().as_deref(), Some("chat"));
        assert_eq!(stream.hidden_params()["tag"], text("primary"));
        assert!(!stream.has_buffered_provider_output());
        assert_eq!(stream.chunks(), None);
        assert_eq!(stream.messages(), None);
        if !close_early {
            assert_eq!(stream.next_chunk().await.unwrap().as_deref(), Some(EVENT));
        }
        stream.close().await;
        assert!(stream.next_chunk().await.unwrap().is_none());
    }
}

struct Backup;
#[async_trait]
impl GenericAttempt for Backup {
    async fn call(&self, request: RequestMap) -> Answer {
        assert_eq!(request["model"], text("chat"));
        Ok(GenericOutcome::Stream(Box::new(Feed(Some(EVENT.to_vec())))))
    }
}

#[tokio::test]
async fn responses_launch() {
    let input = parts(vec![entry("chat", "dep", "openai/gpt-4o")]);
    let router = Arc::new(ProxyRouter::build(input).unwrap());
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let mut launcher = Launcher {
        plain: Arc::new(Backup),
        fallbacks: services(router, &source).fallbacks,
    };
    let mut launch = Launch {
        failure: plain_error("primary"),
        kwargs: RequestMap::from([("model".to_owned(), text("chat"))]),
        model_group: String::from("chat"),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        disable_fallbacks: true,
    };
    let Err(stopped) = launcher.launch(launch.clone()).await else {
        panic!("disabled fallback ran")
    };
    assert_eq!(stopped.class, launch.failure);
    launch.disable_fallbacks = false;
    let FallbackResponse::Stream(mut backup) = launcher.launch(launch).await.unwrap() else {
        panic!("missing backup")
    };
    assert!(backup.next_item().await.unwrap().is_some());
}

#[tokio::test]
async fn search_name_precedes_model() {
    let calls = table();
    let mut args = RequestMap::from([
        ("model".to_owned(), text("other")),
        ("search_tool_name".to_owned(), text("chat")),
    ]);
    let result = calls.call("asearch", args.clone()).await.unwrap();
    let GenericOutcome::Json(Json::Object(fields)) = result else {
        panic!("missing search result")
    };
    assert_eq!(fields["search_provider"], text("test-search"));
    args.insert("search_tool_name".to_owned(), text(""));
    let Err(error) = calls.call("asearch", args).await else {
        panic!("empty name accepted")
    };
    assert!(error.to_string().contains("search_tool_name or model"));
}

#[tokio::test]
async fn container_creation_passes_through_unknown_model() {
    let args = RequestMap::from([("model".to_owned(), text("unconfigured"))]);
    let result = table().call("acreate_container", args).await.unwrap();
    let GenericOutcome::Json(Json::Object(fields)) = result else {
        panic!("missing container")
    };
    assert_eq!(fields["model"], text("unconfigured"));
    assert_eq!(fields["called"], text("acreate_container"));
}
