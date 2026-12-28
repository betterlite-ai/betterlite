#![cfg(test)]

mod executor_calls_media;

use super::client::{EditLog, Fields, Provider, VideoClient};
use crate::call_wrapper::ports::WrapperClock as _;
use crate::router_container::stack::{SessionClock, SessionIds, logging_state};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::resource_sdk_settings::Settings;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::vector_store_http_write::service::WriteRequest;
use betterlite_core::api::video_character_calls::error::CharacterProviderFailure as _;
use betterlite_core::api::video_edit_transport::config::{
    BaseVideoConfig, Headers, Params, VideoRequestContext,
};
use betterlite_core::api::video_edit_transport::seams::VideoClientSource as EditSource;
use betterlite_core::api::video_edit_transport::seams::{VideoLoggingHandle as _, VideoPreCall};
use betterlite_core::api::video_remix_list_transport::client::{
    VideoClientSource, VideoSyncClient,
};
use betterlite_core::api::video_remix_list_transport::config::VideoRemixListConfig;
use betterlite_core::api::video_status_transport::clients::{ClientFactories, SyncClient};
use betterlite_core::api::video_status_transport::config::VideoErrorClasses;
use betterlite_core::api::video_status_transport::config::VideoStatusConfig as _;
use betterlite_core::api::video_status_transport::records::{
    StatusMethod, StatusRequest, VideoReply as StatusReply,
};
use betterlite_core::api::videos_http_transport::client::{ClientRequest, ClientSource as _};
use betterlite_http::client_kind::ClientKind;
use betterlite_http::interactions::base::ErrorClasses;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::resolution::CatalogTables;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use http::{HeaderMap, Method};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use url::Url;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::video_router_calls::calls::{VideoRouterCalls as _, VideoRouterError};
use betterlite_core::api::video_router_calls::types::{
    VideoCallArgs, VideoCallKind, VideoReply, VideoUpload,
};
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_video_identifiers::ids::{
    decode_video_id_with_provider, encode_video_id_with_provider,
};
use betterlite_openai::videos::VideoOptions;
use rstest::rstest;

use super::RouterVideo;
use super::executor::{VideoEntries, VideoEntry, video_executors};
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::error::{FailureCause, GenericError};
use crate::router_call_contract::executors::GenericExecutors;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

const GROUP: &str = "my-group";

struct FakeEntry {
    answer: Result<VideoReply, ErrorClass>,
    seen: Mutex<Vec<VideoCallArgs>>,
}

#[async_trait]
impl VideoEntry for FakeEntry {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, ErrorClass> {
        self.seen.lock().unwrap().push(args);
        self.answer.clone()
    }
}

struct FakeDispatch {
    executors: GenericExecutors,
    failure: Mutex<Option<GenericError>>,
    seen: Mutex<Vec<(String, RequestMap)>>,
}

impl FakeDispatch {
    async fn dispatch(
        &self,
        call_type: &str,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        self.seen
            .lock()
            .unwrap()
            .push((call_type.to_owned(), request.clone()));
        let failure = self.failure.lock().unwrap().take();
        if let Some(error) = failure {
            return Err(error);
        }
        let executor = self.executors.executor(call_type)?;
        let call = GenericRequest {
            call_type: call_type.to_owned(),
            args: request,
            logging: None,
            caller: None,
        };
        GenericCallExecutor::call(executor.as_ref(), call).await
    }
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn request(pairs: &[(&str, Json)]) -> RequestMap {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn options(pairs: &[(&str, &str)]) -> VideoOptions {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonValue::from(*value)))
        .collect()
}

fn file(filename: &str, content_type: Option<&str>, data_base64: &str) -> Json {
    Json::Object(request(&[
        ("filename", text(filename)),
        ("content_type", content_type.map_or(Json::Null, text)),
        ("data_base64", text(data_base64)),
    ]))
}

fn answer_for(kind: VideoCallKind) -> VideoReply {
    if kind == VideoCallKind::Content {
        return VideoReply::Bytes(b"mp4 bytes".to_vec());
    }
    VideoReply::Json(JsonValue::from("video_1"))
}

fn fake(answer: Result<VideoReply, ErrorClass>) -> Arc<FakeEntry> {
    Arc::new(FakeEntry {
        answer,
        seen: Mutex::new(Vec::new()),
    })
}

fn entries(entry: &Arc<FakeEntry>) -> VideoEntries {
    let shared: Arc<dyn VideoEntry> = Arc::<FakeEntry>::clone(entry);
    VideoEntries {
        generation: Arc::clone(&shared),
        list: Arc::clone(&shared),
        status: Arc::clone(&shared),
        content: Arc::clone(&shared),
        remix: Arc::clone(&shared),
        create_character: Arc::clone(&shared),
        get_character: Arc::clone(&shared),
        edit: Arc::clone(&shared),
        extension: shared,
    }
}

fn executors(entry: &Arc<FakeEntry>) -> GenericExecutors {
    GenericExecutors::new(video_executors(entries(entry))).unwrap()
}

fn dispatch(executors: GenericExecutors, failure: Option<GenericError>) -> Arc<FakeDispatch> {
    Arc::new(FakeDispatch {
        executors,
        failure: Mutex::new(failure),
        seen: Mutex::new(Vec::new()),
    })
}

fn router(dispatch: &Arc<FakeDispatch>) -> RouterVideo {
    let fake = Arc::clone(dispatch);
    RouterVideo {
        dispatch: Box::new(move |name, request| {
            let handle = Arc::clone(&fake);
            Box::pin(async move { handle.dispatch(name, request).await })
        }),
    }
}

async fn route(
    router: &RouterVideo,
    kind: VideoCallKind,
    args: VideoCallArgs,
) -> Result<VideoReply, VideoRouterError> {
    match kind {
        VideoCallKind::Generation => router.avideo_generation(GROUP, args).await,
        VideoCallKind::List => router.avideo_list(GROUP, args).await,
        VideoCallKind::Status => router.avideo_status(GROUP, args).await,
        VideoCallKind::Content => router.avideo_content(GROUP, args).await,
        VideoCallKind::Remix => router.avideo_remix(GROUP, args).await,
        VideoCallKind::CreateCharacter => router.avideo_create_character(GROUP, args).await,
        VideoCallKind::GetCharacter => router.avideo_get_character(GROUP, args).await,
        VideoCallKind::Edit => router.avideo_edit(GROUP, args).await,
        VideoCallKind::Extension => router.avideo_extension(GROUP, args).await,
    }
}

async fn execute(
    entry: &Arc<FakeEntry>,
    kind: VideoCallKind,
    args: RequestMap,
) -> Result<GenericOutcome, GenericError> {
    let executor = executors(entry).executor(kind.name()).unwrap();
    let call = GenericRequest {
        call_type: kind.name().to_owned(),
        args,
        logging: None,
        caller: None,
    };
    GenericCallExecutor::call(executor.as_ref(), call).await
}

fn reply_of(outcome: GenericOutcome) -> VideoReply {
    match outcome {
        GenericOutcome::Json(json) => VideoReply::Json(serde_json::to_value(json).unwrap()),
        GenericOutcome::Bytes(bytes) => VideoReply::Bytes(bytes),
        GenericOutcome::Stream(_) | GenericOutcome::Http(_) => {
            panic!("a video executor answers JSON or bytes")
        }
    }
}

fn bad_request(message: &str) -> ErrorClass {
    let details = ResponseDetails::for_provider(message.to_owned(), None, "openai");
    ErrorClass::BadRequest(Box::new(details))
}

fn plain_args(fields: &[(&str, &str)]) -> VideoCallArgs {
    VideoCallArgs {
        fields: options(fields),
        uploads: Vec::new(),
        specific_deployment: false,
    }
}

// RouterVideo never answers NotFound, which only the route plan gives
fn mapped(answer: Result<VideoReply, VideoRouterError>) -> (ErrorClass, String) {
    let Err(VideoRouterError::Mapped { class, message }) = answer else {
        panic!("the failure comes back as VideoRouterError::Mapped");
    };
    (class, message)
}

fn only_call(entry: &FakeEntry) -> VideoCallArgs {
    let seen = entry.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    seen.first().unwrap().clone()
}

#[test]
fn executor_names_are_the_nine_video_call_types_in_order() {
    let entry = fake(Ok(VideoReply::Bytes(Vec::new())));
    let names: Vec<String> = video_executors(entries(&entry))
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        names,
        [
            "avideo_generation",
            "avideo_list",
            "avideo_status",
            "avideo_content",
            "avideo_remix",
            "avideo_create_character",
            "avideo_get_character",
            "avideo_edit",
            "avideo_extension",
        ]
    );
}

#[rstest]
#[case::messages("anthropic_messages")]
#[case::container("acreate_container")]
#[case::decisions("adecisions")]
#[case::sync_generation("video_generation")]
#[case::sync_status("video_status")]
fn executor_names_leave_out_other_call_types(#[case] call_type: &str) {
    let entry = fake(Ok(VideoReply::Bytes(Vec::new())));
    let Err(GenericError::UnknownCallType(name)) = executors(&entry).executor(call_type) else {
        panic!("{call_type} is not a video call type");
    };
    assert_eq!(name, call_type);
}

#[rstest]
#[case::generation(VideoCallKind::Generation, &[("prompt", "a cat"), ("seconds", "4")])]
#[case::list(VideoCallKind::List, &[("after", "video_0"), ("order", "desc")])]
#[case::status(VideoCallKind::Status, &[("video_id", "video_1")])]
#[case::content(VideoCallKind::Content, &[("video_id", "video_1"), ("variant", "thumbnail")])]
#[case::remix(VideoCallKind::Remix, &[("video_id", "video_1"), ("prompt", "at night")])]
#[case::create_character(VideoCallKind::CreateCharacter, &[("name", "hero")])]
#[case::get_character(VideoCallKind::GetCharacter, &[("character_id", "char_1")])]
#[case::edit(VideoCallKind::Edit, &[("video_id", "video_1"), ("prompt", "add rain")])]
#[case::extension(VideoCallKind::Extension, &[("video_id", "video_1"), ("prompt", "longer"), ("seconds", "8")])]
#[tokio::test]
async fn executor_calls_hand_named_and_loose_keys_to_the_entry(
    #[case] kind: VideoCallKind,
    #[case] named: &[(&str, &str)],
) {
    let entry = fake(Ok(answer_for(kind)));
    let mut pairs = vec![
        ("model", "openai/sora-2"),
        ("custom_llm_provider", "openai"),
        ("tag", "loose"),
    ];
    pairs.extend_from_slice(named);
    let args = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), text(value)))
        .collect();
    let outcome = execute(&entry, kind, args).await.unwrap();
    assert_eq!(reply_of(outcome), answer_for(kind));
    let call = only_call(&entry);
    assert_eq!(call.fields, options(&pairs));
    assert!(call.uploads.is_empty());
    assert!(!call.specific_deployment);
}

#[rstest]
#[case::generation(VideoCallKind::Generation, "input_reference")]
#[case::create_character(VideoCallKind::CreateCharacter, "video")]
#[case::edit(VideoCallKind::Edit, "video")]
#[tokio::test]
async fn executor_calls_take_the_file_the_call_names(
    #[case] kind: VideoCallKind,
    #[case] field: &str,
) {
    let entry = fake(Ok(answer_for(kind)));
    let args = request(&[
        ("model", text("openai/sora-2")),
        (field, file("clip.mp4", Some("video/mp4"), "AAEC/v8=")),
    ]);
    execute(&entry, kind, args).await.unwrap();
    let call = only_call(&entry);
    assert_eq!(call.fields, options(&[("model", "openai/sora-2")]));
    let upload = VideoUpload {
        field: field.to_owned(),
        filename: String::from("clip.mp4"),
        content_type: Some(String::from("video/mp4")),
        bytes: vec![0, 1, 2, 254, 255],
    };
    assert_eq!(call.uploads, vec![upload]);
}

#[rstest]
#[case::extension_video(VideoCallKind::Extension, "video")]
#[case::remix_video(VideoCallKind::Remix, "video")]
#[case::generation_video(VideoCallKind::Generation, "video")]
#[case::edit_reference(VideoCallKind::Edit, "input_reference")]
#[tokio::test]
async fn executor_calls_keep_a_file_the_call_does_not_name(
    #[case] kind: VideoCallKind,
    #[case] field: &str,
) {
    let entry = fake(Ok(answer_for(kind)));
    let args = request(&[(field, file("clip.mp4", None, "AAEC"))]);
    execute(&entry, kind, args).await.unwrap();
    let call = only_call(&entry);
    assert!(call.uploads.is_empty());
    let kept = call.fields.get(field).unwrap();
    assert_eq!(kept.get("data_base64"), Some(&JsonValue::from("AAEC")));
}

#[tokio::test]
async fn executor_calls_keep_a_text_input_reference() {
    let entry = fake(Ok(answer_for(VideoCallKind::Generation)));
    let reference = "https://example.com/cat.png";
    let args = request(&[
        ("prompt", text("a cat")),
        ("input_reference", text(reference)),
    ]);
    execute(&entry, VideoCallKind::Generation, args)
        .await
        .unwrap();
    let call = only_call(&entry);
    assert!(call.uploads.is_empty());
    let expected = options(&[("prompt", "a cat"), ("input_reference", reference)]);
    assert_eq!(call.fields, expected);

    let received = provider_request(
        "avideo_generation",
        OBJECT,
        &[
            ("prompt", text("a cat")),
            ("input_reference", text(reference)),
        ],
    )
    .await;
    assert!(received.body.contains("input_reference.png"));
    assert!(received.body.contains(reference));
}

#[rstest]
#[case::generation(VideoCallKind::Generation)]
#[case::list(VideoCallKind::List)]
#[case::status(VideoCallKind::Status)]
#[case::content(VideoCallKind::Content)]
#[case::remix(VideoCallKind::Remix)]
#[case::create_character(VideoCallKind::CreateCharacter)]
#[case::get_character(VideoCallKind::GetCharacter)]
#[case::edit(VideoCallKind::Edit)]
#[case::extension(VideoCallKind::Extension)]
#[tokio::test]
async fn wrapper_args_drop_the_provider_and_client_and_name_the_group(#[case] kind: VideoCallKind) {
    let entry = fake(Ok(answer_for(kind)));
    let generic = dispatch(executors(&entry), None);
    let args = plain_args(&[
        ("model", "client-alias"),
        ("custom_llm_provider", "openai"),
        ("client", "a client"),
        ("video_id", "video_1"),
    ]);
    let reply = route(&router(&generic), kind, args).await.unwrap();
    assert_eq!(reply, answer_for(kind));
    let seen = generic.seen.lock().unwrap().clone();
    let Some((call_type, sent)) = seen.first() else {
        panic!("the router call reaches the generic dispatch");
    };
    assert_eq!(call_type, kind.name());
    let expected = request(&[("model", text(GROUP)), ("video_id", text("video_1"))]);
    assert_eq!(sent, &expected);
}

#[rstest]
#[case::specific(true, Some(Json::Bool(true)))]
#[case::grouped(false, None)]
#[tokio::test]
async fn wrapper_args_carry_a_specific_deployment(
    #[case] specific_deployment: bool,
    #[case] expected: Option<Json>,
) {
    let entry = fake(Ok(answer_for(VideoCallKind::Status)));
    let generic = dispatch(executors(&entry), None);
    let args = VideoCallArgs {
        fields: options(&[("video_id", "video_1")]),
        uploads: Vec::new(),
        specific_deployment,
    };
    route(&router(&generic), VideoCallKind::Status, args)
        .await
        .unwrap();
    let seen = generic.seen.lock().unwrap().clone();
    let Some((_, sent)) = seen.first() else {
        panic!("the router call reaches the generic dispatch");
    };
    assert_eq!(sent.get("specific_deployment").cloned(), expected);
}

#[rstest]
#[case::typed(Some("video/mp4"))]
#[case::untyped(None)]
#[tokio::test]
async fn upload_survives_the_generic_call(#[case] content_type: Option<&str>) {
    let entry = fake(Ok(answer_for(VideoCallKind::Edit)));
    let generic = dispatch(executors(&entry), None);
    let upload = VideoUpload {
        field: String::from("video"),
        filename: String::from("clip.mp4"),
        content_type: content_type.map(str::to_owned),
        bytes: vec![0, 1, 2, 254, 255],
    };
    let args = VideoCallArgs {
        fields: options(&[("video_id", "video_1"), ("prompt", "add rain")]),
        uploads: vec![upload.clone()],
        specific_deployment: false,
    };
    route(&router(&generic), VideoCallKind::Edit, args)
        .await
        .unwrap();
    let sent = generic.seen.lock().unwrap().first().unwrap().1.clone();
    let wire = file("clip.mp4", content_type, "AAEC/v8=");
    assert_eq!(sent.get("video"), Some(&wire));
    let call = only_call(&entry);
    assert_eq!(call.uploads, vec![upload]);
    let fields = options(&[
        ("video_id", "video_1"),
        ("prompt", "add rain"),
        ("model", GROUP),
    ]);
    assert_eq!(call.fields, fields);
}

#[rstest]
#[case::bad_base64(file("clip.mp4", None, "not base64!"))]
#[case::no_filename(Json::Object(request(&[("data_base64", text("AAEC"))])))]
#[case::unknown_key(Json::Object(request(&[
    ("filename", text("clip.mp4")),
    ("data_base64", text("AAEC")),
    ("size", text("3")),
])))]
#[tokio::test]
async fn upload_refuses_a_broken_file_object(#[case] broken: Json) {
    let entry = fake(Ok(answer_for(VideoCallKind::Edit)));
    let args = RequestMap::from([(String::from("video"), broken)]);
    let answer = execute(&entry, VideoCallKind::Edit, args).await;
    let Err(GenericError::Failed(failure)) = answer else {
        panic!("a broken file object is an argument error");
    };
    let FailureCause::Argument { key, .. } = failure.cause else {
        panic!("a broken file object is an argument error");
    };
    assert_eq!(key, "video");
    assert!(entry.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wrapper_errors_keep_a_router_failure() {
    let entry = fake(Ok(answer_for(VideoCallKind::Status)));
    let class = bad_request("no deployments for my-group");
    let generic = dispatch(executors(&entry), Some(GenericError::from(class.clone())));
    let args = plain_args(&[("video_id", "video_1")]);
    let (got, message) = mapped(route(&router(&generic), VideoCallKind::Status, args).await);
    assert_eq!(got, class);
    assert_eq!(message, "no deployments for my-group");
    assert!(entry.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wrapper_errors_name_a_call_type_without_an_executor() {
    let generic = dispatch(GenericExecutors::new(Vec::new()).unwrap(), None);
    let args = plain_args(&[("video_id", "video_1")]);
    let (got, message) = mapped(route(&router(&generic), VideoCallKind::Status, args).await);
    let expected = "no executor is registered for the call type avideo_status";
    assert_eq!(message, expected);
    assert_eq!(got, plain_error(expected));
}

#[rstest]
#[case::generation(VideoCallKind::Generation)]
#[case::content(VideoCallKind::Content)]
#[case::create_character(VideoCallKind::CreateCharacter)]
#[case::extension(VideoCallKind::Extension)]
#[tokio::test]
async fn wrapper_errors_keep_an_sdk_failure(#[case] kind: VideoCallKind) {
    let class = bad_request("the video id is not valid");
    let entry = fake(Err(class.clone()));
    let generic = dispatch(executors(&entry), None);
    let args = plain_args(&[("video_id", "video_x")]);
    let (got, message) = mapped(route(&router(&generic), kind, args).await);
    assert_eq!(got, class);
    assert_eq!(message, "the video id is not valid");
}

fn provider_client() -> VideoClient {
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::<String, String>::new()).unwrap();
    let snapshot = CatalogSnapshot::from(BundledCatalog::default().get());
    VideoClient {
        client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
        catalog: CatalogTables::new(Arc::new(CatalogStore::from(Arc::new(snapshot)))),
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
        settings: Settings::default(),
        tls: TlsPolicy {
            verification: Verification::Enabled,
            ca_file: None,
            certificate: None,
            http2: false,
            ecdh_curve: None,
            user_agent: String::from("router-video-tests"),
        },
        timeout_seconds: 30.0,
        drop_params: false,
    }
}

const OBJECT: &str = r#"{"object":"video","id":"video_1","status":"completed","created_at":1,"seconds":"4","model":"sora-2"}"#;
const CHARACTER: &str = r#"{"object":"character","id":"char_1","name":"hero","created_at":1}"#;

#[rstest]
#[case::absent(None, 600)]
#[case::null(Some(JsonValue::Null), 600)]
#[case::explicit(Some(JsonValue::from(15_u64)), 15)]
#[case::zero(Some(JsonValue::from(0_u64)), 0)]
fn executor_calls_generation_options(#[case] timeout: Option<JsonValue>, #[case] seconds: u64) {
    let sdk = provider_client();
    let provider = Provider {
        sdk: &sdk,
        upload: None,
    };
    let mut fields = options(&[("prompt", "dawn"), ("user", "author"), ("tag", "keep")]);
    if let Some(value) = timeout {
        fields.insert("timeout".to_owned(), value);
    }
    let generation = Fields(fields).generation_request(&provider).unwrap();
    assert_eq!(generation.prompt, "dawn");
    assert_eq!(generation.user.as_deref(), Some("author"));
    assert_eq!(generation.kwargs, request(&[("tag", text("keep"))]));
    assert_eq!(
        Duration::try_from_secs_f64(generation.timeout.unwrap()).unwrap(),
        Duration::from_secs(seconds)
    );
}

#[rstest]
#[tokio::test]
async fn executor_calls_generation_without_reference() {
    let received = provider_request("avideo_generation", OBJECT, &[("prompt", text("rain"))]).await;
    assert!(received.head.contains("multipart/form-data"));
    assert!(received.body.contains("rain"));
    assert!(!received.body.contains("input_reference"));
}

#[rstest]
#[tokio::test]
async fn executor_calls_resolve_without_a_provider() {
    let entries = provider_client().entries();
    let model = ("model", "openai/sora-2");
    let generation = plain_args(&[model, ("prompt", "rain"), ("mock_response", OBJECT)]);
    let VideoReply::Json(video) = entries.generation.call(generation).await.unwrap() else {
        panic!("generation must return a video object")
    };
    assert_eq!(video["id"], "video_1");

    // List resolves an empty model before considering its mock, even with a deployment model in kwargs.
    let list = plain_args(&[model, ("mock_response", "[]")]);
    let failure = entries.list.call(list).await.unwrap_err();
    assert_eq!(failure.metadata().status_code, 400);
    assert_eq!(
        class_message(&failure),
        "Exception - LLM Provider NOT provided. Pass in the LLM provider you are trying to call. You passed model="
    );
}

#[rstest]
#[case::generation("avideo_generation", "POST /v1/videos", OBJECT, &[("prompt", text("cat")), ("size", text("1280x720")), ("seconds", serde_json::from_str("4").unwrap()), ("input_reference", file("cat.png", Some("image/png"), "YWJj"))], &["cat.png", "abc", "1280x720", "seconds", "\r\n4\r\n"])]
#[case::list("avideo_list", "GET /v1/videos?after=cursor&limit=3&order=asc&tag=extra", r#"{"data":[]}"#, &[
    ("after", text(&encode_video_id_with_provider("cursor", "openai", Some("sora-2")))),
    ("limit", serde_json::from_str("3").unwrap()),
    ("order", text("asc")),
    ("extra_query", Json::Object(request(&[("tag", text("extra"))]))),
    ("extra_headers", Json::Object(request(&[("Authorization", text("Bearer stale")), ("x-test", text("retained"))]))),
], &[])]
#[case::status("avideo_status", "GET /v1/videos/video_1", OBJECT, &[("video_id", text("video_1"))], &[])]
#[case::content("avideo_content", "GET /v1/videos/video_1/content?variant=thumbnail", "raw bytes", &[("video_id", text("video_1")), ("variant", text("thumbnail"))], &[])]
#[case::remix("avideo_remix", "POST /v1/videos/video_1/remix", OBJECT, &[("video_id", text("video_1")), ("prompt", text("at night"))], &["at night"])]
#[case::create_character("avideo_create_character", "POST /v1/videos/characters", CHARACTER, &[("name", text("hero")), ("video", file("hero.mp4", Some("video/mp4"), "YWJj"))], &["hero.mp4", "abc"])]
#[case::get_character("avideo_get_character", "GET /v1/videos/characters/char_1", CHARACTER, &[("character_id", text("char_1"))], &[])]
#[case::edit("avideo_edit", "POST /v1/videos/edits", OBJECT, &[("video_id", text("video_1")), ("prompt", text("snow")), ("video", file("clip.mp4", Some("video/mp4"), "YWJj"))], &["snow", "clip.mp4", "abc"])]
#[case::extension("avideo_extension", "POST /v1/videos/extensions", OBJECT, &[("video_id", text("video_1")), ("prompt", text("longer")), ("seconds", text("8")), ("extra_body", text(r#"{"filter":"red"}"#))], &["video_1", "longer", "8", "red"])]
#[tokio::test]
async fn executor_calls_provider(
    #[case] name: &str,
    #[case] target: &str,
    #[case] body: &str,
    #[case] fields: &[(&str, Json)],
    #[case] parts: &[&str],
) {
    let received = provider_request(name, body, fields).await;
    assert_eq!(received.line, format!("{target} HTTP/1.1"));
    if name == "avideo_list" {
        assert!(!received.head.contains("Bearer stale"));
        assert!(received.head.contains("x-test: retained"));
    }
    assert!(
        parts.iter().all(|part| received.body.contains(*part)),
        "expected {parts:?} in {}",
        received.body
    );
}

async fn provider_request(name: &str, body: &str, fields: &[(&str, Json)]) -> Request {
    let registered = GenericExecutors::new(video_executors(provider_client().entries())).unwrap();
    let executor = registered.executor(name).unwrap();
    let answer = reply("200 OK", &[("content-type", "application/json")], body);
    let server = serve(answer, Duration::ZERO).unwrap();
    let mut args = request(&[
        ("model", text("sora-2")),
        ("custom_llm_provider", text("openai")),
        ("api_base", text(&format!("http://{}/v1", server.address))),
        ("api_key", text("router-key")),
    ]);
    args.extend(request(fields));
    let outcome = executor
        .call(GenericRequest {
            call_type: name.to_owned(),
            args,
            logging: None,
            caller: None,
        })
        .await
        .unwrap();
    let received = server.finish().unwrap();
    assert!(received.head.contains("Bearer router-key"));
    check_reply(name, reply_of(outcome), body);
    received
}

fn check_reply(name: &str, answer: VideoReply, body: &str) {
    assert_eq!(
        matches!(&answer, VideoReply::Bytes(_)),
        name == "avideo_content"
    );
    match answer {
        VideoReply::Bytes(bytes) => assert_eq!(bytes, body.as_bytes()),
        VideoReply::Json(value) => {
            let expected: JsonValue = serde_json::from_str(body).unwrap();
            assert_eq!(value["object"], expected["object"]);
            assert_eq!(value["status"], expected["status"]);
            assert_eq!(value["data"], expected["data"]);
            if name == "avideo_generation" {
                let id = decode_video_id_with_provider(value["id"].as_str().unwrap());
                assert_eq!(id.video_id, "video_1");
                assert_eq!(id.custom_llm_provider.as_deref(), Some("openai"));
                assert_eq!(id.model_id.as_deref(), Some("sora-2"));
            }
            if body == CHARACTER {
                assert_eq!(value["id"], "char_1");
                assert_eq!(value["name"], "hero");
            }
        }
    }
}

#[rstest]
#[case::generation("avideo_generation", "prompt")]
#[case::status("avideo_status", "video_id")]
#[case::status_timeout("avideo_status", "timeout")]
#[case::content_timeout("avideo_content", "timeout")]
#[case::content("avideo_content", "video_id")]
#[case::list("avideo_list", "limit")]
#[case::remix("avideo_remix", "prompt")]
#[case::create_character("avideo_create_character", "video")]
#[case::get_character("avideo_get_character", "character_id")]
#[case::edit("avideo_edit", "prompt")]
#[case::extension("avideo_extension", "seconds")]
#[case::generation_seconds("avideo_generation", "seconds")]
#[tokio::test]
async fn executor_calls_reject_invalid_fields(#[case] name: &str, #[case] field: &str) {
    let registered = GenericExecutors::new(video_executors(provider_client().entries())).unwrap();
    let executor = registered.executor(name).unwrap();
    let mut args = request(&[
        ("video_id", text("video_1")),
        ("prompt", text("snow")),
        ("name", text("hero")),
        ("api_base", text("http://127.0.0.1:1")),
    ]);
    args.insert(field.to_owned(), Json::Bool(false));
    let Err(GenericError::Failed(error)) = executor
        .call(GenericRequest {
            call_type: name.to_owned(),
            args,
            logging: None,
            caller: None,
        })
        .await
    else {
        panic!("expected a mapped SDK error")
    };
    let FailureCause::Class(ErrorClass::BadRequest(details)) = error.cause else {
        panic!("invalid argument should map to BadRequest")
    };
    assert!(details.message.contains(field), "{}", details.message);
}

#[rstest]
fn executor_calls_keep_provider_errors() {
    let sdk = provider_client();
    let provider = Provider {
        sdk: &sdk,
        upload: None,
    };
    let headers = Headers::new();
    let status = VideoErrorClasses::get_error_class(&provider, "missing", 404, &headers);
    assert_eq!(status.status_code, 404);
    assert_eq!(status.message, "missing");
    let edit = BaseVideoConfig::get_error_class(&provider, "busy", 429, &headers);
    assert_eq!(edit.status_code, 429);
    assert_eq!(edit.message, "busy");
    let list = VideoRemixListConfig::get_error_class(&provider, "failed", 503, BTreeMap::new());
    assert_eq!(list.status_code, 503);
    assert_eq!(list.message, "failed");
    let character = ErrorClasses::get_error_class(&provider, "no character", 404, &BTreeMap::new());
    assert_eq!(character.status_code(), Some(404));
    assert_eq!(character.message(), "no character");
    let context = VideoRequestContext {
        api_base: "http://example.test",
        litellm_params: &Params::new(),
        headers: &headers,
    };
    assert_eq!(
        provider.get_video_edit_prefetch_params("video_1", context),
        None
    );
}

#[rstest]
#[case::configured(None, true)]
#[case::verified(Some(true), true)]
#[case::explicit_override(Some(false), false)]
fn executor_calls_share_the_router_pool(#[case] ssl_verify: Option<bool>, #[case] shared: bool) {
    let sdk = provider_client();
    let client = sdk
        .client(ClientRequest {
            kind: ClientKind::Asynchronous,
            ssl_verify,
            custom_llm_provider: "openai",
        })
        .unwrap();
    assert_eq!(
        Arc::ptr_eq(&client.deployments, &sdk.client.deployments),
        shared
    );
}

#[rstest]
#[case::status("avideo_status", "/v1/videos/missing")]
#[case::content("avideo_content", "/v1/videos/missing/content")]
#[tokio::test]
async fn executor_calls_keep_http_failures(#[case] name: &str, #[case] path: &str) {
    let registered = GenericExecutors::new(video_executors(provider_client().entries())).unwrap();
    let executor = registered.executor(name).unwrap();
    let server = serve(
        reply(
            "404 Not Found",
            &[("content-type", "application/json")],
            r#"{"error":{"message":"video gone"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let args = request(&[
        ("video_id", text("missing")),
        ("custom_llm_provider", text("openai")),
        ("api_base", text(&format!("http://{}/v1", server.address))),
        ("api_key", text("router-key")),
    ]);
    let outcome = executor
        .call(GenericRequest {
            call_type: name.to_owned(),
            args,
            logging: None,
            caller: None,
        })
        .await;
    let received = server.finish().unwrap();
    assert_eq!(received.line, format!("GET {path} HTTP/1.1"));
    if name == "avideo_content" {
        assert_eq!(
            reply_of(outcome.unwrap()),
            VideoReply::Bytes(br#"{"error":{"message":"video gone"}}"#.to_vec())
        );
        return;
    }
    let Err(GenericError::Failed(error)) = outcome else {
        panic!("expected a mapped provider failure")
    };
    assert!(
        matches!(error.cause, FailureCause::Class(ErrorClass::NotFound(_))),
        "{error}"
    );
}

#[rstest]
fn executor_calls_do_not_start_blocking_http() {
    let sdk = provider_client();
    let client = EditSource::sync_client(&sdk, None).unwrap();
    assert!(Arc::ptr_eq(&client.deployments, &sdk.client.deployments));
    let url = "https://example.test/videos";
    let status = StatusRequest {
        method: StatusMethod::Get,
        url: url.to_owned(),
        headers: Headers::new(),
        body: None,
    };
    let read = ClientFactories::sync_client(&sdk, None).unwrap();
    assert!(matches!(
        SyncClient::send(&read, &status),
        Err(TransportError::Closed)
    ));
    let request = WriteRequest {
        method: Method::GET,
        url: Url::parse(url).unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Empty,
        timeout: None,
    };
    let source = &sdk;
    let list = VideoClientSource::sync_client(&source, None).unwrap();
    assert!(matches!(
        VideoSyncClient::send(&list, request),
        Err(TransportError::Closed)
    ));
}

#[rstest]
fn executor_calls_share_the_status_decoder() {
    let sdk = provider_client();
    let provider = Provider {
        sdk: &sdk,
        upload: None,
    };
    let mut log = logging_state(
        "video_retrieve",
        None,
        &sdk.redactor,
        &SessionIds,
        &SessionClock::start(),
    )
    .unwrap();
    let reply = StatusReply {
        raw_response: &UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: OBJECT.as_bytes().to_vec(),
        },
        logging_obj: log.get_mut().unwrap(),
        custom_llm_provider: None,
    };
    let object = provider
        .transform_video_status_retrieve_response(reply, None)
        .unwrap();
    assert_eq!(object.id, "video_1");
    assert_eq!(object.status, "completed");
}

#[rstest]
fn executor_calls_record_edit_details() {
    let sdk = provider_client();
    let clock = SessionClock::start();
    let state = logging_state("video_edit", None, &sdk.redactor, &SessionIds, &clock).unwrap();
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &sdk.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: clock.now(),
    };
    let log = EditLog {
        state: &state,
        env: &env,
    };
    log.pre_call(&VideoPreCall {
        input: "rain",
        api_key: "fixture",
        complete_input_dict: &Params::new(),
        api_base: "https://example.test",
        headers: &Headers::new(),
        video_id: "vid_1",
    })
    .unwrap();
    let details = log.logging_object().model_call_details;
    assert_eq!(details.get("input"), Some(&text("rain")));
    let Some(Json::Object(additional)) = details.get("additional_args") else {
        panic!("missing video arguments")
    };
    assert_eq!(additional.get("video_id"), Some(&text("vid_1")));
}

#[rstest]
#[tokio::test]
async fn executor_calls_refuse_an_unbound_provider() {
    let mut args = plain_args(&[("video_id", "video_1"), ("custom_llm_provider", "azure")]);
    args.fields.insert(
        "api_base".to_owned(),
        JsonValue::String("http://127.0.0.1:1".to_owned()),
    );
    let status = provider_client().entries().status;
    let Err(ErrorClass::BadRequest(details)) = status.call(args).await else {
        panic!("an unbound provider must be refused")
    };
    assert_eq!(details.message, "video status is not supported for azure");
    assert_eq!(details.provider.as_deref(), Some("azure"));
}
