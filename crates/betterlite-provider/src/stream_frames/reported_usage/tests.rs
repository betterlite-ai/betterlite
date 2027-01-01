#![cfg(test)]

use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::Provider;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_chunk_shaping::creation::StreamInstant;
use futures_util::FutureExt as _;
use rstest::rstest;
use uuid::Uuid;

use self::Frame::{Choices, Priced, Tiered, Usage};
use self::State::{New, Open, Pending, Stopped};
use super::Accumulator;
use crate::bedrock_dispatch::frames::projection::UsageMode;

#[derive(Clone, Copy, Debug)]
enum State {
    New,
    Open,
    Pending(&'static str),
    Stopped(&'static str),
}

#[derive(Clone, Copy)]
enum Frame<'text> {
    Choices(&'text str),
    Priced(&'text str),
    Tiered(&'text str),
    Usage,
}

type Outline = (Json, Option<String>);

const TEXT: &str = r#"[{"index":0,"delta":{"content":"b"}}]"#;
const ANSWER: &str = r#"[{"index":0,"delta":{"role":"assistant","content":"b"}}]"#;
const ROLE: &str = r#"[{"index":0,"delta":{"role":"assistant"}}]"#;
const EMPTY: &str = r#"[{"index":0,"delta":{}}]"#;
const STOP: &str = r#"[{"index":0,"delta":{},"finish_reason":"stop"}]"#;
const LENGTH: &str = r#"[{"index":0,"delta":{},"finish_reason":"length"}]"#;
const COST: &str = r#"{"cost":0.25}"#;
const SCORES: &str = r#"[{"index":0,"delta":{},"logprobs":{"content":[]}}]"#;
const SCORED_ROLE: &str = r#"[{"index":0,"delta":{"role":"assistant"},"logprobs":{"content":[]}}]"#;
const TOOLS: &str = r#"[{"index":0,"delta":{"tool_calls":[]}}]"#;
const PAIR: &str = r#"[{"index":0,"delta":{"role":"assistant","content":"b"}},{"index":1,"delta":{"content":"c"}}]"#;
const EMPTY_IMAGES: &str = r#"[{"index":1,"delta":{"images":[]}}]"#;
const INDEXED_IMAGE: &str = r#"[{"index":1,"delta":{"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]"#;
const IMAGE: &str = r#"[{"index":0,"delta":{"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]"#;
const IMAGE_FRAME: &str = r#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]}"#;
const TOOL_IMAGE: &str = r#"[{"index":1,"delta":{"tool_calls":[{"index":0,"id":"t","type":"function","function":{"name":"draw","arguments":"{}"}}],"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]"#;
const EMPTY_TOOLS_IMAGE: &str = r#"[{"index":1,"delta":{"tool_calls":[],"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]"#;
const TOOLS_IMAGE_ZERO: &str = r#"[{"index":0,"delta":{"tool_calls":[],"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]"#;
const FUNCTION_IMAGE: &str = r#"[{"index":1,"delta":{"function_call":{"name":"draw","arguments":"{}"},"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]"#;

fn send(usage: &mut Accumulator, frame: Frame<'_>) -> Option<JsonObject> {
    let (choices, report, tier) = match frame {
        Choices(listed) => (listed, "null", ""),
        Priced(listed) => (listed, COST, ""),
        Tiered(listed) => (listed, COST, r#","service_tier":"priority""#),
        Usage => ("[]", COST, ""),
    };
    let event = format!(
        r#"{{"id":"c","object":"chat.completion.chunk","created":7,"model":"up"{tier},"choices":{choices},"usage":{report}}}"#
    );
    let (client, _) = usage
        .push(event.as_bytes(), "up", UsageMode::Typed)
        .unwrap();
    client
}

fn outline(frame: &JsonObject) -> Outline {
    let cost = frame.get("usage").map(|usage| {
        let Json::Object(fields) = usage else {
            panic!("usage is not an object: {usage:?}");
        };
        serde_json::to_string(&fields.get("cost")).unwrap()
    });
    (frame["choices"].clone(), cost)
}

fn expected(frame: Frame<'_>) -> Outline {
    match frame {
        Choices(choices) | Priced(choices) | Tiered(choices) => {
            (serde_json::from_str(choices).unwrap(), None)
        }
        Usage => (
            serde_json::from_str(EMPTY).unwrap(),
            Some(String::from("0.25")),
        ),
    }
}

fn assert_state(usage: &Accumulator, state: State) {
    let flags = match state {
        New => (false, false, None),
        Open => (true, false, None),
        Pending(reason) => (true, false, Some(reason)),
        Stopped(reason) => (true, true, Some(reason)),
    };
    let stored = usage.finish_reason.as_deref();
    let progress = &usage.progress;
    let actual = (progress.sent_first_chunk, progress.sent_last_chunk, stored);
    assert_eq!(actual, flags, "{state:?}");
}

fn prepared(before: State, include_usage: bool) -> Accumulator {
    let limit = TransportLimits::DEFAULT.body_bytes;
    let mut usage = Accumulator::new(include_usage, &None::<()>, None, limit, None);
    let opening = match before {
        New => return usage,
        Open | Stopped(_) => String::from(r#"[{"index":0,"delta":{"content":"a"}}]"#),
        Pending(reason) => {
            format!(r#"[{{"index":0,"delta":{{"content":"a"}},"finish_reason":"{reason}"}}]"#)
        }
    };
    let opened = r#"[{"index":0,"delta":{"role":"assistant","content":"a"}}]"#;
    assert_eq!(
        send(&mut usage, Choices(&opening)).as_ref().map(outline),
        Some(expected(Choices(opened)))
    );
    if let Stopped(reason) = before {
        let bare = format!(r#"[{{"index":0,"delta":{{}},"finish_reason":"{reason}"}}]"#);
        assert_eq!(
            send(&mut usage, Choices(&bare)).as_ref().map(outline),
            Some(expected(Choices(&bare)))
        );
    }
    assert_state(&usage, before);
    usage
}

#[rstest]
#[case::first_text(New, &[Choices(TEXT)], &[Some(ANSWER)], Open, &[Choices(STOP)])]
#[case::replace_role(
    New,
    &[Choices(r#"[{"index":0,"delta":{"role":"user","content":"b"}}]"#)],
    &[Some(ANSWER)],
    Open,
    &[Choices(STOP)]
)]
#[case::first_role(
    New,
    &[Choices(ROLE), Choices(ROLE), Choices(ANSWER)],
    &[Some(ROLE), None, Some(TEXT)],
    Open,
    &[Choices(STOP)]
)]
#[case::hidden_prefix(
    New,
    &[Choices(EMPTY), Usage, Choices(TEXT)],
    &[None, None, Some(ANSWER)],
    Open,
    &[Choices(STOP), Usage]
)]
#[case::first_stop(New, &[Choices(STOP), Choices(ROLE)], &[Some(STOP), None], Stopped("stop"), &[])]
#[case::other_roles(
    New,
    &[
        Choices(r#"[{"index":0,"delta":{"content":"b"}},{"index":1,"delta":{"role":"assistant","content":"c"}}]"#),
        Choices(r#"[{"index":0,"delta":{"role":"assistant","content":"d"}},{"index":1,"delta":{"role":"assistant","content":"e"}}]"#),
    ],
    &[
        Some(r#"[{"index":0,"delta":{"role":"assistant","content":"b"}},{"index":1,"delta":{"role":"assistant","content":"c"}}]"#),
        Some(r#"[{"index":0,"delta":{"content":"d"}},{"index":1,"delta":{"role":"assistant","content":"e"}}]"#),
    ],
    Open,
    &[Choices(STOP)]
)]
#[case::first_position(
    Open,
    &[Choices(r#"[{"index":1,"delta":{"role":"assistant","content":"b"}}]"#)],
    &[Some(r#"[{"index":1,"delta":{"content":"b"}}]"#)],
    Open,
    &[Choices(STOP)]
)]
#[case::secondary_role(
    Open,
    &[Choices(r#"[{"index":0,"delta":{}},{"index":1,"delta":{"role":"assistant"}}]"#)],
    &[None],
    Open,
    &[Choices(STOP)]
)]
#[case::two_finishes(
    New,
    &[Choices(r#"[{"index":0,"delta":{"content":"b"},"finish_reason":"stop"},{"index":1,"delta":{"content":"c"},"finish_reason":"length"}]"#)],
    &[Some(PAIR)],
    Pending("stop"),
    &[Choices(STOP)]
)]
#[case::reversed_indices(
    New,
    &[Choices(r#"[{"index":1,"delta":{"content":"b"},"finish_reason":"length"},{"index":0,"delta":{"content":"c"},"finish_reason":"stop"}]"#)],
    &[Some(r#"[{"index":1,"delta":{"role":"assistant","content":"b"}},{"index":0,"delta":{"content":"c"}}]"#)],
    Pending("length"),
    &[Choices(LENGTH)]
)]
#[case::bare_finishes(
    Open,
    &[Choices(r#"[{"index":0,"delta":{},"finish_reason":"length"},{"index":1,"delta":{},"finish_reason":"stop"}]"#)],
    &[Some(LENGTH)],
    Stopped("length"),
    &[]
)]
#[case::secondary_finish(
    New,
    &[Choices(r#"[{"index":0,"delta":{"content":"b"}},{"index":1,"delta":{"content":"c"},"finish_reason":"length"}]"#)],
    &[Some(PAIR)],
    Open,
    &[Choices(STOP)]
)]
#[case::latest_reason(
    Pending("stop"),
    &[
        Choices(r#"[{"index":0,"delta":{"content":"b"},"finish_reason":"length"}]"#),
        Choices(r#"[{"index":0,"delta":{"content":"c"},"finish_reason":null}]"#),
    ],
    &[Some(TEXT), Some(r#"[{"index":0,"delta":{"content":"c"}}]"#)],
    Pending("length"),
    &[Choices(LENGTH)]
)]
#[case::pending_usage(
    Pending("length"),
    &[Usage],
    &[None],
    Pending("length"),
    &[Choices(LENGTH), Usage]
)]
#[case::pending_role(Pending("stop"), &[Choices(ROLE)], &[Some(STOP)], Stopped("stop"), &[])]
#[case::bare_override(Pending("stop"), &[Choices(LENGTH)], &[Some(LENGTH)], Stopped("length"), &[])]
#[case::role_after_stop(Stopped("stop"), &[Choices(ROLE)], &[None], Stopped("stop"), &[])]
#[case::second_stop(
    Stopped("stop"),
    &[Choices(r#"[{"index":1,"delta":{},"finish_reason":"length"}]"#)],
    &[None],
    Stopped("length"),
    &[]
)]
#[case::late_text(
    Stopped("stop"),
    &[Choices(ANSWER), Choices(STOP)],
    &[Some(TEXT), None],
    Stopped("stop"),
    &[]
)]
#[case::late_usage(Stopped("stop"), &[Usage], &[None], Stopped("stop"), &[Usage])]
#[case::secondary_content(
    Open,
    &[Choices(r#"[{"index":0,"delta":{}},{"index":1,"delta":{"content":"c"}}]"#)],
    &[Some(r#"[{"index":0,"delta":{}},{"index":1,"delta":{"content":"c"}}]"#)],
    Open,
    &[Choices(STOP)]
)]
#[case::indexed_stop(
    Open,
    &[Choices(r#"[{"index":1,"delta":{},"finish_reason":"length"}]"#)],
    &[Some(LENGTH)],
    Stopped("length"),
    &[]
)]
#[case::mapped_stop(
    Open,
    &[Choices(r#"[{"index":0,"delta":{},"finish_reason":"end_turn"}]"#)],
    &[Some(STOP)],
    Stopped("end_turn"),
    &[]
)]
#[case::raw_exhaustion(
    New,
    &[Choices(r#"[{"index":0,"delta":{"content":"b"},"finish_reason":"max_tokens"}]"#)],
    &[Some(ANSWER)],
    Pending("max_tokens"),
    &[Choices(r#"[{"index":0,"delta":{},"finish_reason":"max_tokens"}]"#)]
)]
#[case::fresh_secondary_role(
    New,
    &[Choices(r#"[{"index":0,"delta":{}},{"index":1,"delta":{"role":"assistant"}}]"#), Choices(TEXT)],
    &[None, Some(ANSWER)],
    Open,
    &[Choices(STOP)]
)]
#[case::pending_items(
    Pending("stop"),
    &[Choices(r#"[{"index":0,"delta":{"reasoning_items":[]}}]"#)],
    &[Some(r#"[{"index":0,"delta":{"reasoning_items":[]}}]"#)],
    Pending("stop"),
    &[Choices(STOP)]
)]
#[case::empty_items(
    New,
    &[Choices(r#"[{"index":0,"delta":{"reasoning_items":[]},"finish_reason":"length"}]"#)],
    &[Some(r#"[{"index":0,"delta":{"role":"assistant","reasoning_items":[]}}]"#)],
    Pending("length"),
    &[Choices(LENGTH)]
)]
#[case::empty_annotations(
    New,
    &[Choices(r#"[{"index":0,"delta":{"annotations":[]},"finish_reason":"length"}]"#)],
    &[Some(r#"[{"index":0,"delta":{"role":"assistant","annotations":[]}}]"#)],
    Pending("length"),
    &[Choices(LENGTH)]
)]
#[case::empty_reasoning(
    New,
    &[Choices(r#"[{"index":0,"delta":{"reasoning_content":""},"finish_reason":"length"}]"#)],
    &[Some(r#"[{"index":0,"delta":{"role":"assistant","reasoning_content":""}}]"#)],
    Pending("length"),
    &[Choices(LENGTH)]
)]
#[case::empty_images(
    Open,
    &[Choices(r#"[{"index":0,"delta":{"images":[]},"finish_reason":"stop"}]"#)],
    &[Some(STOP)],
    Stopped("stop"),
    &[]
)]
#[case::usage_role(Stopped("stop"), &[Priced(ROLE)], &[Some(ROLE)], Stopped("stop"), &[Usage])]
#[case::open_usage_role(Open, &[Priced(ROLE)], &[None], Open, &[Choices(STOP), Usage])]
#[case::scored_stop(
    New,
    &[Choices(r#"[{"index":0,"delta":{},"logprobs":{"content":[]},"finish_reason":"stop"}]"#)],
    &[Some(r#"[{"index":0,"delta":{},"logprobs":{"content":[]},"finish_reason":"stop"}]"#)],
    Stopped("stop"),
    &[]
)]
#[case::pending_scores(
    Pending("length"),
    &[Choices(r#"[{"index":0,"delta":{},"logprobs":{"content":[]}}]"#)],
    &[Some(r#"[{"index":0,"delta":{},"logprobs":{"content":[]},"finish_reason":"length"}]"#)],
    Stopped("length"),
    &[]
)]
#[case::late_priced_text(Stopped("stop"), &[Priced(ANSWER)], &[Some(TEXT)], Stopped("stop"), &[Usage])]
#[case::late_priced_scores(
    Stopped("stop"),
    &[Priced(r#"[{"index":0,"delta":{},"logprobs":{"content":[]}}]"#)],
    &[Some(r#"[{"index":0,"delta":{},"logprobs":{"content":[]}}]"#)],
    Stopped("stop"),
    &[Usage]
)]
#[case::open_usage_annotations(
    Open,
    &[Priced(r#"[{"index":0,"delta":{"annotations":[]},"finish_reason":"length"}]"#)],
    &[None],
    Pending("length"),
    &[Choices(LENGTH), Usage]
)]
#[case::open_usage_items(
    Open,
    &[Priced(r#"[{"index":0,"delta":{"reasoning_items":[]},"finish_reason":"length"}]"#)],
    &[None],
    Pending("length"),
    &[Choices(LENGTH), Usage]
)]
#[case::open_usage_reasoning(
    Open,
    &[Priced(r#"[{"index":0,"delta":{"reasoning_content":""},"finish_reason":"length"}]"#)],
    &[None],
    Pending("length"),
    &[Choices(LENGTH), Usage]
)]
#[case::empty_fields(
    New,
    &[Choices(r#"[{"index":0,"delta":{"provider_specific_fields":{}},"finish_reason":"length"}]"#)],
    &[Some(r#"[{"index":0,"delta":{"role":"assistant","provider_specific_fields":{}}}]"#)],
    Pending("length"),
    &[Choices(LENGTH)]
)]
#[case::empty_tools(
    New,
    &[Choices(r#"[{"index":0,"delta":{"tool_calls":[]},"finish_reason":"length"}]"#)],
    &[Some(r#"[{"index":0,"delta":{"role":"assistant","tool_calls":[]}}]"#)],
    Pending("length"),
    &[Choices(LENGTH)]
)]
#[case::pending_priced_stop(Pending("stop"), &[Priced(EMPTY)], &[Some(STOP)], Stopped("stop"), &[Usage])]
#[case::priced_secondary_role(
    Open,
    &[Priced(r#"[{"index":0,"delta":{"annotations":[]}},{"index":1,"delta":{"role":"assistant"}}]"#)],
    &[Some(r#"[{"index":0,"delta":{"annotations":[]}},{"index":1,"delta":{"role":"assistant"}}]"#)],
    Open,
    &[Choices(STOP), Usage]
)]
#[case::opening_scores(
    New,
    &[Choices(SCORES), Choices(TEXT), Choices(SCORED_ROLE)],
    &[Some(SCORED_ROLE), Some(TEXT), Some(SCORES)],
    Open,
    &[Choices(STOP)]
)]
#[case::open_tools(Open, &[Choices(TOOLS)], &[Some(TOOLS)], Open, &[Choices(STOP)])]
#[case::late_tools(Stopped("stop"), &[Choices(TOOLS)], &[None], Stopped("stop"), &[])]
#[case::late_priced_tools(
    Stopped("stop"),
    &[Priced(TOOLS)],
    &[Some(r#"[{"index":0,"delta":{"role":"assistant","tool_calls":[]}}]"#)],
    Stopped("stop"),
    &[Usage]
)]
#[case::late_secondary_role(
    Stopped("stop"),
    &[Priced(r#"[{"index":0,"delta":{}},{"index":1,"delta":{"role":"assistant"}}]"#)],
    &[None],
    Stopped("stop"),
    &[Usage]
)]
#[case::late_indexed_scores(
    Stopped("stop"),
    &[Priced(r#"[{"index":1,"delta":{},"logprobs":{"content":[]}}]"#)],
    &[Some(SCORES)],
    Stopped("stop"),
    &[Usage]
)]
#[case::open_indexed_tools(
    Open,
    &[Choices(r#"[{"index":1,"delta":{"tool_calls":[]}}]"#)],
    &[Some(TOOLS)],
    Open,
    &[Choices(STOP)]
)]
#[case::open_priced_pending_tools(
    Open,
    &[Priced(r#"[{"index":0,"delta":{"tool_calls":[]},"finish_reason":"length"}]"#)],
    &[None],
    Pending("length"),
    &[Choices(LENGTH), Usage]
)]
#[case::open_priced_secondary_tools(
    Open,
    &[Priced(r#"[{"index":0,"delta":{"tool_calls":[]}},{"index":1,"delta":{"role":"assistant"}}]"#)],
    &[None],
    Open,
    &[Choices(STOP), Usage]
)]
#[case::indexed_priced_annotations(
    Open,
    &[Priced(r#"[{"index":1,"delta":{"annotations":[]},"finish_reason":"length"}]"#)],
    &[Some(r#"[{"index":1,"delta":{"annotations":[]}}]"#)],
    Pending("length"),
    &[Choices(LENGTH), Usage]
)]
#[case::earlier_reason_tools(Pending("stop"), &[Choices(TOOLS)], &[Some(TOOLS)], Pending("stop"), &[Choices(STOP)])]
#[case::earlier_reason_priced_tools(
    Pending("stop"),
    &[Priced(TOOLS)],
    &[None],
    Pending("stop"),
    &[Choices(STOP), Usage]
)]
#[case::late_priced_images(
    Stopped("stop"),
    &[Priced(r#"[{"index":0,"delta":{"role":"assistant","images":[]}}]"#)],
    &[None],
    Stopped("stop"),
    &[Usage]
)]
#[case::fresh_images(
    New,
    &[Choices(r#"[{"index":0,"delta":{"role":"user","reasoning_content":"","images":[],"annotations":[]}}]"#)],
    &[Some(r#"[{"index":0,"delta":{"role":"assistant","images":[]}}]"#)],
    Open,
    &[Choices(STOP)]
)]
#[case::open_tools_with_images(
    Open,
    &[Choices(TOOL_IMAGE)],
    &[Some(TOOL_IMAGE)],
    Open,
    &[Choices(STOP)]
)]
#[case::open_text_with_images(
    Open,
    &[Choices(r#"[{"index":1,"delta":{"role":"assistant","content":"b","images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]},"finish_reason":"length"},{"index":0,"delta":{"content":"c"}}]"#)],
    &[Some(r#"[{"index":1,"delta":{"content":"b","images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}},{"index":0,"delta":{"content":"c"}}]"#)],
    Pending("length"),
    &[Choices(LENGTH)]
)]
#[case::open_function_with_images(
    Open,
    &[Choices(FUNCTION_IMAGE)],
    &[Some(FUNCTION_IMAGE)],
    Open,
    &[Choices(STOP)]
)]
#[case::open_empty_images(Open, &[Choices(EMPTY_IMAGES)], &[Some(EMPTY)], Open, &[Choices(STOP)])]
#[case::priced_new_empty_images(New, &[Priced(EMPTY_IMAGES)], &[Some(ROLE)], Open, &[Choices(STOP), Usage])]
#[case::pending_image(
    Pending("length"),
    &[Choices(INDEXED_IMAGE), Usage],
    &[Some(IMAGE), None],
    Pending("length"),
    &[Choices(LENGTH), Usage]
)]
#[case::late_image(
    Stopped("stop"),
    &[Choices(INDEXED_IMAGE), Usage],
    &[Some(IMAGE), None],
    Stopped("stop"),
    &[Usage]
)]
#[case::open_audio(
    Open,
    &[Choices(r#"[{"index":1,"delta":{"content":"","audio":{"id":"a","data":"AAAA","expires_at":99,"transcript":"hi"}}},{"index":0,"delta":{"role":"assistant"}}]"#)],
    &[Some(r#"[{"index":0,"delta":{"audio":{"id":"a","data":"AAAA","expires_at":99,"transcript":"hi"}}}]"#)],
    Open,
    &[Choices(STOP)]
)]
#[case::copied_empty_images(
    New,
    &[Choices(r#"[{"index":0,"delta":{"content":"b","images":[]}},{"index":1,"delta":{"content":"c","images":[]}}]"#)],
    &[Some(PAIR)],
    Open,
    &[Choices(STOP)]
)]
#[case::media_secondary_content(
    Open,
    &[Choices(r#"[{"index":0,"delta":{"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}},{"index":1,"delta":{"content":"c"},"finish_reason":"stop"}]"#)],
    &[Some(r#"[{"index":0,"delta":{"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}},{"index":1,"delta":{"content":"c"}}]"#)],
    Open,
    &[Choices(STOP)]
)]
#[case::first_image_with_reason(
    New,
    &[Choices(r#"[{"index":1,"delta":{"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]},"finish_reason":"length"}]"#)],
    &[Some(r#"[{"index":0,"delta":{"role":"assistant","images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]"#)],
    Pending("length"),
    &[Choices(LENGTH)]
)]
#[case::new_empty_tools_image(
    New,
    &[Choices(EMPTY_TOOLS_IMAGE)],
    &[Some(r#"[{"index":1,"delta":{"role":"assistant","tool_calls":[],"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]"#)],
    Open,
    &[Choices(STOP)]
)]
#[case::pending_empty_tools_image(
    Pending("length"),
    &[Priced(EMPTY_TOOLS_IMAGE)],
    &[Some(TOOLS_IMAGE_ZERO)],
    Pending("length"),
    &[Choices(LENGTH), Usage]
)]
#[case::late_empty_tools_image(
    Stopped("stop"),
    &[Choices(EMPTY_TOOLS_IMAGE)],
    &[Some(TOOLS_IMAGE_ZERO)],
    Stopped("stop"),
    &[]
)]
#[case::late_priced_tools_image(
    Stopped("stop"),
    &[Priced(EMPTY_TOOLS_IMAGE)],
    &[Some(r#"[{"index":0,"delta":{"role":"assistant","tool_calls":[],"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]"#)],
    Stopped("stop"),
    &[Usage]
)]
#[case::open_tools_secondary_image(
    Open,
    &[Choices(r#"[{"index":0,"delta":{"tool_calls":[]}},{"index":1,"delta":{"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]"#)],
    &[Some(r#"[{"index":0,"delta":{"tool_calls":[]}},{"index":1,"delta":{"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]"#)],
    Open,
    &[Choices(STOP)]
)]
#[case::tools_image_annotations(
    Open,
    &[Choices(r#"[{"index":1,"delta":{"tool_calls":[],"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}],"annotations":[]}}]"#)],
    &[Some(r#"[{"index":1,"delta":{"tool_calls":[],"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}],"annotations":[]}}]"#)],
    Open,
    &[Choices(STOP)]
)]
#[case::tools_image_secondary_scores(
    Open,
    &[Choices(r#"[{"index":0,"delta":{"tool_calls":[],"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}},{"index":1,"delta":{},"logprobs":{"content":[]}}]"#)],
    &[Some(r#"[{"index":0,"delta":{"tool_calls":[],"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}},{"index":1,"delta":{},"logprobs":{"content":[]}}]"#)],
    Open,
    &[Choices(STOP)]
)]
#[case::pending_secondary_scores(
    Pending("stop"),
    &[Choices(r#"[{"index":0,"delta":{}},{"index":1,"delta":{},"logprobs":{"content":[]}}]"#)],
    &[Some(r#"[{"index":0,"delta":{}},{"index":1,"delta":{},"logprobs":{"content":[]}}]"#)],
    Pending("stop"),
    &[Choices(STOP)]
)]
fn chunk_states(
    #[case] before: State,
    #[case] provider: &[Frame<'static>],
    #[case] sent: &[Option<&str>],
    #[case] after: State,
    #[case] closing: &[Frame<'static>],
) {
    let include_usage = provider
        .iter()
        .any(|frame| matches!(frame, Usage | Priced(_) | Tiered(_)));
    let mut usage = prepared(before, include_usage);
    let pushed: Vec<_> = provider
        .iter()
        .map(|frame| send(&mut usage, *frame).as_ref().map(outline))
        .collect();
    let shown: Vec<_> = sent
        .iter()
        .map(|text| text.map(|choices| expected(Choices(choices))))
        .collect();
    assert_eq!(pushed, shown);
    assert_state(&usage, after);
    let counter = CollectedCounter::bundled().unwrap();
    let frames = usage.finish(&counter).now_or_never().unwrap().unwrap();
    let finished: Vec<_> = frames.iter().map(outline).collect();
    let closed: Vec<_> = closing.iter().map(|frame| expected(*frame)).collect();
    assert_eq!(finished, closed);
    let again = usage.finish(&counter).now_or_never().unwrap().unwrap();
    assert!(again.is_empty());
}

#[test]
fn configured_empty_stream_closes_with_stop() {
    let counter = CollectedCounter::bundled().unwrap();
    let mut bare = Accumulator::default();
    assert!(
        bare.finish(&counter)
            .now_or_never()
            .unwrap()
            .unwrap()
            .is_empty()
    );
    let limit = TransportLimits::DEFAULT.body_bytes;
    let provider = Provider::OpenAi {
        model: String::from("gpt-4o"),
    };
    let mut usage = Accumulator::new(false, &None::<()>, None, limit, Some(provider)).with_clock(
        || StreamInstant {
            seconds: 9,
            timestamp: 9.0_f64,
        },
        Uuid::nil,
    );
    let frames = usage.finish(&counter).now_or_never().unwrap().unwrap();
    let terminal: JsonObject = serde_json::from_str(
        r#"{"id":"chatcmpl-00000000-0000-0000-0000-000000000000","object":"chat.completion.chunk","created":9,"model":"gpt-4o","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
    )
    .unwrap();
    assert_eq!(frames, vec![terminal]);
    let again = usage.finish(&counter).now_or_never().unwrap().unwrap();
    assert!(again.is_empty());
}

#[rstest]
#[case::annotations(
    Open,
    Tiered(r#"[{"index":0,"delta":{"annotations":[]},"finish_reason":"length"}]"#),
    Some(r#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"annotations":[]}}],"service_tier":"priority"}"#),
    &[(Choices(LENGTH), None), (Usage, Some("priority"))]
)]
#[case::pending_tools(
    Open,
    Tiered(r#"[{"index":0,"delta":{"tool_calls":[]},"finish_reason":"length"}]"#),
    Some(r#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"tool_calls":[]}}],"service_tier":"priority"}"#),
    &[(Choices(LENGTH), None), (Usage, Some("priority"))]
)]
#[case::late_tools(
    Stopped("stop"),
    Tiered(TOOLS),
    Some(r#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[]}}]}"#),
    &[(Usage, None)]
)]
#[case::open_tools(Open, Tiered(TOOLS), None, &[(Choices(STOP), None), (Usage, None)])]
#[case::open_image(Open, Tiered(INDEXED_IMAGE), Some(IMAGE_FRAME), &[(Choices(STOP), None), (Usage, None)])]
#[case::pending_image(Pending("length"), Tiered(INDEXED_IMAGE), Some(IMAGE_FRAME), &[(Choices(LENGTH), None), (Usage, None)])]
#[case::late_image(Stopped("stop"), Tiered(INDEXED_IMAGE), Some(IMAGE_FRAME), &[(Usage, None)])]
#[case::open_empty_tools_image(
    Open,
    Tiered(EMPTY_TOOLS_IMAGE),
    Some(r#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"tool_calls":[],"images":[{"type":"image_url","image_url":{"url":"https://example.org/a"}}]}}]}"#),
    &[(Choices(STOP), None), (Usage, None)]
)]
#[case::open_empty_tools_audio(
    Open,
    Tiered(r#"[{"index":1,"delta":{"tool_calls":[],"audio":{"id":"a","data":"AAAA","expires_at":99,"transcript":"hi"}}}]"#),
    Some(r#"{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":[{"index":0,"delta":{"tool_calls":[],"audio":{"id":"a","data":"AAAA","expires_at":99,"transcript":"hi"}}}]}"#),
    &[(Choices(STOP), None), (Usage, None)]
)]
fn tiered_priced_frames(
    #[case] before: State,
    #[case] provider: Frame<'static>,
    #[case] sent: Option<&str>,
    #[case] closing: &[(Frame<'static>, Option<&str>)],
) {
    let mut usage = prepared(before, true);
    let shown = sent.map(|text| serde_json::from_str::<JsonObject>(text).unwrap());
    assert_eq!(send(&mut usage, provider), shown);
    let counter = CollectedCounter::bundled().unwrap();
    let frames = usage.finish(&counter).now_or_never().unwrap().unwrap();
    let tiers: Vec<_> = frames
        .iter()
        .map(|frame| (outline(frame), frame.get("service_tier").cloned()))
        .collect();
    let served: Vec<_> = closing
        .iter()
        .map(|&(shape, tier)| {
            (
                expected(shape),
                tier.map(|name| Json::Text(name.to_owned())),
            )
        })
        .collect();
    assert_eq!(tiers, served);
}
