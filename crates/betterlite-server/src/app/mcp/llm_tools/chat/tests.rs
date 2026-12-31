#![cfg(test)]

use std::time::UNIX_EPOCH;

use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_error::envelope::WireField;
use betterlite_http::error::{FailureMapping, HttpError, StreamReadError};
use betterlite_http::proxy::UpstreamResponse;
use http::HeaderMap;
use rstest::rstest;
use uuid::Uuid;

use super::{
    CallMode, ChatError, ChatMcpError, IndexMap, InitialCall, JsonValue, Plan, TransportError,
    encode_chunk,
};

#[test]
fn empty_listing_frame() {
    let context = CallContext::start(CallInputs {
        now: || UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
    let plan = Plan {
        initial: InitialCall {
            model: "mcp-model".to_owned(),
            messages: Vec::new(),
            tools: None,
            stream: true,
            skip_mcp_handler: true,
            mock_tool_calls: None,
            parameters: IndexMap::new(),
        },
        request: serde_json::from_str("{}").unwrap(),
        follow_up: None,
        mode: CallMode::Metadata,
        openai_tools: Vec::new(),
        discovery: None,
        call_state: *context.view().state,
        diagnostics: Vec::new(),
    };
    let chunk = serde_json::from_str(
        r#"{"hidden_params":{"private":true},"choices":[{"finish_reason":"stop","delta":{"provider_specific_fields":{"existing":true}}}]}"#,
    )
    .unwrap();
    let bytes = encode_chunk(&plan, chunk).unwrap();
    let frame = str::from_utf8(&bytes).unwrap();
    let data = frame.strip_prefix("data: ").unwrap();
    let payload: JsonValue = serde_json::from_str(data.strip_suffix("\n\n").unwrap()).unwrap();
    assert!(payload.get("hidden_params").is_none());
    assert!(payload.get("provider_specific_fields").is_none());
    let metadata = &payload["choices"][0]["delta"]["provider_specific_fields"];
    assert_eq!(metadata["existing"].as_bool(), Some(true));
    assert!(metadata.get("mcp_list_tools").is_none());
}

#[rstest]
#[case::throttled(429, r#""quota""#)]
#[case::bad_request(400, "429")]
fn follow_up_provider_fields(#[case] status: u16, #[case] code: &str) {
    let body = format!(
        r#"{{"error":{{"code":{code},"message":"private refusal","param":"model","type":"requests","extra":"secret"}}}}"#
    );
    let response = UpstreamResponse {
        status,
        body: body.into_bytes(),
        headers: HeaderMap::new(),
    };
    let failed = ChatMcpError::Completion(ChatError::Provider {
        response: Box::new(response),
    });
    let read = StreamReadError::from(failed);
    assert!(!read.to_string().contains("private"));
    let StreamReadError::Provider(cause) = read else {
        panic!("expected provider answer");
    };
    assert_eq!(cause.status, Some(status));
    assert_eq!(cause.error_type, WireField::Text("requests".to_owned()));
    assert_eq!(cause.param, WireField::Text("model".to_owned()));
    assert_eq!(cause.message, "private refusal");
    assert_eq!(cause.mapping, FailureMapping::Raw);
}

#[test]
fn follow_up_read_errors() {
    let broken = ChatError::Http {
        source: TransportError::BodyTooLarge { limit: 87 },
    };
    let read = StreamReadError::from(ChatMcpError::Completion(broken));
    assert!(matches!(
        read,
        StreamReadError::Connection(TransportError::BodyTooLarge { limit: 87 })
    ));
    let late = StreamReadError::from(ChatMcpError::Completion(ChatError::Timeout));
    assert!(matches!(
        late,
        StreamReadError::Transport(HttpError::Timeout)
    ));
    let json = serde_json::from_slice::<bool>(b"").unwrap_err();
    let local = StreamReadError::from(ChatMcpError::Record(json));
    assert!(matches!(local, StreamReadError::Encode(source) if source.is_eof()));
    let missing = StreamReadError::from(ChatMcpError::Completion(ChatError::MissingApiKey));
    assert!(
        matches!(missing, StreamReadError::Local(source) if source.get_ref().unwrap().is::<ChatMcpError>())
    );
}
