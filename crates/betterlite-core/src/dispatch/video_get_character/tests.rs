#![cfg(test)]

use futures_executor::block_on;
use futures_util::FutureExt as _;
use std::cell::Cell;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_openai::videos::VideoOptions;
use uuid::Uuid;

use crate::api::video_router_calls::calls::VideoRouterError;
use crate::api::video_router_calls::tests::users::{DOCUMENT, UserPorts, assert_refused, refusing};
use crate::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use crate::operation::video_create_character::Direct;
use crate::operation::video_get_character::VideoGetCharacterRequest;
use rstest::rstest;

struct Echo;
#[async_trait]
impl Direct for Echo {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, VideoRouterError> {
        Ok(VideoReply::Json(JsonValue::Object(args.fields)))
    }
}

#[test]
fn user_model_selects_sdk() {
    let local = Cell::new(0_u8);
    let context = CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    })
    .with_dispatch(Some(&local), Some(&local));
    let mut fields = VideoOptions::new();
    fields.insert("character_id".to_owned(), JsonValue::from("char_9"));
    let request = VideoGetCharacterRequest {
        args: VideoCallArgs {
            fields: fields.clone(),
            uploads: Vec::new(),
            specific_deployment: false,
        },
        team_id: None,
        admin: false,
        user_model: Some("m1".to_owned()),
        direct: Arc::new(Echo),
        routing: None,
        users: Arc::new(UserPorts::default()),
    };
    let result = block_on(super::execute(request, &context).boxed()).unwrap();
    assert_eq!(result, VideoReply::Json(JsonValue::Object(fields)));
}

// no proxy router and a CLI --model, where the proxy plan would call the SDK
fn user_request(users: &Arc<UserPorts>) -> VideoGetCharacterRequest {
    let mut fields = VideoOptions::new();
    fields.insert("character_id".to_owned(), JsonValue::from("char_9"));
    fields.insert("model".to_owned(), JsonValue::from("user-video"));
    fields.insert("prompt".to_owned(), JsonValue::from("change"));
    let document = serde_json::from_str::<JsonValue>(DOCUMENT).unwrap();
    fields.insert("user_config".to_owned(), document);
    VideoGetCharacterRequest {
        args: VideoCallArgs {
            fields,
            uploads: Vec::new(),
            specific_deployment: true,
        },
        team_id: None,
        admin: false,
        user_model: Some("m1".to_owned()),
        direct: Arc::new(Echo),
        routing: None,
        users: Arc::<UserPorts>::clone(users),
    }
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
async fn user_config_runs_get_character_on_the_user_router() {
    let users = Arc::new(UserPorts::default());
    let reply = super::execute(user_request(&users), &call_context())
        .await
        .unwrap();
    assert_eq!(reply, VideoReply::Json(JsonValue::from("user")));
    users.assert_ran("avideo_get_character", "user-video");
}

#[rstest]
#[tokio::test]
async fn user_config_refusal_answers_get_character_with_its_status(
    #[values("invalid", "build")] kind: &str,
) {
    let users = refusing(kind);
    let failure = super::execute(user_request(&users), &call_context())
        .await
        .unwrap_err();
    assert_refused(failure, kind, &users);
}
