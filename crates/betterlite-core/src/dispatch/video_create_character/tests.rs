#![cfg(test)]

use futures_executor::block_on;
use futures_util::FutureExt as _;
use std::cell::Cell;
use std::sync::Arc;
use std::time::SystemTime;

use crate::api::video_router_calls::calls::VideoRouterCalls;
use crate::api::video_router_calls::route::{VideoRoute, VideoRouteView};
use crate::api::video_router_calls::tests::users::{DOCUMENT, UserPorts, assert_refused, refusing};
use crate::api::video_router_calls::types::VideoCallKind;
use crate::operation::video_create_character::Routing;
use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::videos::VideoOptions;
use rstest::rstest;
use uuid::Uuid;

use crate::api::video_router_calls::calls::VideoRouterError;
use crate::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use crate::dispatch::error::DispatchError;
use crate::operation::video_create_character::{Direct, VideoCreateCharacterRequest};

struct Unused;
#[async_trait]
impl Direct for Unused {
    async fn call(&self, _args: VideoCallArgs) -> Result<VideoReply, VideoRouterError> {
        panic!("no model should reach the SDK")
    }
}

#[test]
fn no_router_or_user_model() {
    let local = Cell::new(0_u8);
    let context = CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    })
    .with_dispatch(Some(&local), Some(&local));
    let request = VideoCreateCharacterRequest {
        args: VideoCallArgs {
            fields: VideoOptions::new(),
            uploads: Vec::new(),
            specific_deployment: false,
        },
        team_id: None,
        admin: false,
        user_model: None,
        direct: Arc::new(Unused),
        routing: None,
        users: Arc::new(UserPorts::default()),
    };
    let error = block_on(super::execute(request, &context).boxed()).unwrap_err();
    let DispatchError::Rejected {
        status, message, ..
    } = error
    else {
        panic!("expected a rejection")
    };
    assert_eq!(status, ProxyModelNotFoundError::STATUS.as_u16());
    assert!(message.contains("/videos/characters"));
}

struct Private;

impl VideoRouteView for Private {
    fn is_recognized_model(&self, _model: &str) -> bool {
        false
    }
    fn map_team_model(&self, _model: &str, _team_id: &str) -> Option<String> {
        None
    }
    fn team_public_model_names_has(&self, model: &str) -> bool {
        model == "team-model"
    }
    fn model_names_has(&self, _model: &str) -> bool {
        false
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

macro_rules! rejects {
    ($($method:ident),+) => {
        #[async_trait]
        impl VideoRouterCalls for Private {
            async fn avideo_create_character(&self,model:&str,args:VideoCallArgs)->Result<VideoReply,VideoRouterError>{
                assert_eq!(model,"team-model");
                assert!(!args.specific_deployment);
                Err(VideoRouterError::not_found(VideoCallKind::CreateCharacter,model))
            }
            $(async fn $method(&self,_model:&str,_args:VideoCallArgs)->Result<VideoReply,VideoRouterError>{
                panic!("unexpected router call")
            })+
        }
    };
}

rejects!(
    avideo_get_character,
    avideo_generation,
    avideo_list,
    avideo_status,
    avideo_content,
    avideo_remix,
    avideo_edit,
    avideo_extension
);

fn private_request() -> VideoCreateCharacterRequest {
    let mut fields = VideoOptions::new();
    fields.insert("model".to_owned(), JsonValue::from("team-model"));
    VideoCreateCharacterRequest {
        args: VideoCallArgs {
            fields,
            uploads: Vec::new(),
            specific_deployment: false,
        },
        team_id: None,
        admin: false,
        user_model: None,
        direct: Arc::new(Unused),
        routing: Some(Routing {
            view: Arc::new(Private),
            calls: Arc::new(Private),
        }),
        users: Arc::new(UserPorts::default()),
    }
}

// the proxy plan would pick its router with a specific deployment; the user's router takes the call instead
fn user_request(users: &Arc<UserPorts>) -> VideoCreateCharacterRequest {
    let mut request = private_request();
    request.admin = true;
    request.args.specific_deployment = true;
    let fields = &mut request.args.fields;
    fields.insert("prompt".to_owned(), JsonValue::from("change"));
    let document = serde_json::from_str::<JsonValue>(DOCUMENT).unwrap();
    fields.insert("user_config".to_owned(), document);
    request.users = Arc::<UserPorts>::clone(users);
    request
}

fn call_context() -> CallContext<'static> {
    CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    })
}

#[tokio::test]
async fn user_config_runs_create_character_on_the_user_router() {
    let users = Arc::new(UserPorts::default());
    let reply = super::execute(user_request(&users), &call_context())
        .await
        .unwrap();
    assert_eq!(reply, VideoReply::Json(JsonValue::from("user")));
    users.assert_ran("avideo_create_character", "team-model");
}

#[rstest]
#[tokio::test]
async fn user_config_refusal_answers_create_character_with_its_status(
    #[values("invalid", "build")] kind: &str,
) {
    let users = refusing(kind);
    let failure = super::execute(user_request(&users), &call_context())
        .await
        .unwrap_err();
    assert_refused(failure, kind, &users);
}

#[tokio::test]
async fn user_config_on_a_route_without_a_character_call_is_not_found() {
    let users = Arc::new(UserPorts::default());
    let plan = VideoRoute::UserConfig {
        model: "team-model".to_owned(),
    };
    let error = super::dispatch(user_request(&users), plan, VideoCallKind::List)
        .await
        .unwrap_err();
    assert!(matches!(error, VideoRouterError::NotFound(_)));
    assert!(users.calls.lock().unwrap().is_empty());
}

#[test]
fn private_model_and_key_shortcuts() {
    let mut request = private_request();
    let kind = VideoCallKind::CreateCharacter;
    assert_eq!(request.plan(kind), VideoRoute::Direct);
    request.admin = true;
    assert!(matches!(request.plan(kind), VideoRoute::Router { .. }));
    request.team_id = Some("team".to_owned());
    assert_eq!(request.plan(kind), VideoRoute::Direct);
    request
        .args
        .fields
        .insert("api_key".to_owned(), JsonValue::from("sk-custom"));
    assert!(matches!(request.plan(kind), VideoRoute::Router { .. }));
    request.routing = None;
    assert_eq!(request.plan(kind), VideoRoute::Direct);
}

#[tokio::test]
async fn router_failure_never_retries_sdk() {
    let mut request = private_request();
    request.admin = true;
    let context = CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
    let error = super::execute(request, &context).await.unwrap_err();
    assert!(matches!(error, DispatchError::Rejected{message,..} if message.contains("team-model")));
}

#[tokio::test]
async fn non_character_route_is_rejected() {
    let request = private_request();
    let plan = VideoRoute::Router {
        model: "team-model".to_owned(),
        specific_deployment: false,
    };
    let error = super::dispatch(request, plan, VideoCallKind::List)
        .await
        .unwrap_err();
    assert!(matches!(error, VideoRouterError::NotFound(_)));
}
