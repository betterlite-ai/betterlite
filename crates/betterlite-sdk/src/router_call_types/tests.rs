#![cfg(test)]

use super::ports::{Answer, VectorContext};
use super::{
    Assistants, CallRoute, Container, EmbeddingFactory, Engine, Moderation, Responses,
    RouterCallType, RouterCallTypes, Search, route_for,
};
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::executors::GenericExecutors;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::types::Deployment;
use async_trait::async_trait;
use betterlite_core::api::response_id_codecs::response::build_response_id;
use betterlite_models::decisions::Json;
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_provider::api::vector_store_contracts::config::{
    EmbeddingEntry, Params, VectorStoreEmbeddingExecutor,
};
use betterlite_provider::api::vector_store_contracts::error::VectorStoreEmbeddingError;
use opentelemetry::Context;
use rstest::rstest;
use std::sync::{Arc, Mutex};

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
fn table_routes(#[case] name: &str, #[case] expected: CallRoute) {
    let kind = RouterCallType::from_name(name).unwrap();
    assert_eq!(kind.as_str(), name);
    assert_eq!(route_for(kind), expected);
}

#[derive(Default)]
struct Fake(Mutex<Vec<String>>);

#[async_trait]
impl GenericCallExecutor for Fake {
    async fn call(&self, mut request: GenericRequest) -> Answer {
        self.0.lock().unwrap().push(request.call_type);
        if let Some(search) = Context::current().get::<VectorContext>() {
            request
                .args
                .insert("direct".to_owned(), Json::Bool(search.router.is_some()));
        }
        if request.args.contains_key("fail") {
            return Err(GenericError::from(plain_error("failure")));
        }
        Ok(GenericOutcome::Json(Json::Object(request.args)))
    }
}
#[async_trait]
impl Engine for Fake {
    async fn dispatch(&self, request: GenericRequest) -> Answer {
        self.0.lock().unwrap().push("dispatch".to_owned());
        self.call(request).await
    }
    async fn passthrough(&self, request: GenericRequest) -> Answer {
        self.0.lock().unwrap().push("passthrough".to_owned());
        self.call(request).await
    }
    async fn routed(
        &self,
        request: GenericRequest,
        executor: Arc<dyn GenericCallExecutor>,
        blocking: bool,
    ) -> Answer {
        self.0.lock().unwrap().push(format!("routed {blocking}"));
        executor.call(request).await
    }
}
#[async_trait]
impl Assistants for Fake {
    async fn assistants(&self, request: GenericRequest) -> Answer {
        self.0.lock().unwrap().push("assistants branch".to_owned());
        self.call(request).await
    }
}
#[async_trait]
impl Container for Fake {
    async fn container(
        &self,
        request: GenericRequest,
        executor: Arc<dyn GenericCallExecutor>,
    ) -> Answer {
        self.0.lock().unwrap().push("containers".to_owned());
        executor.call(request).await
    }
}
#[async_trait]
impl Search for Fake {
    async fn search(
        &self,
        request: GenericRequest,
        executor: Arc<dyn GenericCallExecutor>,
    ) -> Answer {
        self.0.lock().unwrap().push("search".to_owned());
        executor.call(request).await
    }
}
#[async_trait]
impl Responses for Fake {
    async fn responses(
        &self,
        request: GenericRequest,
        executor: Arc<dyn GenericCallExecutor>,
    ) -> Answer {
        self.0.lock().unwrap().push("stream".to_owned());
        executor.call(request).await
    }
}

#[async_trait]
impl Moderation for Fake {
    fn before(&self, model: &str, request: &mut RequestMap) -> Result<(), GenericError> {
        self.0.lock().unwrap().push(format!("before {model}"));
        request.insert("before".to_owned(), Json::Bool(true));
        Ok(())
    }
    fn known(&self, model: &str) -> Result<bool, GenericError> {
        self.0.lock().unwrap().push(format!("known {model}"));
        Ok(model == "group")
    }
    async fn select(&self, model: &str, request: &RequestMap) -> Result<Deployment, GenericError> {
        assert_eq!(request["before"], Json::Bool(true));
        self.0.lock().unwrap().push(format!("select {model}"));
        Ok(Deployment {
            model_name: model.to_owned(),
            litellm_params: serde_json::from_str(
                r#"{"model":"provider/actual","priority":"params"}"#,
            )
            .unwrap(),
            model_info: RequestMap::new(),
        })
    }
    fn update(
        &self,
        deployment: &Deployment,
        request: &mut RequestMap,
    ) -> Result<(), GenericError> {
        assert_eq!(request["model"], deployment.litellm_params["model"]);
        self.0.lock().unwrap().push("update".to_owned());
        request.insert("priority".to_owned(), Json::Null);
        Ok(())
    }
}
impl EmbeddingFactory for Fake {
    fn build(
        &self,
        request: &RequestMap,
    ) -> Result<Arc<dyn VectorStoreEmbeddingExecutor>, GenericError> {
        assert!(request.contains_key("metadata"));
        self.0.lock().unwrap().push("embedding".to_owned());
        Ok(Arc::new(Self::default()))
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
        panic!("building the executor must not issue an embedding")
    }
}

fn table(fake: &Arc<Fake>) -> Arc<RouterCallTypes> {
    let executor: Arc<dyn GenericCallExecutor> = Arc::<Fake>::clone(fake);
    let entries = RouterCallType::ALL
        .iter()
        .map(|kind| (kind.as_str().to_owned(), Arc::clone(&executor)))
        .collect();
    Arc::new(RouterCallTypes {
        generic: Arc::<Fake>::clone(fake),
        executors: GenericExecutors::new(entries).unwrap(),
        moderation: Arc::<Fake>::clone(fake),
        embeddings: Arc::<Fake>::clone(fake),
        assistants: Arc::<Fake>::clone(fake),
        responses: Arc::<Fake>::clone(fake),
        search: Arc::<Fake>::clone(fake),
        container: Arc::<Fake>::clone(fake),
    })
}

async fn invoke(name: &str, body: &str, steps: &[&str]) -> RequestMap {
    let fake = Arc::new(Fake::default());
    let answer = table(&fake)
        .call(name, serde_json::from_str(body).unwrap())
        .await
        .unwrap();
    let GenericOutcome::Json(Json::Object(args)) = answer else {
        panic!("missing executor result")
    };
    assert_eq!(fake.0.lock().unwrap().as_slice(), steps);
    args
}

#[tokio::test]
async fn table_rejects_unknown_accepts_unmatched() {
    let fake = Arc::new(Fake::default());
    let router = table(&fake);
    assert_eq!(RouterCallType::ALL.len(), 118);
    let Err(GenericError::UnknownCallType(name)) = router.call("Ocr", RequestMap::new()).await
    else {
        panic!("unknown type accepted")
    };
    assert_eq!(name, "Ocr");
    assert!(matches!(
        router
            .call("aadapter_generate_content", RequestMap::new())
            .await,
        Ok(GenericOutcome::Json(Json::Null))
    ));
    assert!(fake.0.lock().unwrap().is_empty());
}
const WRAPPER: &str = r#"{"custom_llm_provider":"caller","client":"sdk","model":"group"}"#;
#[rstest]
#[case::realtime("arealtime_calls", "routed false", (false, true))]
#[case::delete("afile_delete", "routed false", (true, true))]
#[case::content("afile_content", "routed false", (true, true))]
#[case::sync("ocr", "routed true", (false, false))]
#[case::video("avideo_edit", "dispatch", (false, false))]
#[case::container("alist_containers", "containers", (true, false))]
#[case::assistants("assistants", "assistants branch", (true, true))]
#[case::stream("aresponses", "stream", (false, false))]
#[case::search("asearch", "search", (false, false))]
#[tokio::test]
async fn table_wrapper_arguments(
    #[case] name: &str,
    #[case] branch: &str,
    #[case] forwarded: (bool, bool),
) {
    let args = invoke(name, WRAPPER, &[branch, name]).await;
    assert_eq!(
        (
            args.contains_key("custom_llm_provider"),
            args.contains_key("client")
        ),
        forwarded
    );
}

#[tokio::test]
async fn moderation_routes_once() {
    let args = invoke(
        "moderation",
        WRAPPER,
        &[
            "before group",
            "known group",
            "select group",
            "update",
            "moderation",
        ],
    )
    .await;
    assert_eq!(
        args,
        serde_json::from_str::<RequestMap>(
            r#"{"before":true,"model":"provider/actual","priority":"params"}"#
        )
        .unwrap()
    );
}
#[tokio::test]
async fn moderation_unknown_and_absent() {
    let args = invoke("moderation", "{}", &["before ", "moderation"]).await;
    assert!(!args.contains_key("model"));
    let unknown = invoke(
        "moderation",
        r#"{"model":"other"}"#,
        &["before other", "known other", "moderation"],
    )
    .await;
    assert_eq!(unknown["model"], Json::Text("other".to_owned()));
}
#[tokio::test]
async fn moderation_does_not_retry_failure() {
    let fake = Arc::new(Fake::default());
    let result = table(&fake)
        .call(
            "moderation",
            serde_json::from_str(r#"{"fail":true}"#).unwrap(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(fake.0.lock().unwrap().as_slice(), ["before ", "moderation"]);
}

#[rstest]
#[case::direct("avector_store_search", false, None)]
#[case::sync_direct("vector_store_search", false, None)]
#[case::routed("avector_store_search", true, Some("routed false"))]
#[case::sync_routed("vector_store_search", true, Some("routed true"))]
#[tokio::test]
async fn vector_search_handles(
    #[case] name: &str,
    #[case] model: bool,
    #[case] route: Option<&str>,
) {
    let body = if model {
        r#"{"model":"group","metadata":{}}"#
    } else {
        r#"{"metadata":{},"router":"untrusted","_direct_vector_store_embedding_executor":true}"#
    };
    let mut steps = vec!["embedding"];
    steps.extend(route);
    steps.push(name);
    let args = invoke(name, body, &steps).await;
    assert_eq!(args["direct"], Json::Bool(!model));
    assert!(!args.contains_key("router"));
    assert!(!args.contains_key("_direct_vector_store_embedding_executor"));
    assert!(!args.contains_key("custom_llm_provider"));
    assert!(Context::current().get::<VectorContext>().is_none());
}
#[rstest]
#[case::sync("vector_store_retrieve", Some("routed true"), false)]
#[case::file("avector_store_file_update", Some("routed false"), false)]
#[case::blocking_file("vector_store_file_list", None, true)]
#[case::store("avector_store_create", Some("routed false"), false)]
#[tokio::test]
async fn vector_provider_and_model(
    #[case] name: &str,
    #[case] route: Option<&str>,
    #[case] client: bool,
) {
    let mut steps: Vec<_> = route.into_iter().collect();
    steps.push(name);
    let args = invoke(name, WRAPPER, &steps).await;
    assert_eq!(args["custom_llm_provider"], Json::Text("caller".to_owned()));
    assert_eq!(args.contains_key("client"), client);
    assert!(!args.contains_key("direct"));
    let direct = invoke(name, "{}", &[name]).await;
    assert!(!direct.contains_key("direct"));
}
#[tokio::test]
async fn responses_decodes_id() {
    let id = build_response_id(Some("openai"), Some("dep"), "abc");
    let body = format!(
        r#"{{"model":"wrong","response_id":"{id}","client":"drop","custom_llm_provider":"drop"}}"#
    );
    let args = invoke("aget_responses", &body, &["routed false", "aget_responses"]).await;
    assert_eq!(args["model"], Json::Text("dep".to_owned()));
    assert_eq!(args["response_id"], Json::Text(id));
    assert_eq!(args.len(), 2);
    let plain = invoke(
        "acancel_responses",
        WRAPPER,
        &["routed false", "acancel_responses"],
    )
    .await;
    assert_eq!(plain["model"], Json::Text("group".to_owned()));
}
#[tokio::test]
async fn interactions_clear_agent_only() {
    let args = invoke(
        "acreate_interaction",
        r#"{"model":"bot","agent":"bot"}"#,
        &["acreate_interaction"],
    )
    .await;
    assert_eq!(args["model"], Json::Null);
    assert_eq!(args["custom_llm_provider"], Json::Text("gemini".to_owned()));
    let other = invoke(
        "create_interaction",
        r#"{"agent":"bot","model":"other","custom_llm_provider":"custom"}"#,
        &["routed false", "create_interaction"],
    )
    .await;
    assert_eq!(other["model"], Json::Text("other".to_owned()));
    assert_eq!(
        other["custom_llm_provider"],
        Json::Text("custom".to_owned())
    );
    let absent = invoke("aget_interaction", "{}", &["aget_interaction"]).await;
    assert!(!absent.contains_key("model"));
}
#[rstest]
#[case::sync("get_agent")]
#[case::asynchronous("alist_agent_versions")]
#[tokio::test]
async fn agents_default_or_keep_provider(#[case] name: &str) {
    let defaults = invoke(name, "{}", &[name]).await;
    assert_eq!(
        defaults["custom_llm_provider"],
        Json::Text("gemini".to_owned())
    );
    let args = invoke(name, WRAPPER, &[name]).await;
    assert!(!args.contains_key("client"));
    assert_eq!(args["custom_llm_provider"], Json::Text("caller".to_owned()));
}
#[tokio::test]
async fn passthrough_hands_client_to_hop() {
    let args = invoke(
        "allm_passthrough_route",
        WRAPPER,
        &["passthrough", "allm_passthrough_route"],
    )
    .await;
    assert_eq!(args["client"], Json::Text("sdk".to_owned()));
    assert!(!args.contains_key("custom_llm_provider"));
}

#[tokio::test]
async fn vector_preserves_request_provider() {
    let fake = Arc::new(Fake::default());
    let router = table(&fake);
    let input = serde_json::from_str(r#"{"custom_llm_provider":"existing"}"#).unwrap();
    let answer = router
        .call_with(
            RouterCallType::AvectorStoreList,
            input,
            Some(String::from("argument")),
            None,
        )
        .await
        .unwrap();
    let GenericOutcome::Json(Json::Object(args)) = answer else {
        panic!("missing direct answer")
    };
    assert_eq!(
        args["custom_llm_provider"],
        Json::Text("existing".to_owned())
    );
}
#[rstest]
#[case::provider("moderation", "custom_llm_provider")]
#[case::response("aget_responses", "response_id")]
#[case::agent("acreate_interaction", "agent")]
#[case::model("avector_store_list", "model")]
#[tokio::test]
async fn table_rejects_bad_strings(#[case] name: &str, #[case] key: &str) {
    let fake = Arc::new(Fake::default());
    let request = RequestMap::from([(key.to_owned(), Json::Bool(false))]);
    let Err(error) = table(&fake).call(name, request).await else {
        panic!("bad field accepted")
    };
    assert!(error.to_string().contains(key));
}
