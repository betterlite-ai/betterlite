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
use crate::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use crate::operation::video_create_character::Direct;
use crate::operation::video_get_character::VideoGetCharacterRequest;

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
    };
    let result = block_on(super::execute(request, &context).boxed()).unwrap();
    assert_eq!(result, VideoReply::Json(JsonValue::Object(fields)));
}
