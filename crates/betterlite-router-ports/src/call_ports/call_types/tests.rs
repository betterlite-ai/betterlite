#![cfg(test)]

mod search_walk;

use super::responses::{Launcher, ResponsesAdapter, Source, whole_response};
use super::search::SearchAdapter;
use super::vector::{Embeddings, VectorContext};
use super::{Owners, call_types, container_model};
use crate::call_ports::controls::FallbackControlsAdapter;
use crate::call_ports::deployments::{DeploymentsConfig, GenericDeploymentsAdapter};
use crate::call_ports::endpoints::EndpointModelsAdapter;
use crate::call_ports::fallbacks::BlockingFallbacksAdapter;
use crate::call_ports::fallbacks::GenericFallbacksAdapter;
use crate::call_ports::pre_call::{PreCallChecksAdapter, PreCallConfig};
use crate::call_ports::providers::GenericProvidersAdapter;
use crate::call_ports::refusal::{RefusalChecksAdapter, RefusalConfig};
use crate::completion_ports::error_classes::context;
use crate::completion_ports::prompts::UnmanagedPrompts;
use crate::completion_ports::tests::support::{
    Target, completion, cooled_walk, entry, fallbacks_adapter, parts, server_error, text,
};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallInput;
use betterlite_core::api::passthrough_call::{PassthroughBody, PassthroughReply};
use betterlite_core::api::response_id_codecs::container::build_container_id;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::HiddenParams;
use betterlite_models::decisions::Json;
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_provider::api::vector_store_contracts::config::{
    EmbeddingEntry, Params, VectorStoreEmbeddingExecutor,
};
use betterlite_provider::api::vector_store_contracts::error::VectorStoreEmbeddingError;
use betterlite_router::chat_stream_fallback::ports::{Launch, mid_stream_failure};
use betterlite_router::responses_stream_fallback::ports::FallbackLauncher as _;
use betterlite_router::responses_stream_fallback::ports::{
    FallbackResponse, FallbackStream, PrimaryStream,
};
use betterlite_router::router_core::services::{CoolingDeploymentsFuture, RouteServices};
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolParams};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericStream;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_types::ports::Search as _;
use betterlite_sdk::router_completion::RouterSettings;
use betterlite_sdk::router_generic::ports::{GenericAttempt, MessagesAttempt as _};
use secrecy::SecretString;

use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Answer, Assistants, EmbeddingFactory, Executor};
use betterlite_sdk::router_call_types::{CallRoute, RouterCallType, RouterCallTypes};
use betterlite_sdk::router_generic::ports::{
    MessagesCall, MessagesCallAnswer, MessagesEntry, MessagesEntryCall,
};
use betterlite_sdk::router_generic::{RouterGeneric, RouterGenericParts};
use betterlite_sdk::router_passthrough::ALLM_PASSTHROUGH_ROUTE;
use betterlite_sdk::router_single_calls::RouterSingleCalls;
use betterlite_transcribe::vector_store_contracts::router::VectorStoreRouter as _;
use bytes::Bytes;
use opentelemetry::Context;
use rstest::rstest;
use std::future::ready;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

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
        router: Option<Arc<RouterCallTypes>>,
    ) -> Result<Context, GenericError> {
        Ok(Context::current_with_value(VectorContext {
            router,
            embedding: Arc::new(Self),
        }))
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
        let scope = Context::current();
        let search = scope.get::<VectorContext>();
        if matches!(
            request.call_type.as_str(),
            "vector_store_search" | "avector_store_search"
        ) {
            assert!(search.unwrap().router.is_none());
        } else {
            assert!(search.is_none());
        }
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
    let walk = fallbacks_adapter(Arc::clone(&router)).config;
    let ports = services(router, &source);
    let fake: Executor = Arc::new(Fake);
    let entries: Vec<_> = RouterCallType::ALL
        .iter()
        .filter(|kind| kind.as_str() != "anthropic_messages")
        .map(|kind| (kind.as_str().to_owned(), Arc::clone(&fake)))
        .collect();
    let generic = Arc::new(RouterGeneric::new(ports.clone(), entries.clone()).unwrap());
    let owners = Owners {
        fallbacks: walk,
        assistants: Arc::new(Fake),
        embeddings: Arc::new(Fake),
    };
    call_types(source, generic, &ports, entries, owners).unwrap()
}

#[rstest]
#[case::responses("responses", CallRoute::SyncGeneric)]
#[case::generatecontent("generate_content", CallRoute::SyncGeneric)]
#[case::generatecontentstream("generate_content_stream", CallRoute::SyncGeneric)]
#[case::ocr("ocr", CallRoute::SyncGeneric)]
#[case::search("search", CallRoute::SyncGeneric)]
#[case::decisions("decisions", CallRoute::SyncGeneric)]
#[case::systemone("systemone", CallRoute::SyncGeneric)]
#[case::videogeneration("video_generation", CallRoute::SyncGeneric)]
#[case::videolist("video_list", CallRoute::SyncGeneric)]
#[case::videostatus("video_status", CallRoute::SyncGeneric)]
#[case::videocontent("video_content", CallRoute::SyncGeneric)]
#[case::videoremix("video_remix", CallRoute::SyncGeneric)]
#[case::createcontainer("create_container", CallRoute::SyncGeneric)]
#[case::listcontainers("list_containers", CallRoute::SyncGeneric)]
#[case::retrievecontainer("retrieve_container", CallRoute::SyncGeneric)]
#[case::deletecontainer("delete_container", CallRoute::SyncGeneric)]
#[case::vectorstoresearch("vector_store_search", CallRoute::SyncVectorStore)]
#[case::vectorstorecreate("vector_store_create", CallRoute::SyncVectorStore)]
#[case::vectorstoreretrieve("vector_store_retrieve", CallRoute::SyncVectorStore)]
#[case::vectorstorelist("vector_store_list", CallRoute::SyncVectorStore)]
#[case::vectorstoreupdate("vector_store_update", CallRoute::SyncVectorStore)]
#[case::vectorstoredelete("vector_store_delete", CallRoute::SyncVectorStore)]
#[case::vectorstorefilecreate("vector_store_file_create", CallRoute::SyncVectorStoreFile)]
#[case::vectorstorefilelist("vector_store_file_list", CallRoute::SyncVectorStoreFile)]
#[case::vectorstorefileretrieve("vector_store_file_retrieve", CallRoute::SyncVectorStoreFile)]
#[case::vectorstorefilecontent("vector_store_file_content", CallRoute::SyncVectorStoreFile)]
#[case::vectorstorefileupdate("vector_store_file_update", CallRoute::SyncVectorStoreFile)]
#[case::vectorstorefiledelete("vector_store_file_delete", CallRoute::SyncVectorStoreFile)]
#[case::createagent("create_agent", CallRoute::SyncManagedAgent)]
#[case::listagents("list_agents", CallRoute::SyncManagedAgent)]
#[case::getagent("get_agent", CallRoute::SyncManagedAgent)]
#[case::deleteagent("delete_agent", CallRoute::SyncManagedAgent)]
#[case::listagentversions("list_agent_versions", CallRoute::SyncManagedAgent)]
#[case::assistants("assistants", CallRoute::Assistants)]
#[case::moderation("moderation", CallRoute::Moderation)]
#[case::asearch("asearch", CallRoute::Search)]
#[case::avectorstorefilecreate("avector_store_file_create", CallRoute::VectorStoreFile)]
#[case::avectorstorefilelist("avector_store_file_list", CallRoute::VectorStoreFile)]
#[case::avectorstorefileretrieve("avector_store_file_retrieve", CallRoute::VectorStoreFile)]
#[case::avectorstorefilecontent("avector_store_file_content", CallRoute::VectorStoreFile)]
#[case::avectorstorefileupdate("avector_store_file_update", CallRoute::VectorStoreFile)]
#[case::avectorstorefiledelete("avector_store_file_delete", CallRoute::VectorStoreFile)]
#[case::aresponses("aresponses", CallRoute::ResponsesStream)]
#[case::acreaterealtimeclientsecret("acreate_realtime_client_secret", CallRoute::Generic)]
#[case::arealtimecalls("arealtime_calls", CallRoute::Generic)]
#[case::atranscriptionsession("acreate_realtime_transcription_session", CallRoute::Generic)]
#[case::afiledelete("afile_delete", CallRoute::Generic)]
#[case::afilecontent("afile_content", CallRoute::Generic)]
#[case::anthropicmessages("anthropic_messages", CallRoute::Dispatch)]
#[case::arealtime("_arealtime", CallRoute::Dispatch)]
#[case::aresponseswebsocket("_aresponses_websocket", CallRoute::Dispatch)]
#[case::acreatefinetuningjob("acreate_fine_tuning_job", CallRoute::Dispatch)]
#[case::acancelfinetuningjob("acancel_fine_tuning_job", CallRoute::Dispatch)]
#[case::alistfinetuningjobs("alist_fine_tuning_jobs", CallRoute::Dispatch)]
#[case::aretrievefinetuningjob("aretrieve_fine_tuning_job", CallRoute::Dispatch)]
#[case::alistfiles("alist_files", CallRoute::Dispatch)]
#[case::aimageedit("aimage_edit", CallRoute::Dispatch)]
#[case::ageneratecontent("agenerate_content", CallRoute::Dispatch)]
#[case::ageneratecontentstream("agenerate_content_stream", CallRoute::Dispatch)]
#[case::aocr("aocr", CallRoute::Dispatch)]
#[case::adecisions("adecisions", CallRoute::Dispatch)]
#[case::asystemone("asystemone", CallRoute::Dispatch)]
#[case::avideogeneration("avideo_generation", CallRoute::Dispatch)]
#[case::avideolist("avideo_list", CallRoute::Dispatch)]
#[case::avideostatus("avideo_status", CallRoute::Dispatch)]
#[case::avideocontent("avideo_content", CallRoute::Dispatch)]
#[case::avideoremix("avideo_remix", CallRoute::Dispatch)]
#[case::avideocreatecharacter("avideo_create_character", CallRoute::Dispatch)]
#[case::avideogetcharacter("avideo_get_character", CallRoute::Dispatch)]
#[case::avideoedit("avideo_edit", CallRoute::Dispatch)]
#[case::avideoextension("avideo_extension", CallRoute::Dispatch)]
#[case::acreateskill("acreate_skill", CallRoute::Dispatch)]
#[case::alistskills("alist_skills", CallRoute::Dispatch)]
#[case::agetskill("aget_skill", CallRoute::Dispatch)]
#[case::adeleteskill("adelete_skill", CallRoute::Dispatch)]
#[case::acreatecontainer("acreate_container", CallRoute::Container)]
#[case::alistcontainers("alist_containers", CallRoute::Container)]
#[case::aretrievecontainer("aretrieve_container", CallRoute::Container)]
#[case::adeletecontainer("adelete_container", CallRoute::Container)]
#[case::auploadcontainerfile("aupload_container_file", CallRoute::Container)]
#[case::alistcontainerfiles("alist_container_files", CallRoute::Container)]
#[case::aretrievecontainerfile("aretrieve_container_file", CallRoute::Container)]
#[case::adeletecontainerfile("adelete_container_file", CallRoute::Container)]
#[case::aretrievecontainerfilecontent("aretrieve_container_file_content", CallRoute::Container)]
#[case::allmpassthroughroute("allm_passthrough_route", CallRoute::Passthrough)]
#[case::agetresponses("aget_responses", CallRoute::ResponsesById)]
#[case::acancelresponses("acancel_responses", CallRoute::ResponsesById)]
#[case::acompactresponses("acompact_responses", CallRoute::ResponsesById)]
#[case::adeleteresponses("adelete_responses", CallRoute::ResponsesById)]
#[case::alistinputitems("alist_input_items", CallRoute::ResponsesById)]
#[case::avectorstoresearch("avector_store_search", CallRoute::VectorStore)]
#[case::avectorstorecreate("avector_store_create", CallRoute::VectorStore)]
#[case::avectorstoreretrieve("avector_store_retrieve", CallRoute::VectorStore)]
#[case::avectorstorelist("avector_store_list", CallRoute::VectorStore)]
#[case::avectorstoreupdate("avector_store_update", CallRoute::VectorStore)]
#[case::avectorstoredelete("avector_store_delete", CallRoute::VectorStore)]
#[case::acreateinteraction("acreate_interaction", CallRoute::Interactions)]
#[case::createinteraction("create_interaction", CallRoute::Interactions)]
#[case::agetinteraction("aget_interaction", CallRoute::Interactions)]
#[case::adeleteinteraction("adelete_interaction", CallRoute::Interactions)]
#[case::acancelinteraction("acancel_interaction", CallRoute::Interactions)]
#[case::acreateagent("acreate_agent", CallRoute::ManagedAgents)]
#[case::alistagents("alist_agents", CallRoute::ManagedAgents)]
#[case::agetagent("aget_agent", CallRoute::ManagedAgents)]
#[case::adeleteagent("adelete_agent", CallRoute::ManagedAgents)]
#[case::alistagentversions("alist_agent_versions", CallRoute::ManagedAgents)]
#[case::aadaptergeneratecontent("aadapter_generate_content", CallRoute::NoRoute)]
#[case::videocreatecharacter("video_create_character", CallRoute::NoRoute)]
#[case::videogetcharacter("video_get_character", CallRoute::NoRoute)]
#[case::videoedit("video_edit", CallRoute::NoRoute)]
#[case::videoextension("video_extension", CallRoute::NoRoute)]
#[case::uploadcontainerfile("upload_container_file", CallRoute::NoRoute)]
#[case::listcontainerfiles("list_container_files", CallRoute::NoRoute)]
#[case::retrievecontainerfile("retrieve_container_file", CallRoute::NoRoute)]
#[case::deletecontainerfile("delete_container_file", CallRoute::NoRoute)]
#[case::getinteraction("get_interaction", CallRoute::NoRoute)]
#[case::deleteinteraction("delete_interaction", CallRoute::NoRoute)]
#[case::cancelinteraction("cancel_interaction", CallRoute::NoRoute)]
#[tokio::test]
async fn adapter_for_each_name(#[case] name: &str, #[case] route: CallRoute) {
    let calls = table();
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

#[rstest]
#[case::known("chat", "openai/gpt-4o", true)]
#[case::unknown("unconfigured", "unconfigured", false)]
#[tokio::test]
async fn moderation_catalog(#[case] model: &str, #[case] expected: &str, #[case] selected: bool) {
    let request = RequestMap::from([("model".to_owned(), text(model))]);
    let result = table().call("moderation", request).await.unwrap();
    let GenericOutcome::Json(Json::Object(args)) = result else {
        panic!("no moderation answer")
    };
    assert!(args.contains_key("litellm_trace_id"));
    assert_eq!(args.contains_key("model_info"), selected);
    assert_eq!(args["model"], text(expected));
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
    assert_eq!(args["container_id"], text("raw"));
    assert_eq!(args["custom_llm_provider"], text("other"));
    assert_eq!(container_model(&mut args).as_deref(), Some("forwarded"));
    assert_eq!(args["container_id"], text("raw"));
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
        let frame = self.0.take();
        if frame.as_deref() == Some(b"interrupted".as_slice()) {
            let failure =
                mid_stream_failure(server_error(), String::from("partial"), false, "chat", None);
            return Err(GenericError::from(failure.class));
        }
        Ok(frame)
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

#[rstest]
#[case::consume(false)]
#[case::close_before_read(true)]
#[tokio::test]
async fn responses_stream(#[case] close_early: bool) {
    let calls = table();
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

fn response_adapter() -> ResponsesAdapter {
    let input = parts(vec![entry("chat", "dep", "openai/gpt-4o")]);
    let router = Arc::new(ProxyRouter::build(input).unwrap());
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let ports = services(Arc::clone(&router), &source);
    ResponsesAdapter {
        source: Arc::clone(&source),
        generic: Arc::new(RouterGeneric::new(ports.clone(), Vec::new()).unwrap()),
        settings: Arc::clone(&ports.completion.settings),
        fallbacks: Arc::new(GenericFallbacksAdapter {
            source,
            config: fallbacks_adapter(router).config,
        }),
    }
}

#[derive(Default)]
struct Hops(Mutex<Vec<RequestMap>>);
#[async_trait]
impl GenericAttempt for Hops {
    async fn call(&self, request: RequestMap) -> Answer {
        self.0.lock().unwrap().push(request);
        Ok(GenericOutcome::Stream(Box::new(Feed(Some(EVENT.to_vec())))))
    }
}

#[rstest]
#[case::first_hop(r#"{"model":"chat","metadata":{}}"#, false, Some(1))]
#[case::nested_hop(
    r#"{"model":"chat","metadata":{},"fallback_depth":1,"max_fallbacks":3}"#,
    false,
    Some(2)
)]
#[case::depth_limit(
    r#"{"model":"chat","fallback_depth":1,"max_fallbacks":1}"#,
    false,
    None
)]
#[case::disabled(r#"{"model":"chat"}"#, true, None)]
#[tokio::test]
async fn responses_launch(
    #[case] kwargs: &str,
    #[case] disable_fallbacks: bool,
    #[case] depth: Option<i64>,
) {
    let hops = Arc::new(Hops::default());
    let mut launcher = Launcher {
        plain: Arc::<Hops>::clone(&hops),
        adapter: response_adapter(),
    };
    let launch = Launch {
        failure: plain_error("primary"),
        kwargs: serde_json::from_str(kwargs).unwrap(),
        model_group: String::from("chat"),
        fallbacks: serde_json::from_str(r#"[{"chat":["backup"]}]"#).unwrap(),
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        disable_fallbacks,
    };
    let outcome = launcher.launch(launch).await;
    let Some(expected) = depth else {
        let Err(stopped) = outcome else {
            panic!("a stopped walk ran a fallback")
        };
        assert_eq!(stopped.class, plain_error("primary"));
        assert!(hops.0.lock().unwrap().is_empty());
        return;
    };
    let FallbackResponse::Stream(mut backup) = outcome.unwrap() else {
        panic!("missing backup")
    };
    assert!(backup.next_item().await.unwrap().is_some());
    let sent = hops.0.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["model"], text("backup"));
    let hop_depth = Json::Number(serde_json::Number::from(expected));
    assert_eq!(sent[0]["fallback_depth"], hop_depth);
    let Json::Object(metadata) = &sent[0]["metadata"] else {
        panic!("no hop metadata")
    };
    assert_eq!(metadata["original_model_group"], text("chat"));
    assert_eq!(metadata["attempted_fallbacks"], hop_depth);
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
    assert!(fields.contains_key("litellm_trace_id"));
}

struct Interrupted;
#[async_trait]
impl GenericAttempt for Interrupted {
    async fn call(&self, request: RequestMap) -> Answer {
        assert!(!request.contains_key("_mid_stream_fallback_controls"));
        let frame = match &request["model"] {
            Json::Text(group) if group == "a" => {
                assert_eq!(request["input"], text("hello"));
                b"interrupted".to_vec()
            }
            Json::Text(group) if group == "b" => {
                let Json::List(items) = &request["input"] else {
                    panic!("no continuation")
                };
                assert_eq!(items.len(), 3);
                b"interrupted".to_vec()
            }
            Json::Text(group) if group == "c" => {
                let Json::List(items) = &request["input"] else {
                    panic!("no continuation")
                };
                assert_eq!(items.len(), 5);
                assert_eq!(items[2], items[4]);
                EVENT.to_vec()
            }
            other => panic!("unexpected group {other:?}"),
        };
        Ok(GenericOutcome::Stream(Box::new(Feed(Some(frame)))))
    }
}

#[tokio::test]
async fn responses_resume_after_two_stream_failures() {
    let request = serde_json::from_str(
        r#"{
        "input":"hello","model":"a","stream":true,
        "_mid_stream_fallback_controls":{"num_retries":0,"fallbacks":[{"a":["b","c"]}]}
    }"#,
    )
    .unwrap();
    let result = response_adapter()
        .attempt(request, Arc::new(Interrupted))
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = result else {
        panic!("missing stream")
    };
    assert_eq!(stream.next_chunk().await.unwrap().as_deref(), Some(EVENT));
    assert!(stream.next_chunk().await.unwrap().is_none());
}

#[derive(Default)]
struct RetryTool(Mutex<Vec<GenericRequest>>, Option<ErrorClass>);

#[async_trait]
impl GenericCallExecutor for RetryTool {
    async fn call(&self, request: GenericRequest) -> Answer {
        let mut attempts = self.0.lock().unwrap();
        let result = if attempts.is_empty() {
            Err(GenericError::from(
                self.1.clone().unwrap_or_else(server_error),
            ))
        } else {
            Ok(GenericOutcome::Json(Json::Object(request.args.clone())))
        };
        attempts.push(request);
        result
    }
}

fn search_adapter() -> SearchAdapter {
    let mut inputs = parts(Vec::new());
    for (name, selected) in [("web", "primary"), ("docs", "secondary")] {
        inputs.search_tools.push(SearchToolEntry {
            search_tool_id: None,
            search_tool_name: Some(name.to_owned()),
            search_tool_info: None,
            litellm_params: SearchToolParams {
                search_provider: Some(selected.to_owned()),
                api_base: Some(String::from("https://search.example")),
                api_key: Some(SecretString::from("tool-key")),
                extra: RequestMap::new(),
            },
        });
    }
    let router = Arc::new(ProxyRouter::build(inputs).unwrap());
    SearchAdapter {
        walk: fallbacks_adapter(router),
        settings: Arc::new(RouterSettings::default()),
    }
}

fn assert_search_attempt(attempt: &GenericRequest, provider: &str) {
    assert_eq!(attempt.call_type, "asearch");
    assert_eq!(attempt.args["search_provider"], text(provider));
    assert!(!attempt.args.contains_key("model"));
    assert_eq!(attempt.args["api_key"], text("tool-key"));
    assert_eq!(attempt.args["api_base"], text("https://search.example"));
}

#[rstest]
#[case::retry(r#"{"model":"web"}"#, Some("primary"))]
#[case::fallback(
    r#"{"model":"web","num_retries":0,"fallbacks":[{"web":["docs"]}]}"#,
    Some("secondary")
)]
#[case::flat(
    r#"{"model":"web","num_retries":0,"fallbacks":["docs","unknown"]}"#,
    Some("secondary")
)]
#[case::disabled(
    r#"{"model":"web","num_retries":0,"fallbacks":[{"web":["docs"]}],"disable_fallbacks":true}"#,
    None
)]
#[tokio::test]
async fn search_without_model_deployments(#[case] args: &str, #[case] provider: Option<&str>) {
    let adapter = search_adapter();
    let tool = Arc::new(RetryTool::default());
    let request = GenericRequest {
        call_type: String::from("asearch"),
        args: serde_json::from_str(args).unwrap(),
    };
    let executor = Arc::clone(&tool);
    let outcome = adapter.search(request, executor).await;
    let attempts = tool.0.lock().unwrap();
    assert_search_attempt(&attempts[0], "primary");
    if let Some(expected) = provider {
        assert_eq!(attempts.len(), 2);
        assert_search_attempt(&attempts[1], expected);
        let GenericOutcome::Json(Json::Object(answer)) = outcome.unwrap() else {
            panic!("no search result")
        };
        assert_eq!(answer["search_provider"], text(expected));
    } else {
        assert_eq!(attempts.len(), 1);
        let Err(error) = outcome else {
            panic!("fallback ran")
        };
        assert!(error.to_string().contains("deployment is down"));
    }
}

#[tokio::test]
async fn search_rejects_malformed_fallbacks() {
    let request = GenericRequest {
        call_type: String::from("asearch"),
        args: serde_json::from_str(r#"{"model":"web","fallbacks":"docs"}"#).unwrap(),
    };
    let Err(error) = search_adapter().search(request, Arc::new(Fake)).await else {
        panic!("malformed fallbacks reached the search tool")
    };
    assert!(error.to_string().contains("fallbacks"));
}

#[rstest]
#[case::window_absent("context_window_fallbacks", None, true)]
#[case::policy_absent("content_policy_fallbacks", None, true)]
#[case::window_null("context_window_fallbacks", Some("null"), true)]
#[case::policy_null("content_policy_fallbacks", Some("null"), true)]
#[case::window_empty("context_window_fallbacks", Some("[]"), false)]
#[case::policy_empty("content_policy_fallbacks", Some("[]"), false)]
#[case::window_unmatched("context_window_fallbacks", Some(r#"[{"other":["docs"]}]"#), false)]
#[case::policy_unmatched("content_policy_fallbacks", Some(r#"[{"other":["docs"]}]"#), false)]
#[case::window_match("context_window_fallbacks", Some(r#"[{"web":["docs"]}]"#), true)]
#[case::policy_match("content_policy_fallbacks", Some(r#"[{"web":["docs"]}]"#), true)]
#[tokio::test]
async fn search_category_fallbacks(
    #[case] field: &str,
    #[case] chain: Option<&str>,
    #[case] succeeds: bool,
) {
    let details = Box::new(ResponseDetails::from(context(
        String::from("blocked"),
        None,
        None,
    )));
    let class = if field == "context_window_fallbacks" {
        ErrorClass::ContextWindowExceeded(details)
    } else {
        ErrorClass::ContentPolicyViolation(details)
    };
    let mut args: RequestMap =
        serde_json::from_str(r#"{"model":"web","num_retries":0,"fallbacks":[{"web":["docs"]}]}"#)
            .unwrap();
    if let Some(value) = chain {
        args.insert(field.to_owned(), serde_json::from_str(value).unwrap());
    }
    let tool = Arc::new(RetryTool(Mutex::new(Vec::new()), Some(class)));
    let executor = Arc::clone(&tool);
    let request = GenericRequest {
        call_type: String::from("asearch"),
        args,
    };
    let outcome = search_adapter().search(request, executor).await;
    let attempts = tool.0.lock().unwrap();
    assert_search_attempt(&attempts[0], "primary");
    if succeeds {
        outcome.unwrap();
        assert_eq!(attempts.len(), 2);
        assert_search_attempt(&attempts[1], "secondary");
    } else {
        assert_eq!(attempts.len(), 1);
        let Err(error) = outcome else {
            panic!("ordinary fallback ran")
        };
        assert!(error.to_string().contains("blocked"));
    }
}

#[derive(Default)]
struct RetryChecks(Mutex<Vec<Vec<String>>>);

impl RouteServices for RetryChecks {
    fn cooling_deployments<'read>(
        &'read self,
        model_ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        self.0.lock().unwrap().push(model_ids.to_vec());
        Box::pin(ready(Vec::new()))
    }
}

#[derive(Default)]
struct RetryBackup(AtomicBool);

#[async_trait]
impl GenericAttempt for RetryBackup {
    async fn call(&self, request: RequestMap) -> Answer {
        assert_eq!(request["model"], text("backup"));
        if !self.0.swap(true, Ordering::Relaxed) {
            return Err(GenericError::from(server_error()));
        }
        Ok(GenericOutcome::Stream(Box::new(Feed(Some(EVENT.to_vec())))))
    }
}

#[tokio::test]
async fn responses_resume_retries_only_the_target() {
    let inputs = parts(vec![
        entry("chat", "primary-id", "openai/gpt-4o"),
        entry("backup", "backup-id", "openai/gpt-4o-mini"),
    ]);
    let router = Arc::new(ProxyRouter::build(inputs).unwrap());
    let checks = Arc::new(RetryChecks::default());
    let services = Arc::clone(&checks);
    let walk = cooled_walk(router, services);
    let mut adapter = response_adapter();
    adapter.source = Arc::clone(&walk.source);
    adapter.fallbacks = Arc::new(GenericFallbacksAdapter {
        source: walk.source,
        config: walk.config,
    });
    let mut launcher = Launcher {
        plain: Arc::new(RetryBackup::default()),
        adapter,
    };
    let failure = mid_stream_failure(server_error(), String::from("partial"), false, "chat", None);
    let launch = Launch {
        failure: failure.class,
        kwargs: RequestMap::from([("model".to_owned(), text("chat"))]),
        model_group: String::from("chat"),
        fallbacks: serde_json::from_str(r#"[{"chat":["backup"]}]"#).unwrap(),
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        disable_fallbacks: false,
    };
    let FallbackResponse::Stream(mut backup) = launcher.launch(launch).await.unwrap() else {
        panic!("missing backup")
    };
    assert!(backup.next_item().await.unwrap().is_some());
    assert_eq!(*checks.0.lock().unwrap(), [vec![String::from("backup-id")]]);
}
