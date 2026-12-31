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

use self::Frame::{Choices, Priced, Usage};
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

fn push(usage: &mut Accumulator, frame: Frame<'_>) -> Option<Outline> {
    let (choices, report) = match frame {
        Choices(listed) => (listed, "null"),
        Priced(listed) => (listed, COST),
        Usage => ("[]", COST),
    };
    let event = format!(
        r#"{{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":{choices},"usage":{report}}}"#
    );
    let (client, _) = usage
        .push(event.as_bytes(), "up", UsageMode::Typed)
        .unwrap();
    client.as_ref().map(outline)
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
        Choices(choices) | Priced(choices) => (serde_json::from_str(choices).unwrap(), None),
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
        push(&mut usage, Choices(&opening)),
        Some(expected(Choices(opened)))
    );
    if let Stopped(reason) = before {
        let bare = format!(r#"[{{"index":0,"delta":{{}},"finish_reason":"{reason}"}}]"#);
        assert_eq!(
            push(&mut usage, Choices(&bare)),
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
#[case::open_priced_secondary_tools(
    Open,
    &[Priced(r#"[{"index":0,"delta":{"tool_calls":[]}},{"index":1,"delta":{"role":"assistant"}}]"#)],
    &[None],
    Open,
    &[Choices(STOP), Usage]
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
        .any(|frame| matches!(frame, Usage | Priced(_)));
    let mut usage = prepared(before, include_usage);
    let pushed: Vec<_> = provider
        .iter()
        .map(|frame| push(&mut usage, *frame))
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
    r#"{"annotations":[]},"finish_reason":"length""#,
    r#"[{"index":0,"delta":{"annotations":[]}}],"service_tier":"priority""#,
    Pending("length"),
    &[Choices(LENGTH), Usage]
)]
#[case::pending_tools(
    Open,
    r#"{"tool_calls":[]},"finish_reason":"length""#,
    r#"[{"index":0,"delta":{"tool_calls":[]}}],"service_tier":"priority""#,
    Pending("length"),
    &[Choices(LENGTH), Usage]
)]
#[case::late_tools(
    Stopped("stop"),
    r#"{"tool_calls":[]}"#,
    r#"[{"index":0,"delta":{"role":"assistant","tool_calls":[]}}]"#,
    Stopped("stop"),
    &[Usage]
)]
fn tiered_priced_frames(
    #[case] before: State,
    #[case] choice: &str,
    #[case] sent: &str,
    #[case] after: State,
    #[case] closing: &[Frame<'static>],
) {
    let mut usage = prepared(before, true);
    let event = format!(
        r#"{{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","service_tier":"priority","choices":[{{"index":0,"delta":{choice}}}],"usage":{{"cost":0.25}}}}"#
    );
    let (client, _) = usage
        .push(event.as_bytes(), "up", UsageMode::Typed)
        .unwrap();
    let frame: JsonObject = serde_json::from_str(&format!(
        r#"{{"id":"c","object":"chat.completion.chunk","created":7,"model":"up","choices":{sent}}}"#
    ))
    .unwrap();
    assert_eq!(client, Some(frame));
    assert_state(&usage, after);
    let counter = CollectedCounter::bundled().unwrap();
    let frames = usage.finish(&counter).now_or_never().unwrap().unwrap();
    let finished: Vec<_> = frames.iter().map(outline).collect();
    let closed: Vec<_> = closing.iter().map(|frame| expected(*frame)).collect();
    assert_eq!(finished, closed);
}
