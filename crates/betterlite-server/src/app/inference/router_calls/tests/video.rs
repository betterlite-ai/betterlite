#![cfg(test)]

use std::sync::Arc;

use betterlite_core::api::video_router_calls::calls::VideoRouterCalls as _;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_video::RouterVideo;
use rstest::rstest;

use super::{EMBED_CONFIG, answering_upstream, installed, router_calls};

#[rstest]
#[case::video("avideo_generation")]
#[case::video_status("avideo_status")]
#[case::video_list("avideo_list")]
#[case::video_content("avideo_content")]
#[case::video_remix("avideo_remix")]
#[case::video_create_character("avideo_create_character")]
#[case::video_get_character("avideo_get_character")]
#[case::video_edit("avideo_edit")]
#[case::video_extension("avideo_extension")]
#[tokio::test]
async fn video_calls_require_a_model(#[case] call_type: &str) {
    let calls = router_calls(&installed(EMBED_CONFIG)).unwrap();
    let answer = calls
        .generic
        .generic_call(GenericRequest {
            call_type: String::from(call_type),
            args: RequestMap::new(),
            logging: None,
            caller: None,
        })
        .await;
    let Err(GenericError::Failed(error)) = answer else {
        panic!("the {call_type} call should reach the generic attempt");
    };
    assert!(matches!(error.cause, FailureCause::Argument { key, .. } if key == "model"));
}

#[rstest]
#[tokio::test]
async fn video_router_uses_the_deployment_provider() {
    let upstream = answering_upstream(
        r#"{"object":"video","id":"video_1","status":"completed","created_at":1,"model":"sora-2"}"#,
    );
    let config = format!(
        "model_list:\n  - model_name: movies\n    litellm_params:\n      model: openai/sora-2\n      api_base: http://{}/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n",
        upstream.address
    );
    let state = installed(&config);
    let calls = router_calls(&state).unwrap();
    let router = RouterVideo::new(Arc::clone(&calls.generic));
    let args = VideoCallArgs {
        fields: serde_json::from_str(
            r#"{"video_id":"video_1","custom_llm_provider":"invalid","client":"ignored"}"#,
        )
        .unwrap(),
        uploads: Vec::new(),
        specific_deployment: false,
    };
    let VideoReply::Json(video) = router.avideo_status("movies", args).await.unwrap() else {
        panic!("expected a video object")
    };
    assert_eq!(video["status"], "completed");
    let received = upstream.finish().unwrap();
    assert_eq!(received.line, "GET /v1/videos/video_1 HTTP/1.1");
    assert!(received.head.contains("Bearer deployment-key"));
}
