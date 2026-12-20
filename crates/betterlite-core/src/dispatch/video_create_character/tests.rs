#![cfg(test)]

use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::videos::VideoOptions;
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

#[tokio::test]
async fn no_router_or_user_model() {
    let context = CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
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
    };
    let error = super::execute(request, &context).await.unwrap_err();
    let DispatchError::Rejected {
        status, message, ..
    } = error
    else {
        panic!("expected a rejection")
    };
    assert_eq!(status, ProxyModelNotFoundError::STATUS.as_u16());
    assert!(message.contains("/videos/characters"));
}
