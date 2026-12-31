#![cfg(test)]

use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_openai::videos::VideoOptions;
use rstest::rstest;

use crate::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use crate::api::video_router_calls::route::VideoRouteView;
use crate::api::video_router_calls::tests::users::{DOCUMENT, UserPorts, assert_refused, refusing};
use crate::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
use crate::dispatch::error::DispatchError;
use crate::dispatch::log::TracingCallLog;
use crate::dispatch::tests::support::{Trace, context};
use crate::dispatch::{Dispatch, NoRules};
use crate::operation::video_content::{Direct, VideoContentRequest, VideoPorts};
use crate::operation::video_generation::Job;
use crate::operation::{CallResult, Operation};

impl VideoRouteView for Trace {
    fn is_recognized_model(&self, model: &str) -> bool {
        model == "cinema"
    }
    fn map_team_model(&self, model: &str, team_id: &str) -> Option<String> {
        (team_id == "studio" && model == "public").then(|| "cinema".to_owned())
    }
    fn team_public_model_names_has(&self, _model: &str) -> bool {
        false
    }
    fn model_names_has(&self, model: &str) -> bool {
        model == "private"
    }
    fn pass_through_all_models(&self) -> bool {
        false
    }
    fn has_default_or_pattern(&self) -> bool {
        false
    }
    fn deployment_names_has(&self, model: &str) -> bool {
        model == "sora"
    }
}

#[async_trait]
impl Direct for Trace {
    async fn content(&self, fields: VideoOptions) -> Result<Vec<u8>, VideoRouterError> {
        assert_eq!(fields.get("custom_llm_provider").unwrap(), "openai");
        self.push("sdk-content");
        Ok(vec![0, 255])
    }

    async fn remix(&self, fields: VideoOptions) -> Result<JsonValue, VideoRouterError> {
        assert_eq!(fields.get("prompt").unwrap(), "change");
        self.push("sdk-remix");
        Ok(JsonValue::from("new"))
    }

    async fn call(&self, job: Job, args: VideoCallArgs) -> Result<JsonValue, VideoRouterError> {
        assert_eq!(args.fields.get("custom_llm_provider").unwrap(), "openai");
        self.push(match job {
            Job::Generation => "sdk-generation",
            Job::List => "sdk-list",
            Job::Status => "sdk-status",
        });
        Ok(JsonValue::from(args.uploads.len()))
    }
}

type Answer = Result<VideoReply, VideoRouterError>;

fn record(trace: &Trace, label: &str, model: &str, args: &VideoCallArgs) {
    trace.push(label);
    assert_eq!(args.fields.get("video_id").unwrap(), "video_123");
    assert_eq!(args.specific_deployment, model == "sora");
    assert!(args.uploads.is_empty());
    trace.push(model);
}

fn routed(trace: &Trace, label: &str, model: &str, args: &VideoCallArgs) -> Answer {
    record(trace, label, model, args);
    if model == "fails" {
        return Err(VideoRouterError::Mapped {
            class: ErrorClass::NotFound(Box::new(ResponseDetails::for_provider(
                "gone".to_owned(),
                None,
                "openai",
            ))),
            message: "gone".to_owned(),
        });
    }
    if label == "router-content" {
        return Ok(VideoReply::Bytes(vec![0, 255]));
    }
    Ok(VideoReply::Json(JsonValue::from("new")))
}

#[async_trait]
impl VideoRouterCalls for Trace {
    async fn avideo_content(&self, model: &str, args: VideoCallArgs) -> Answer {
        routed(self, "router-content", model, &args)
    }

    async fn avideo_remix(&self, model: &str, args: VideoCallArgs) -> Answer {
        routed(self, "router-remix", model, &args)
    }
    async fn avideo_generation(&self, model: &str, args: VideoCallArgs) -> Answer {
        routed(self, "router-generation", model, &args)
    }
    async fn avideo_list(&self, model: &str, args: VideoCallArgs) -> Answer {
        routed(self, "router-list", model, &args)
    }
    async fn avideo_status(&self, model: &str, args: VideoCallArgs) -> Answer {
        routed(self, "router-status", model, &args)
    }
    async fn avideo_create_character(&self, model: &str, _args: VideoCallArgs) -> Answer {
        Err(VideoRouterError::not_found(
            VideoCallKind::CreateCharacter,
            model,
        ))
    }
    async fn avideo_get_character(&self, model: &str, _args: VideoCallArgs) -> Answer {
        Err(VideoRouterError::not_found(
            VideoCallKind::GetCharacter,
            model,
        ))
    }
    async fn avideo_edit(&self, model: &str, _args: VideoCallArgs) -> Answer {
        Err(VideoRouterError::not_found(VideoCallKind::Edit, model))
    }
    async fn avideo_extension(&self, model: &str, _args: VideoCallArgs) -> Answer {
        Err(VideoRouterError::not_found(VideoCallKind::Extension, model))
    }
}

pub(crate) fn request(trace: &Trace, model: Option<&str>) -> VideoContentRequest {
    let calls = Arc::new(trace.clone());
    let mut fields = VideoOptions::new();
    fields.insert("video_id".to_owned(), JsonValue::from("video_123"));
    fields.insert("custom_llm_provider".to_owned(), JsonValue::from("openai"));
    fields.insert("prompt".to_owned(), JsonValue::from("change"));
    if let Some(name) = model {
        fields.insert("model".to_owned(), JsonValue::from(name));
    }
    let view = Arc::clone(&calls);
    let router = Arc::clone(&calls);
    VideoContentRequest {
        fields,
        uploads: Vec::new(),
        view: Some(view),
        router: Some(VideoPorts {
            proxy: Some(router),
            users: Arc::new(UserPorts::default()),
        }),
        direct: calls,
        team_id: Some("studio".to_owned()),
        admin_without_team: false,
        user_model: None,
    }
}

// a request whose data carries user_config, with the given fake as its user router source
pub(crate) fn user_job(
    trace: &Trace,
    users: &Arc<UserPorts>,
    model: Option<&str>,
) -> VideoContentRequest {
    let mut job = request(trace, model);
    let document = serde_json::from_str::<JsonValue>(DOCUMENT).unwrap();
    job.fields.insert("user_config".to_owned(), document);
    job.router = Some(VideoPorts {
        proxy: Some(Arc::new(trace.clone())),
        users: Arc::<UserPorts>::clone(users),
    });
    job
}

#[tokio::test]
async fn user_config_runs_content_on_the_user_router() {
    let trace = Trace::default();
    let users = Arc::new(UserPorts::default());
    let job = user_job(&trace, &users, Some("private"));
    let bytes = super::execute(job, &context(None, SystemTime::UNIX_EPOCH))
        .await
        .unwrap();
    assert_eq!(bytes, b"user");
    users.assert_ran("avideo_content", "private");
    assert!(trace.steps().is_empty());
}

#[tokio::test]
async fn user_config_runs_without_a_proxy_router() {
    let trace = Trace::default();
    let users = Arc::new(UserPorts::default());
    let mut job = user_job(&trace, &users, Some("sora"));
    job.view = None;
    job.router = Some(VideoPorts {
        proxy: None,
        users: Arc::<UserPorts>::clone(&users),
    });
    let bytes = super::execute(job, &context(None, SystemTime::UNIX_EPOCH))
        .await
        .unwrap();
    assert_eq!(bytes, b"user");
    users.assert_ran("avideo_content", "sora");
    assert!(trace.steps().is_empty());
}

#[rstest]
#[tokio::test]
async fn user_config_refusal_answers_content_with_its_status(
    #[values("invalid", "build")] kind: &str,
) {
    let trace = Trace::default();
    let users = refusing(kind);
    let failure = super::execute(
        user_job(&trace, &users, Some("cinema")),
        &context(None, SystemTime::UNIX_EPOCH),
    )
    .await
    .unwrap_err();
    assert_refused(failure, kind, &users);
    assert!(trace.steps().is_empty());
}

#[tokio::test]
async fn user_config_without_ports_is_internal() {
    let trace = Trace::default();
    let users = Arc::new(UserPorts::default());
    let mut job = user_job(&trace, &users, Some("cinema"));
    job.router = None;
    let failure = super::execute(job, &context(None, SystemTime::UNIX_EPOCH))
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        DispatchError::Rejected { status: 500, .. }
    ));
    assert!(users.configs.lock().unwrap().is_empty());
}

#[rstest]
#[case::direct(None,&["sdk-content"])]
#[case::empty(Some(""),&["sdk-content"])]
#[case::configured(Some("cinema"),&["router-content","cinema"])]
#[case::mapped(Some("public"),&["router-content","cinema"])]
#[case::deployment(Some("sora"),&["router-content","sora"])]
#[tokio::test]
async fn video_entry_behavior(#[case] model: Option<&str>, #[case] expected: &[&str]) {
    let dispatch = Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog));
    let trace = Trace::default();
    let operation = Operation::VideoContent(request(&trace, model));
    let result = dispatch
        .execute(operation, &context(None, SystemTime::UNIX_EPOCH))
        .await
        .unwrap();
    assert!(matches!(result,CallResult::VideoContent(bytes) if bytes==[0,255]));
    assert_eq!(trace.steps(), expected);
}

#[rstest]
#[case::router_failure("fails",404,&["router-content","fails"])]
#[case::not_found("private",400,&[])]
#[tokio::test]
async fn content_failure(#[case] model: &str, #[case] expected: u16, #[case] steps: &[&str]) {
    let trace = Trace::default();
    let failure = super::execute(
        request(&trace, Some(model)),
        &context(None, SystemTime::UNIX_EPOCH),
    )
    .await
    .unwrap_err();
    assert!(matches!(failure, DispatchError::Rejected{status,..} if status==expected));
    assert_eq!(trace.steps(), steps);
}

#[rstest]
#[tokio::test]
async fn credential_shortcut(#[values("api_key", "api_base")] field: &str) {
    let trace = Trace::default();
    let mut job = request(&trace, Some("private"));
    job.fields.insert(field.to_owned(), JsonValue::Null);
    let result = super::execute(job, &context(None, SystemTime::UNIX_EPOCH))
        .await
        .unwrap();
    assert_eq!(result, [0, 255]);
    assert_eq!(trace.steps(), ["router-content", "private"]);
}

#[tokio::test]
async fn missing_router_is_internal() {
    let trace = Trace::default();
    let mut job = request(&trace, Some("cinema"));
    job.router = None;
    let failure = super::execute(job, &context(None, SystemTime::UNIX_EPOCH))
        .await
        .unwrap_err();
    assert!(
        matches!(failure, DispatchError::Rejected{status:500, message,..} if message.contains("avideo_content"))
    );
    assert!(trace.steps().is_empty());
}
