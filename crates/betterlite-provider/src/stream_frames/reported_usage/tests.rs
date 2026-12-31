#![cfg(test)]

use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use futures_util::FutureExt as _;
use rstest::rstest;

use self::Frame::{Choices, Usage};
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
    Usage,
}

type Outline = (Json, Option<String>);

const TEXT: &str = r#"[{"index":0,"delta":{"content":"b"}}]"#;
const ANSWER: &str = r#"[{"index":0,"delta":{"role":"assistant","content":"b"}}]"#;
const ROLE: &str = r#"[{"index":0,"delta":{"role":"assistant"}}]"#;
const EMPTY: &str = r#"[{"index":0,"delta":{}}]"#;
const STOP: &str = r#"[{"index":0,"delta":{},"finish_reason":"stop"}]"#;
const LENGTH: &str = r#"[{"index":0,"delta":{},"finish_reason":"length"}]"#;
const PAIR: &str = r#"[{"index":0,"delta":{"role":"assistant","content":"b"}},{"index":1,"delta":{"content":"c"}}]"#;

fn push(usage: &mut Accumulator, frame: Frame<'_>) -> Option<Outline> {
    let (choices, report) = match frame {
        Choices(listed) => (listed, "null"),
        Usage => ("[]", r#"{"cost":0.25}"#),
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
        Choices(choices) => (serde_json::from_str(choices).unwrap(), None),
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
    let actual = (usage.sent_first_chunk, usage.sent_last_chunk, stored);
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
fn chunk_states(
    #[case] before: State,
    #[case] provider: &[Frame<'static>],
    #[case] sent: &[Option<&str>],
    #[case] after: State,
    #[case] closing: &[Frame<'static>],
) {
    let include_usage = provider.iter().any(|frame| matches!(frame, Usage));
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
