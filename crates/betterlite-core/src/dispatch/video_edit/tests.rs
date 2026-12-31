#![cfg(test)]

use crate::api::bfl::edit::media::SuppliedMedia;
use crate::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use crate::api::video_router_calls::route::VideoRouteView;
use crate::api::video_router_calls::tests::users::{DOCUMENT, UserPorts, assert_refused, refusing};
use crate::api::video_router_calls::types::{
    VideoCallArgs, VideoCallKind, VideoReply, VideoUpload,
};
use crate::dispatch::error::DispatchError;
use crate::dispatch::log::TracingCallLog;
use crate::dispatch::{Dispatch, NoRules};
use crate::operation::video_edit::{Calls, Input, Job, Routing, VideoEditRequest, invalid};
use crate::operation::{CallResult, Operation};
use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_error::envelope::WireField;
use betterlite_models::decisions::Json;
use betterlite_openai::videos::VideoOptions;
use rstest::rstest;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use uuid::Uuid;

#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

#[async_trait]
impl Calls for Recorder {
    async fn invoke(&self, input: Input<'_>) -> Result<VideoReply, VideoRouterError> {
        let (kind, prompt, id, kwargs) = match input {
            Input::Edit(call) => {
                assert_eq!(call.video, Some(&SuppliedMedia::Bytes(vec![9])));
                assert_eq!(call.custom_llm_provider, Some("openai"));
                assert_eq!(call.extra_headers.unwrap().get("a").unwrap(), "b");
                assert_eq!(call.extra_query.unwrap().get("q"), Some(&Json::Bool(true)));
                assert_eq!(call.extra_body.unwrap().get("skin"), Some(&Json::Null));
                assert_eq!(call.timeout, Some(Duration::from_millis(1500)));
                ("edit", call.prompt, call.video_id, call.kwargs)
            }
            Input::Extension(call) => {
                assert_eq!(call.seconds, "005");
                assert_eq!(call.custom_llm_provider, Some("openai"));
                assert_eq!(call.timeout, Some(Duration::from_millis(1500)));
                assert_eq!(call.extra_headers.unwrap().get("a").unwrap(), "b");
                assert_eq!(call.extra_query.unwrap().get("q"), Some(&Json::Bool(true)));
                assert_eq!(call.extra_body.unwrap().get("skin"), Some(&Json::Null));
                ("extension", call.prompt, call.video_id, call.kwargs)
            }
        };
        assert_eq!((prompt, id), ("paint", "v"));
        assert_eq!(kwargs.get("user"), Some(&Json::Text("u".to_owned())));
        assert_eq!(kwargs.get("litellm_logging_obj"), Some(&Json::Bool(true)));
        self.0.lock().unwrap().push(kind.to_owned());
        Ok(VideoReply::Json(serde_json::to_value(kwargs).unwrap()))
    }
}

fn arguments(kind: &str, model: Option<&str>) -> VideoCallArgs {
    let data = r#"{"prompt":"paint","video_id":"v","user":"u","custom_llm_provider":"openai","extra_headers":{"a":"b"},"extra_query":{"q":true},"extra_body":{"skin":null},"timeout":1.5,"litellm_logging_obj":true}"#;
    let mut fields = serde_json::from_str::<VideoOptions>(data).unwrap();
    if let Some(name) = model {
        fields.insert("model".to_owned(), JsonValue::from(name));
    }
    let mut uploads = Vec::new();
    if kind == "edit" {
        uploads.push(VideoUpload {
            field: "video".to_owned(),
            filename: "a.mp4".to_owned(),
            content_type: None,
            bytes: vec![9],
        });
    } else {
        fields.insert("seconds".to_owned(), JsonValue::from("005"));
    }
    VideoCallArgs {
        fields,
        uploads,
        specific_deployment: false,
    }
}

pub(in crate::dispatch) async fn exercise(kind: &str, model: Option<&str>) {
    let recorder = Arc::new(Recorder::default());
    let request = VideoEditRequest {
        args: arguments(kind, model),
        direct: Arc::<Recorder>::clone(&recorder),
        routing: None,
        users: Arc::new(UserPorts::default()),
        user_model: Some("default".to_owned()),
        team: None,
        admin: false,
    };
    let op = if kind == "edit" {
        Operation::VideoEdit(request)
    } else {
        Operation::VideoExtension(request)
    };
    let context = CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
    let dispatch = Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog));
    let reply = dispatch.execute(op, &context).await.unwrap();
    let body = json_reply(reply, kind);
    assert_eq!(body.get("model").and_then(JsonValue::as_str), model);
    assert_eq!(
        body.as_object().unwrap().len(),
        if model.is_some() { 3 } else { 2 }
    );
    assert_eq!(*recorder.0.lock().unwrap(), [kind]);
}

fn json_reply(reply: CallResult, kind: &str) -> JsonValue {
    if kind == "edit" {
        let CallResult::VideoEdit(VideoReply::Json(value)) = reply else {
            panic!("expected a JSON video edit reply");
        };
        value
    } else {
        let CallResult::VideoExtension(VideoReply::Json(value)) = reply else {
            panic!("expected a JSON video extension reply");
        };
        value
    }
}

#[rstest]
#[case::no_model(None)]
#[case::model(Some("named"))]
#[tokio::test]
async fn video_entry_behavior(#[case] model: Option<&str>) {
    exercise("edit", model).await;
}

struct View;

impl VideoRouteView for View {
    fn is_recognized_model(&self, model: &str) -> bool {
        model == "cinema"
    }
    fn map_team_model(&self, model: &str, team_id: &str) -> Option<String> {
        assert_eq!(team_id, "team");
        (model == "mapped").then(|| "cinema".to_owned())
    }
    fn team_public_model_names_has(&self, model: &str) -> bool {
        model == "public"
    }
    fn model_names_has(&self, model: &str) -> bool {
        model == "denied"
    }
    fn pass_through_all_models(&self) -> bool {
        true
    }
    fn has_default_or_pattern(&self) -> bool {
        false
    }
    fn deployment_names_has(&self, _model: &str) -> bool {
        false
    }
}

macro_rules! refusing_router {
    ($($method:ident),+) => {
        #[async_trait]
        impl VideoRouterCalls for Recorder {
            $(async fn $method(&self, model: &str, args: VideoCallArgs) -> Result<VideoReply, VideoRouterError> {
                assert_eq!(args.fields.get("model").unwrap(), model);
                assert!(!args.specific_deployment);
                self.0.lock().unwrap().push(format!("{} {model}", stringify!($method)));
                Err(invalid("rejected".to_owned()))
            })+
        }
    };
}

refusing_router!(
    avideo_generation,
    avideo_list,
    avideo_status,
    avideo_content,
    avideo_remix,
    avideo_create_character,
    avideo_get_character,
    avideo_edit,
    avideo_extension
);

#[rstest]
#[case::router_edit("cinema", false, None, "avideo_edit cinema")]
#[case::router_extension("mapped", false, Some("team"), "avideo_extension cinema")]
#[case::admin("public", true, None, "avideo_edit public")]
#[case::member("public", false, None, "edit")]
#[case::team_admin("public", true, Some("team"), "edit")]
#[case::missing("denied", false, None, "")]
#[tokio::test]
async fn router_choice(
    #[case] model: &str,
    #[case] admin: bool,
    #[case] team: Option<&str>,
    #[case] expected: &str,
) {
    let calls = Arc::new(Recorder::default());
    let request = VideoEditRequest {
        args: arguments("edit", Some(model)),
        direct: Arc::<Recorder>::clone(&calls),
        routing: Some(Routing {
            view: Arc::new(View),
            calls: Arc::<Recorder>::clone(&calls),
        }),
        users: Arc::new(UserPorts::default()),
        user_model: None,
        team: team.map(str::to_owned),
        admin,
    };
    let result = if model == "mapped" {
        super::route(request, Job::Extension, VideoCallKind::Extension).await
    } else {
        super::route(request, Job::Edit, VideoCallKind::Edit).await
    };
    if expected.is_empty() {
        assert!(matches!(result, Err(VideoRouterError::NotFound(_))));
        assert!(calls.0.lock().unwrap().is_empty());
        return;
    }
    if expected == "edit" {
        result.unwrap();
    } else {
        assert_eq!(result.unwrap_err().to_string(), "rejected");
    }
    assert_eq!(*calls.0.lock().unwrap(), [expected]);
}

#[rstest]
#[case::api_key("api_key")]
#[case::base("api_base")]
#[tokio::test]
async fn explicit_credentials(#[case] name: &str) {
    let mut args = arguments("edit", Some("named"));
    args.fields
        .insert(name.to_owned(), JsonValue::from("given"));
    let request = VideoEditRequest {
        args,
        direct: Arc::new(Recorder::default()),
        routing: None,
        users: Arc::new(UserPorts::default()),
        user_model: None,
        team: None,
        admin: false,
    };
    let reply = super::route(request, Job::Edit, VideoCallKind::Edit)
        .await
        .unwrap();
    let VideoReply::Json(value) = reply else {
        panic!("missing JSON")
    };
    assert_eq!(value.get(name).unwrap(), "given");
}

// the proxy plan would pick its router for cinema; the user's router takes the call and the proxy's gets none
pub(in crate::dispatch) async fn run_user_config(
    kind: &str,
    users: &Arc<UserPorts>,
) -> Result<CallResult, DispatchError> {
    let proxy = Arc::new(Recorder::default());
    let mut args = arguments(kind, Some("cinema"));
    args.specific_deployment = true;
    args.fields
        .insert("prompt".to_owned(), JsonValue::from("change"));
    let document = serde_json::from_str::<JsonValue>(DOCUMENT).unwrap();
    args.fields.insert("user_config".to_owned(), document);
    let request = VideoEditRequest {
        args,
        direct: Arc::<Recorder>::clone(&proxy),
        routing: Some(Routing {
            view: Arc::new(View),
            calls: Arc::<Recorder>::clone(&proxy),
        }),
        users: Arc::<UserPorts>::clone(users),
        user_model: None,
        team: None,
        admin: false,
    };
    let operation = if kind == "edit" {
        Operation::VideoEdit(request)
    } else {
        Operation::VideoExtension(request)
    };
    let context = CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
    let dispatch = Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog));
    let result = dispatch.execute(operation, &context).await;
    assert!(proxy.0.lock().unwrap().is_empty());
    result
}

#[tokio::test]
async fn user_config_runs_edit_on_the_user_router() {
    let users = Arc::new(UserPorts::default());
    let reply = run_user_config("edit", &users).await.unwrap();
    assert!(matches!(reply, CallResult::VideoEdit(VideoReply::Json(value)) if value == "user"));
    users.assert_ran("avideo_edit", "cinema");
}

#[rstest]
#[tokio::test]
async fn user_config_refusal_answers_edit_with_its_status(
    #[values("invalid", "build")] kind: &str,
) {
    let users = refusing(kind);
    let Err(failure) = run_user_config("edit", &users).await else {
        panic!("a refused user_config answers an error");
    };
    assert_refused(failure, kind, &users);
}

#[test]
fn rejection_fields() {
    assert_eq!(
        super::text(WireField::Text("seconds".to_owned())).as_deref(),
        Some("seconds")
    );
    assert_eq!(super::text(WireField::Null), None);
    assert_eq!(super::text(WireField::MISSING), None);
    let error = super::rejected(invalid("missing prompt".to_owned()));
    let DispatchError::Rejected {
        status, message, ..
    } = error
    else {
        panic!("expected a rejection")
    };
    assert_eq!(status, 400);
    assert_eq!(message, "missing prompt");
}
