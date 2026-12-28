#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_generic::ANTHROPIC_MESSAGES;
use rstest::rstest;

use super::{generic_executors, video_entries};
use crate::completion::setup::outbound_client;
use crate::messages::session::MessagesCore;
use crate::router_call::convert::{NativeErrorPayload, generic_request};
use betterlite_sdk::router_video::executor::{VideoEntry, video_executors};

#[rstest]
fn video_names_follow_messages_once_each() {
    let client = outbound_client(&BTreeMap::new()).unwrap();
    let entries = generic_executors(&client).unwrap();
    let names = std::iter::once(ANTHROPIC_MESSAGES)
        .chain(entries.additional.iter().map(|(name, _)| name.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "anthropic_messages",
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

struct Refused;

#[async_trait]
impl VideoEntry for Refused {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, ErrorClass> {
        assert_eq!(args.fields["video_id"], "vid_1");
        let details = ResponseDetails::for_provider("bad video".to_owned(), None, "openai");
        Err(ErrorClass::BadRequest(Box::new(details)))
    }
}

#[rstest]
#[tokio::test]
async fn video_sdk_failure_keeps_class_and_message() {
    let client = outbound_client(&BTreeMap::new()).unwrap();
    let messages = MessagesCore::build("{}").unwrap();
    let mut entries = video_entries(&client, &messages).unwrap();
    entries.status = Arc::new(Refused);
    let registered = GenericExecutors::new(video_executors(entries)).unwrap();
    let request =
        generic_request(r#"{"call_type":"avideo_status","args":{"video_id":"vid_1"}}"#).unwrap();
    let executor = registered.executor(&request.call_type).unwrap();
    let Err(error) = executor.call(request).await else {
        panic!("the SDK refused this video")
    };
    let native = NativeErrorPayload::from_generic_error(&error);
    assert_eq!(native.kind, "BadRequestError");
    assert_eq!(native.status_code, Some(400));
    assert_eq!(native.message, "bad video");
    assert_eq!(native.llm_provider.as_deref(), Some("openai"));
}
