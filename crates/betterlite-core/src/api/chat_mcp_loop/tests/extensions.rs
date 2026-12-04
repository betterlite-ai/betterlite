#![cfg(test)]

use betterlite_models::decisions::Json;
use futures_util::StreamExt as _;
use rstest::rstest;

use super::super::records::ChatMcpLoopResult;
use super::support::{Fixture, completion};

#[rstest]
#[case::absent(None, false)]
#[case::null(Some("null"), false)]
#[case::empty(Some("{}"), true)]
#[case::populated(Some(r#"{"reasoning":"kept","optional":null}"#), true)]
#[tokio::test]
async fn followup_preserves_extensions(#[case] raw: Option<&str>, #[case] retained: bool) {
    let mut fixture = Fixture::new(false);
    fixture.call.messages.push(fixture.call.messages[0].clone());
    let ChatMcpLoopResult::Completion(mut initial) = completion(true) else {
        panic!("completion")
    };
    let fields = &mut initial.choices[0].message.passthrough;
    fields.clear();
    if let Some(value) = raw {
        fields.insert(
            "provider_specific_fields".to_owned(),
            serde_json::from_str(value).unwrap(),
        );
    }
    fields.insert(
        "reasoning_content".to_owned(),
        serde_json::from_str(r#""reasoning""#).unwrap(),
    );
    fields.insert(
        "audio".to_owned(),
        serde_json::from_str(r#"{"id":"audio","data":null}"#).unwrap(),
    );
    fixture
        .run(ChatMcpLoopResult::Completion(initial))
        .await
        .unwrap();
    let requests = fixture.calls.lock().unwrap();
    assert_eq!(&requests[0].messages[..2], fixture.call.messages.as_slice());
    let assistant = &requests[0].messages[2].passthrough;
    assert_eq!(assistant["reasoning_content"], "reasoning");
    assert_eq!(assistant["audio"]["id"], "audio");
    assert!(assistant["audio"].get("data").is_none());
    assert_eq!(assistant.contains_key("provider_specific_fields"), retained);
    if retained {
        let expected: Json = serde_json::from_str(raw.unwrap()).unwrap();
        let actual: Json =
            serde_json::from_value(assistant["provider_specific_fields"].clone()).unwrap();
        assert_eq!(actual, expected);
    }
    drop(requests);
}

#[tokio::test]
async fn streamed_followup_preserves_tool_metadata() {
    let fixture = Fixture::new(true);
    let ChatMcpLoopResult::Stream(mut response) =
        fixture.run(fixture.initial_stream()).await.unwrap()
    else {
        panic!("stream")
    };
    let first = response.next().await.unwrap().unwrap();
    while let Some(item) = response.next().await {
        item.unwrap();
    }
    let requests = fixture.calls.lock().unwrap();
    let fields = &requests[0].messages[1].passthrough["provider_specific_fields"];
    assert_eq!(
        fields,
        &serde_json::to_value(
            first.choices[0]
                .delta
                .provider_specific_fields
                .as_ref()
                .unwrap()
        )
        .unwrap()
    );
    assert_eq!(fields["mcp_list_tools"][0]["function"]["name"], "lookup");
    drop(requests);
}
