#![cfg(test)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::video_router_calls::calls::{VideoRouterCalls as _, VideoRouterError};
use betterlite_core::api::video_router_calls::types::{
    VideoCallArgs, VideoCallKind, VideoReply, VideoUpload,
};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_openai::videos::VideoOptions;
use rstest::rstest;

use super::executor::{VideoEntries, VideoEntry, video_executors};
use super::{GenericDispatch, RouterVideo};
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

#[async_trait]
impl GenericDispatch for FakeDispatch {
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
    let generic: Arc<dyn GenericDispatch> = Arc::<FakeDispatch>::clone(dispatch);
    RouterVideo { generic }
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
