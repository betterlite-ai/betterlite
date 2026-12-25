#![cfg(test)]
use super::super::{
    BedrockAgentPrepared, BedrockAgentRequest, BedrockAgentResult, DispatchError, Surface, buffered,
};
use super::{
    CLAUDE, PLATFORM,
    fixture::{Fixture, inputs, send_reply},
};
use crate::bedrock_dispatch::{
    BedrockChatResult, platform::live_platform_environment, transform::Inputs, wire,
};
use crate::operation::{ChatOperation, OperationError};
use crate::prepared::deployment::Deployment;
use betterlite_bedrock::agentcore_stream::transport::StreamHead;
use betterlite_bedrock::claude_platform_inputs::{OVERRIDE_PARAMS_KEY, body::PlatformWarning};
use betterlite_bedrock::model_routes::{ParamMap, ParamValue};
use betterlite_config::sections::claude_platform_inputs::{PlatformValue, UnsupportedParams};
use betterlite_http::error::HttpError;
use betterlite_models::controls::control_options::ControlOptions;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use http::HeaderMap;
use rstest::rstest;
use serde::Deserialize;
use std::sync::{Arc, Mutex};

#[rstest]
#[case::exact_limit(3)]
#[case::over_limit(2)]
#[tokio::test]
async fn response_limit(#[case] limit: usize) {
    let head = StreamHead {
        status: 200,
        headers: HeaderMap::new(),
        chunks: stream::iter([Ok(vec![1, 2]), Ok(vec![3])]).boxed(),
    };
    let result = buffered(head, limit).await;
    if limit == 3 {
        assert_eq!(result.unwrap().body, [1, 2, 3]);
    } else {
        assert!(matches!(result, Err(HttpError::TooLarge { limit: 2 })));
    }
}

#[rstest]
#[case::stream(399)]
#[case::error(400)]
#[tokio::test]
async fn platform_stream(#[case] status: u16) {
    let settings = inputs(PLATFORM);
    let events = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_a\",\"role\":\"assistant\",\"model\":\"claude\",\"content\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"live\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        "data: [DONE]\n\n"
    );
    let fixture = Fixture {
        status,
        sent: Mutex::new(None),
        media: "text/event-stream",
        bytes: events.as_bytes().to_vec(),
    };
    let (sent, result) = send_reply(&settings, CLAUDE, Surface::Stream, fixture).await;
    assert!(sent.unwrap().stream);
    if status == 400 {
        assert!(
            matches!(result, Err(DispatchError::Operation(OperationError::Provider { response })) if response.status == 400)
        );
        throttled(&settings, CLAUDE, Surface::Stream).await;
    } else {
        let BedrockAgentResult::Chat(BedrockChatResult::Stream(frames), warnings) = result.unwrap()
        else {
            panic!("expected a stream")
        };
        let text =
            String::from_utf8(frames.try_collect::<Vec<_>>().await.unwrap().concat()).unwrap();
        assert!(text.contains("live"));
        assert_eq!(warnings.len(), 1);
    }
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ParamMap,
}

pub(super) async fn throttled(settings: &Deployment, source: &str, surface: Surface) {
    let fixture = Fixture {
        status: 400,
        sent: Mutex::new(None),
        media: "application/json",
        bytes: br#"{"message":"ThrottlingException: slow down"}"#.to_vec(),
    };
    let (sent, result) = send_reply(settings, source, surface, fixture).await;
    assert!(sent.is_some());
    let Err(DispatchError::Operation(OperationError::Provider { response })) = result else {
        panic!("missing mapped provider failure")
    };
    assert_eq!(response.status, 429);
    let ErrorEnvelope { error } = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(
        error.get("type"),
        Some(&ParamValue::Text("throttling_error".to_owned()))
    );
    assert_eq!(error.get("param"), Some(&ParamValue::Null));
    assert_eq!(error.get("code"), Some(&ParamValue::Text("429".to_owned())));
}

pub(super) async fn null_override(surface: Surface) {
    let mut deployment = inputs(PLATFORM);
    let shared = Arc::get_mut(deployment.anthropic.as_mut().unwrap()).unwrap();
    let platform = &mut shared.bedrock.as_mut().unwrap().platform;
    let configured = platform.deployments.first_mut().unwrap();
    let name = "temperature".to_owned();
    configured.unsupported_params = Some(UnsupportedParams::List(vec![PlatformValue::Text(
        name.clone(),
    )]));
    let source = r#"{"messages":[{"role":"user","content":"hello"}],"max_tokens":5,"temperature":0.5,"claude_platform_unsupported_params":null}"#;
    let chat = ChatOperation {
        model: deployment.model.clone(),
        request: serde_json::from_str(source).unwrap(),
        control: ControlOptions::default(),
    };
    let BedrockAgentPrepared(mut inner) =
        BedrockAgentRequest::prepare(chat, surface, &deployment).unwrap();
    // The HTTP entry drops nulls, but a normalized completion may still carry an explicit null.
    inner
        .completion
        .optional
        .insert(OVERRIDE_PARAMS_KEY.to_owned(), ParamValue::Null);
    let (runtime_shared, runtime, index) = deployment.bedrock().unwrap();
    let request = Inputs {
        runtime,
        index,
        chat: &inner.chat,
        call: &inner.completion,
        deployment: &deployment,
        platform: &live_platform_environment(
            &runtime_shared.secrets,
            &inner.completion,
            runtime,
            index,
        )
        .await
        .unwrap(),
    };
    let signed = wire::request(runtime_shared, &request).await.unwrap();
    let body: ParamMap = serde_json::from_slice(&signed.request.body).unwrap();
    assert!(!body.contains_key(&name));
    assert!(!body.contains_key(OVERRIDE_PARAMS_KEY));
    assert_eq!(
        signed.warnings,
        [PlatformWarning::DroppedUnsupported { params: vec![name] }]
    );
}
