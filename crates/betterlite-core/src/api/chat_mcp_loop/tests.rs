#![cfg(test)]

use std::iter::repeat_n;

use futures_util::StreamExt as _;
use rstest::rstest;

use super::records::ChatMcpLoopResult;
mod diagnostics;
mod extensions;
mod ports;
mod support;

use self::support::{Fixture, ReplyMode, chunk, completion};
use super::error::ChatMcpError;
use crate::api::api_boundaries::ApiLimitError;
use betterlite_openai::chat::MessageContent;
use betterlite_openai::chat::execution::ChatError;
use betterlite_prompts::arguments::json::Json;
use futures_util::stream;

#[tokio::test]
async fn chat_mcp_tool_loop() {
    let fixture = Fixture::new(false);
    let ChatMcpLoopResult::Completion(mut initial) = completion(true) else {
        panic!("completion")
    };
    initial.usage.total_tokens = 99;
    let answer = fixture
        .run(ChatMcpLoopResult::Completion(initial))
        .await
        .unwrap();
    let ChatMcpLoopResult::Completion(response) = answer else {
        panic!("completion expected")
    };
    assert_eq!(response.id, "followup");
    assert_eq!(response.usage.total_tokens, 11);
    let fields = &response.choices[0].message.passthrough;
    assert_eq!(fields["provider_specific_fields"]["existing"], "kept");
    assert_eq!(
        fields["provider_specific_fields"]["mcp_list_tools"][0]["function"]["name"],
        "lookup"
    );
    assert_eq!(
        fields["provider_specific_fields"]["mcp_call_results"][0]["result"],
        "weather"
    );
    assert_eq!(
        fields["provider_specific_fields"]["mcp_tool_calls"][0]["id"],
        "call"
    );
    assert_eq!(
        fixture.effects.lock().unwrap().as_slice(),
        ["tool", "followup"]
    );
}

#[rstest]
#[case::calls(true, 1)]
#[case::no_calls(false, 0)]
#[tokio::test]
async fn chat_mcp_single_followup(#[case] calls: bool, #[case] expected: usize) {
    let fixture = Fixture::new(false);
    let answer = fixture.run(completion(calls)).await.unwrap();
    assert!(matches!(answer, ChatMcpLoopResult::Completion(_)));
    let requests = fixture.calls.lock().unwrap();
    assert_eq!(requests.len(), expected);
    if calls {
        let request = &requests[0];
        assert_eq!(request.messages.len(), 3);
        assert_eq!(request.messages[2].tool_call_id.as_deref(), Some("call"));
        assert_eq!(request.messages[2].name.as_deref(), Some("lookup"));
        assert!(!request.stream);
        assert!(request.skip_mcp_handler);
        assert_eq!(request.mock_tool_calls, None);
        assert_eq!(request.parameters, fixture.call.parameters);
    }
    drop(requests);
}

#[tokio::test]
async fn chat_mcp_stream_followup() {
    let fixture = Fixture::new(true);
    let reply = fixture.initial_stream();
    let ChatMcpLoopResult::Stream(mut stream) = fixture.run(reply).await.unwrap() else {
        panic!("stream expected")
    };
    let first = stream.next().await.unwrap().unwrap();
    assert!(
        serde_json::to_string(&first)
            .unwrap()
            .contains("mcp_list_tools")
    );
    assert!(fixture.effects.lock().unwrap().is_empty());
    let terminal = stream.next().await.unwrap().unwrap();
    assert_eq!(
        terminal.choices[0].finish_reason.as_deref(),
        Some("tool_calls")
    );
    assert_eq!(
        fixture.effects.lock().unwrap().as_slice(),
        ["tool", "followup", "usage", "logged"]
    );
    assert!(
        serde_json::to_string(&terminal)
            .unwrap()
            .contains("mcp_call_results")
    );
    let followup = stream.next().await.unwrap().unwrap();
    assert_eq!(followup.choices[0].delta.content.as_deref(), Some("answer"));
    assert!(stream.next().await.is_none());
    assert!(stream.next().await.is_none());
    let requests = fixture.calls.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].stream);
    assert!(requests[0].skip_mcp_handler);
    drop(requests);
}

#[tokio::test]
async fn chat_mcp_failure() {
    let mut fixture = Fixture::new(false);
    fixture.reply = ReplyMode::Failure;
    assert!(matches!(
        fixture.run(completion(true)).await,
        Err(ChatMcpError::Completion(ChatError::Timeout))
    ));
    assert_eq!(
        fixture.effects.lock().unwrap().as_slice(),
        ["tool", "followup"]
    );
}

#[tokio::test]
async fn missing_tool_name_retains_calls_without_followup() {
    let fixture = Fixture::new(false);
    let ChatMcpLoopResult::Completion(mut initial) = completion(true) else {
        panic!("completion")
    };
    initial.choices[0].message.tool_calls.as_mut().unwrap()[0]
        .function
        .name = None;
    let ChatMcpLoopResult::Completion(answer) = fixture
        .run(ChatMcpLoopResult::Completion(initial))
        .await
        .unwrap()
    else {
        panic!("completion")
    };
    assert_eq!(answer.id, "initial");
    let fields = &answer.choices[0].message.passthrough["provider_specific_fields"];
    assert!(fields.get("mcp_tool_calls").is_some());
    assert!(fields.get("mcp_call_results").is_none());
    assert!(fixture.effects.lock().unwrap().is_empty());
}

#[tokio::test]
async fn tool_failure_is_a_followup_message() {
    let mut fixture = Fixture::new(false);
    fixture.fail_tool = true;
    fixture.run(completion(true)).await.unwrap();
    let requests = fixture.calls.lock().unwrap();
    let content = serde_json::to_string(&requests[0].messages[2].content).unwrap();
    assert!(content.contains("Tool call failed:"));
    assert_eq!(requests.len(), 1);
    drop(requests);
}

#[rstest]
#[case::completion(ReplyMode::Completion)]
#[case::other(ReplyMode::Other)]
#[tokio::test]
async fn unexpected_followup_warns_and_finishes(#[case] mode: ReplyMode) {
    let mut fixture = Fixture::new(true);
    fixture.reply = mode;
    let ChatMcpLoopResult::Stream(mut response) =
        fixture.run(fixture.initial_stream()).await.unwrap()
    else {
        panic!("stream")
    };
    response.next().await.unwrap().unwrap();
    let terminal = response.next().await.unwrap().unwrap();
    assert!(
        terminal.choices[0]
            .delta
            .provider_specific_fields
            .as_ref()
            .unwrap()
            .contains_key("mcp_tool_calls")
    );
    assert!(response.next().await.is_none());
    assert_eq!(
        fixture.effects.lock().unwrap().as_slice(),
        ["tool", "followup", "usage", "logged"]
    );
}

#[tokio::test]
async fn failed_followup_still_drains_initial_logging() {
    let mut fixture = Fixture::new(true);
    fixture.reply = ReplyMode::Failure;
    let ChatMcpLoopResult::Stream(mut response) =
        fixture.run(fixture.initial_stream()).await.unwrap()
    else {
        panic!("stream")
    };
    response.next().await.unwrap().unwrap();
    assert!(matches!(
        response.next().await.unwrap(),
        Err(ChatMcpError::Completion(ChatError::Timeout))
    ));
    assert_eq!(
        fixture.effects.lock().unwrap().as_slice(),
        ["tool", "followup", "usage", "logged"]
    );
    assert!(response.next().await.is_none());
}

#[tokio::test]
async fn followup_stream_failure_propagates() {
    let mut fixture = Fixture::new(true);
    fixture.reply = ReplyMode::StreamError;
    let ChatMcpLoopResult::Stream(mut response) =
        fixture.run(fixture.initial_stream()).await.unwrap()
    else {
        panic!("stream")
    };
    response.next().await.unwrap().unwrap();
    response.next().await.unwrap().unwrap();
    assert!(matches!(
        response.next().await.unwrap(),
        Err(ChatMcpError::Completion(ChatError::Timeout))
    ));
}

#[rstest]
#[case::completion_fallback(true)]
#[case::unexpected_stream(false)]
#[tokio::test]
async fn initial_reply_kind_is_preserved(#[case] streaming: bool) {
    let fixture = Fixture::new(streaming);
    let initial = if streaming {
        completion(true)
    } else {
        fixture.initial_stream()
    };
    match fixture.run(initial).await.unwrap() {
        ChatMcpLoopResult::Completion(response) => {
            assert_eq!(response.id, "initial");
            assert!(
                response.choices[0].message.passthrough["provider_specific_fields"]
                    .get("mcp_list_tools")
                    .is_some()
            );
        }
        ChatMcpLoopResult::Stream(mut response) => {
            let first = response.next().await.unwrap().unwrap();
            assert!(first.choices[0].delta.provider_specific_fields.is_none());
        }
        ChatMcpLoopResult::Other(_) => panic!("unexpected reply"),
    }
    assert!(fixture.effects.lock().unwrap().is_empty());
}

#[tokio::test]
async fn other_initial_and_followup_replies_pass_through() {
    let mut fixture = Fixture::new(false);
    let reply = fixture
        .run(ChatMcpLoopResult::Other(Json::Null))
        .await
        .unwrap();
    assert!(matches!(reply, ChatMcpLoopResult::Other(Json::Null)));
    drop(reply);
    fixture.reply = ReplyMode::Other;
    let followup = fixture.run(completion(true)).await.unwrap();
    assert!(matches!(followup, ChatMcpLoopResult::Other(Json::Text(text)) if text == "other"));
}

#[rstest]
#[case::empty(0)]
#[case::unfinished(1)]
#[tokio::test]
async fn natural_exhaustion_repeats_last_chunk(#[case] count: usize) {
    let mut fixture = Fixture::new(true);
    fixture.tools.clear();
    let original = chunk(r#"{"content":"unfinished"}"#, None);
    let initial =
        ChatMcpLoopResult::Stream(stream::iter(repeat_n(original.clone(), count).map(Ok)).boxed());
    let ChatMcpLoopResult::Stream(mut response) = fixture.run(initial).await.unwrap() else {
        panic!("stream")
    };
    if count == 1 {
        assert_eq!(response.next().await.unwrap().unwrap(), original);
        let duplicate = response.next().await.unwrap().unwrap();
        assert_eq!(
            duplicate.choices[0].delta.content.as_deref(),
            Some("unfinished")
        );
        assert_eq!(duplicate.choices[0].finish_reason, None);
    }
    assert!(response.next().await.is_none());
    assert!(fixture.effects.lock().unwrap().is_empty());
}

#[rstest]
#[case::at_limit(3, true)]
#[case::over_limit(2, false)]
#[tokio::test]
async fn followup_message_limit(#[case] limit: usize, #[case] accepted: bool) {
    let mut fixture = Fixture::new(false);
    fixture.limits.max_items = limit;
    let result = fixture.run(completion(true)).await;
    if accepted {
        result.unwrap();
    } else {
        assert!(matches!(
            result,
            Err(ChatMcpError::Limit(ApiLimitError::TooManyItems {
                observed: 3,
                limit: 2
            }))
        ));
        assert!(fixture.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn completion_wait_is_bounded() {
    let mut fixture = Fixture::new(false);
    fixture.reply = ReplyMode::Pending;
    let result = fixture.run(completion(true)).await;
    assert!(matches!(result, Err(ChatMcpError::Timeout(_))));
}

#[tokio::test(start_paused = true)]
async fn stream_wait_is_bounded() {
    let fixture = Fixture::new(true);
    let initial = ChatMcpLoopResult::Stream(stream::pending().boxed());
    let ChatMcpLoopResult::Stream(mut response) = fixture.run(initial).await.unwrap() else {
        panic!("stream")
    };
    assert!(matches!(
        response.next().await.unwrap(),
        Err(ChatMcpError::Timeout(_))
    ));
}

#[rstest]
#[case::present(true)]
#[case::absent(false)]
#[tokio::test]
async fn nonstream_metadata_omits_empty_lists(#[case] listed: bool) {
    let mut fixture = Fixture::new(false);
    if !listed {
        fixture.tools.clear();
    }
    let ChatMcpLoopResult::Completion(response) = fixture.run(completion(false)).await.unwrap()
    else {
        panic!("completion")
    };
    let fields = &response.choices[0].message.passthrough["provider_specific_fields"];
    assert_eq!(fields.get("mcp_list_tools").is_some(), listed);
    assert!(fields.get("mcp_tool_calls").is_none());
    assert!(fields.get("mcp_call_results").is_none());
    assert_eq!(fields["existing"], "kept");
}

#[tokio::test]
async fn trusted_skip_cannot_be_overridden() {
    let mut fixture = Fixture::new(false);
    fixture
        .call
        .parameters
        .insert("_skip_mcp_handler".to_owned(), Json::Bool(false));
    fixture.run(completion(true)).await.unwrap();
    let requests = fixture.calls.lock().unwrap();
    assert!(requests[0].skip_mcp_handler);
    assert!(!requests[0].parameters.contains_key("_skip_mcp_handler"));
    drop(requests);
}

#[rstest]
#[case::at_limit(true)]
#[case::over_limit(false)]
#[tokio::test]
async fn response_byte_limit(#[case] accepted: bool) {
    let mut fixture = Fixture::new(false);
    let ChatMcpLoopResult::Completion(initial) = completion(false) else {
        panic!("completion")
    };
    let bytes = serde_json::to_vec(&initial).unwrap().len();
    fixture.limits.max_json_bytes = if accepted {
        bytes
    } else {
        bytes.checked_sub(1).unwrap()
    };
    let result = fixture.run(ChatMcpLoopResult::Completion(initial)).await;
    if accepted {
        result.unwrap();
    } else {
        assert!(
            matches!(result, Err(ChatMcpError::Limit(ApiLimitError::JsonTooLarge { observed, .. })) if observed == bytes)
        );
    }
}

#[rstest]
#[case::at_limit(true)]
#[case::over_limit(false)]
#[tokio::test]
async fn stream_event_byte_limit(#[case] accepted: bool) {
    let fixture_input = chunk(r#"{"content":"hello"}"#, Some("stop"));
    let bytes = serde_json::to_vec(&fixture_input).unwrap().len();
    let mut fixture = Fixture::new(true);
    fixture.limits.max_event_bytes = if accepted {
        bytes
    } else {
        bytes.checked_sub(1).unwrap()
    };
    let initial = ChatMcpLoopResult::Stream(stream::iter([Ok(fixture_input)]).boxed());
    let ChatMcpLoopResult::Stream(mut response) = fixture.run(initial).await.unwrap() else {
        panic!("stream")
    };
    let result = response.next().await.unwrap();
    if accepted {
        result.unwrap();
    } else {
        assert!(
            matches!(result, Err(ChatMcpError::Limit(ApiLimitError::EventTooLarge { observed, .. })) if observed == bytes)
        );
    }
}

#[rstest]
#[case::at_limit(4, true)]
#[case::over_limit(3, false)]
#[tokio::test]
async fn stream_item_limit(#[case] limit: usize, #[case] accepted: bool) {
    let mut fixture = Fixture::new(true);
    fixture.limits.max_items = limit;
    let ChatMcpLoopResult::Stream(mut response) =
        fixture.run(fixture.initial_stream()).await.unwrap()
    else {
        panic!("stream")
    };
    response.next().await.unwrap().unwrap();
    response.next().await.unwrap().unwrap();
    let result = response.next().await.unwrap();
    if accepted {
        result.unwrap();
    } else {
        assert!(matches!(
            result,
            Err(ChatMcpError::Limit(ApiLimitError::TooManyItems {
                observed: 4,
                limit: 3
            }))
        ));
    }
}

#[tokio::test]
async fn draining_failure_keeps_followup() {
    let fixture = Fixture::new(true);
    let first = chunk(
        r#"{"tool_calls":[{"index":0,"id":"call","type":"function","function":{"name":"lookup","arguments":"{}"}}]}"#,
        Some("tool_calls"),
    );
    let initial = ChatMcpLoopResult::Stream(
        stream::iter([Ok(first), Err(ChatMcpError::Completion(ChatError::Timeout))]).boxed(),
    );
    let ChatMcpLoopResult::Stream(mut response) = fixture.run(initial).await.unwrap() else {
        panic!("stream")
    };
    response.next().await.unwrap().unwrap();
    let followup = response.next().await.unwrap().unwrap();
    assert_eq!(followup.choices[0].delta.content.as_deref(), Some("answer"));
    assert_eq!(fixture.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn followup_usage_chunk_is_forwarded() {
    let mut fixture = Fixture::new(true);
    fixture.reply = ReplyMode::UsageStream;
    let ChatMcpLoopResult::Stream(mut response) =
        fixture.run(fixture.initial_stream()).await.unwrap()
    else {
        panic!("stream")
    };
    response.next().await.unwrap().unwrap();
    response.next().await.unwrap().unwrap();
    let followup = response.next().await.unwrap().unwrap();
    assert_eq!(followup.choices[0].finish_reason.as_deref(), Some("stop"));
    let usage = response.next().await.unwrap().unwrap();
    assert!(usage.choices.is_empty());
    assert_eq!(usage.usage.unwrap().total_tokens, 17);
    assert!(response.next().await.is_none());
    assert_eq!(fixture.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn metadata_only_on_first_and_terminal() {
    let fixture = Fixture::new(true);
    let chunks = [
        Ok(chunk(r#"{"content":"a"}"#, None)),
        Ok(chunk(r#"{"content":"b"}"#, None)),
        Ok(chunk(r#"{"content":"c"}"#, Some("stop"))),
    ];
    let initial = ChatMcpLoopResult::Stream(stream::iter(chunks).boxed());
    let ChatMcpLoopResult::Stream(mut response) = fixture.run(initial).await.unwrap() else {
        panic!("stream")
    };
    let first = response.next().await.unwrap().unwrap();
    assert!(first.choices[0].delta.provider_specific_fields.is_some());
    let middle = response.next().await.unwrap().unwrap();
    assert!(middle.choices[0].delta.provider_specific_fields.is_none());
    let terminal = response.next().await.unwrap().unwrap();
    assert!(terminal.choices[0].delta.provider_specific_fields.is_some());
    assert!(response.next().await.is_none());
    assert!(fixture.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn nonstream_followup_can_return_a_stream() {
    let mut fixture = Fixture::new(false);
    fixture.reply = ReplyMode::UsageStream;
    let ChatMcpLoopResult::Stream(mut response) = fixture.run(completion(true)).await.unwrap()
    else {
        panic!("stream")
    };
    let terminal = response.next().await.unwrap().unwrap();
    let metadata = terminal.choices[0]
        .delta
        .provider_specific_fields
        .as_ref()
        .unwrap();
    assert!(metadata.contains_key("mcp_list_tools"));
    assert!(metadata.contains_key("mcp_tool_calls"));
    assert!(metadata.contains_key("mcp_call_results"));
    let usage = response.next().await.unwrap().unwrap();
    assert!(usage.choices.is_empty());
    assert_eq!(usage.usage.unwrap().total_tokens, 17);
    assert!(response.next().await.is_none());
}

#[tokio::test]
async fn tool_calls_from_all_choices_execute_once() {
    let fixture = Fixture::new(false);
    let ChatMcpLoopResult::Completion(mut initial) = completion(true) else {
        panic!("completion")
    };
    let mut second = initial.choices[0].clone();
    second.index = 1;
    "second".clone_into(&mut second.message.tool_calls.as_mut().unwrap()[0].id);
    initial.choices.push(second);
    let ChatMcpLoopResult::Completion(response) = fixture
        .run(ChatMcpLoopResult::Completion(initial))
        .await
        .unwrap()
    else {
        panic!("completion")
    };
    let fields = &response.choices[0].message.passthrough["provider_specific_fields"];
    assert_eq!(fields["mcp_tool_calls"].as_array().unwrap().len(), 2);
    assert_eq!(fields["mcp_call_results"][1]["tool_call_id"], "second");
    let requests = fixture.calls.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages.len(), 4);
    assert_eq!(
        requests[0].messages[3].tool_call_id.as_deref(),
        Some("second")
    );
    drop(requests);
}

#[rstest]
#[case::absent(None)]
#[case::null(Some("null"))]
#[case::empty(Some("{}"))]
#[tokio::test]
async fn metadata_creates_missing_provider_fields(#[case] fields: Option<&str>) {
    let fixture = Fixture::new(false);
    let ChatMcpLoopResult::Completion(mut initial) = completion(false) else {
        panic!("completion")
    };
    initial.choices[0].message.passthrough.clear();
    if let Some(raw) = fields {
        initial.choices[0].message.passthrough.insert(
            "provider_specific_fields".to_owned(),
            serde_json::from_str(raw).unwrap(),
        );
    }
    let ChatMcpLoopResult::Completion(response) = fixture
        .run(ChatMcpLoopResult::Completion(initial))
        .await
        .unwrap()
    else {
        panic!("completion")
    };
    assert_eq!(
        response.choices[0].message.passthrough["provider_specific_fields"]["mcp_list_tools"][0]["function"]
            ["name"],
        "lookup"
    );
}

#[rstest]
#[case::at_limit(true)]
#[case::over_limit(false)]
#[tokio::test]
async fn collected_stream_bytes_are_bounded(#[case] accepted: bool) {
    let mut fixture = Fixture::new(true);
    fixture.tools.clear();
    let first = chunk(r#"{"content":"hello"}"#, None);
    let last = chunk(r#"{"content":"world"}"#, Some("stop"));
    let bytes = serde_json::to_vec(&first)
        .unwrap()
        .len()
        .checked_add(serde_json::to_vec(&last).unwrap().len())
        .unwrap();
    fixture.limits.max_json_bytes = if accepted {
        bytes
    } else {
        bytes.checked_sub(1).unwrap()
    };
    let initial = ChatMcpLoopResult::Stream(stream::iter([Ok(first), Ok(last)]).boxed());
    let ChatMcpLoopResult::Stream(mut response) = fixture.run(initial).await.unwrap() else {
        panic!("stream")
    };
    response.next().await.unwrap().unwrap();
    let result = response.next().await.unwrap();
    if accepted {
        result.unwrap();
    } else {
        assert!(
            matches!(result, Err(ChatMcpError::Limit(ApiLimitError::JsonTooLarge { observed, .. })) if observed == bytes)
        );
    }
}

#[tokio::test]
async fn large_followup_messages_fail_before_transport() {
    let mut fixture = Fixture::new(false);
    fixture.limits.max_json_bytes = 900;
    fixture.call.messages[0].content = Some(MessageContent::Text("a".repeat(1000)));
    let result = fixture.run(completion(true)).await;
    assert!(
        matches!(result, Err(ChatMcpError::Limit(ApiLimitError::JsonTooLarge { observed, limit: 900 })) if observed > 900)
    );
    assert!(fixture.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_first_choice_finish_ends_collection() {
    let fixture = Fixture::new(true);
    let mut first = chunk(r#"{"content":"a"}"#, None);
    let mut secondary = first.choices[0].clone();
    secondary.index = 1;
    secondary.finish_reason = Some("stop".to_owned());
    first.choices.push(secondary);
    let last = chunk(r#"{"content":"b"}"#, Some(""));
    let initial = ChatMcpLoopResult::Stream(stream::iter([Ok(first), Ok(last)]).boxed());
    let ChatMcpLoopResult::Stream(mut response) = fixture.run(initial).await.unwrap() else {
        panic!("stream")
    };
    response.next().await.unwrap().unwrap();
    assert!(fixture.effects.lock().unwrap().is_empty());
    let terminal = response.next().await.unwrap().unwrap();
    assert_eq!(terminal.choices[0].finish_reason.as_deref(), Some(""));
    assert!(response.next().await.is_none());
}

#[tokio::test(start_paused = true)]
async fn drain_timeout_keeps_terminal_response() {
    let fixture = Fixture::new(true);
    let terminal = chunk(r#"{"content":"finished"}"#, Some("stop"));
    let initial = ChatMcpLoopResult::Stream(
        stream::iter([Ok(terminal)])
            .chain(stream::pending())
            .boxed(),
    );
    let ChatMcpLoopResult::Stream(mut response) = fixture.run(initial).await.unwrap() else {
        panic!("stream")
    };
    let finished = response.next().await.unwrap().unwrap();
    assert_eq!(
        finished.choices[0].delta.content.as_deref(),
        Some("finished")
    );
    assert!(response.next().await.is_none());
}
