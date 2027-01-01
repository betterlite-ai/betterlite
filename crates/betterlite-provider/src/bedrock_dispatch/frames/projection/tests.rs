#![cfg(test)]

use super::{UsageMode, parse_body};
use crate::stream_frames::reported_usage::Accumulator;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use futures_util::FutureExt as _;
use rstest::rstest;

const CHECKED: [&str; 9] = [
    "id",
    "created",
    "model",
    "system_fingerprint",
    "citations",
    "hidden_params",
    "note",
    "_response_headers",
    "provider_specific_fields",
];
const TERMINAL: &str = r#"[{"index":0,"delta":{},"finish_reason":"stop"}]"#;
const TEXT: &str = r#"[{"index":0,"delta":{"content":"hi"}}]"#;
const IDENTITY: &str =
    r#"{"citations":["a"],"hidden_params":{},"id":"p","created":2,"system_fingerprint":"nested"}"#;
const CITED: &str = r#"{"citations":["a"]}"#;
const FINGERPRINTED: &str = r#"{"citations":["a"],"system_fingerprint":"nested"}"#;
const TOOL_CALL: &str = r#"[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"f","arguments":"{}"}}]}}]"#;
const NULL_OUTPUT: &str = r#"[{"index":0,"delta":{"content":null,"tool_calls":null,"function_call":null,"reasoning_content":null,"role":null}}]"#;
const MCP_TERMINAL: &str = r#"[{"index":0,"delta":{"provider_specific_fields":{"mcp_tool_calls":[]}},"finish_reason":"tool_calls"}]"#;

#[rstest]
#[case::terminal_keeps_copies(
    TERMINAL,
    "",
    IDENTITY,
    r#"{"id":"p","created":2,"system_fingerprint":"nested","citations":["a"],"hidden_params":{}}"#
)]
#[case::output_takes_back_root_fields(
    TEXT,
    "",
    IDENTITY,
    r#"{"id":"p","created":2,"hidden_params":{}}"#
)]
#[case::root_citations_stay_on_output(
    TEXT,
    r#","citations":["r"]"#,
    CITED,
    r#"{"citations":["r"]}"#
)]
#[case::root_extras_win(
    TERMINAL,
    r#","note":"root""#,
    r#"{"note":"nested","citations":["a"]}"#,
    r#"{"note":"root","citations":["a"]}"#
)]
#[case::private_attributes_stay_off_the_root(
    TERMINAL,
    r#","_response_headers":{"x":"y"}"#,
    r#"{"_response_headers":{"a":"b"},"hidden_params":{},"note":"n"}"#,
    r#"{"hidden_params":{},"note":"n"}"#
)]
#[case::mistyped_identity_stays_nested(
    TERMINAL,
    "",
    r#"{"id":7,"created":-1,"system_fingerprint":3,"model":"x"}"#,
    "{}"
)]
#[case::null_entries_stay_absent(
    TERMINAL,
    r#","note":null"#,
    r#"{"citations":null,"hidden_params":null}"#,
    "{}"
)]
#[case::extras_without_provider(TEXT, r#","note":"root""#, "null", r#"{"note":"root"}"#)]
#[case::empty_output_keeps_copies(
    r#"[{"index":0,"delta":{"content":""}}]"#,
    "",
    FINGERPRINTED,
    FINGERPRINTED
)]
#[case::empty_tool_calls_take_back_the_fingerprint(
    r#"[{"index":0,"delta":{"tool_calls":[]}}]"#,
    "",
    FINGERPRINTED,
    CITED
)]
#[case::tool_call_resets(TOOL_CALL, "", CITED, "{}")]
#[case::function_call_resets(
    r#"[{"index":0,"delta":{"function_call":{"name":"f","arguments":""}}}]"#,
    "",
    CITED,
    "{}"
)]
#[case::reasoning_resets(r#"[{"index":0,"delta":{"reasoning_content":"r"}}]"#, "", CITED, "{}")]
#[case::reasoning_alias_resets(
    r#"[{"index":0,"delta":{"reasoning":"r"}}]"#,
    "",
    FINGERPRINTED,
    "{}"
)]
#[case::annotations_reset(r#"[{"index":0,"delta":{"annotations":[]}}]"#, "", CITED, "{}")]
#[case::reasoning_items_reset(r#"[{"index":0,"delta":{"reasoning_items":[]}}]"#, "", CITED, "{}")]
#[case::delta_provider_fields_reset(
    r#"[{"index":0,"delta":{"provider_specific_fields":{"x":1}},"finish_reason":"stop"}]"#,
    "",
    CITED,
    "{}"
)]
#[case::empty_delta_provider_fields_reset(
    r#"[{"index":0,"delta":{"provider_specific_fields":{}},"finish_reason":"stop"}]"#,
    "",
    CITED,
    "{}"
)]
#[case::role_before_finish_resets(r#"[{"index":0,"delta":{"role":"assistant"}}]"#, "", CITED, "{}")]
#[case::role_on_finish_keeps(
    r#"[{"index":0,"delta":{"role":"assistant"},"finish_reason":"stop"}]"#,
    "",
    CITED,
    CITED
)]
#[case::null_output_keeps(NULL_OUTPUT, "", FINGERPRINTED, FINGERPRINTED)]
#[case::mcp_metadata_keeps(MCP_TERMINAL, "", CITED, CITED)]
#[case::audio_without_finish_drops_extras(
    r#"[{"index":0,"delta":{"audio":{"id":"a"}}}]"#,
    r#","note":"root""#,
    r#"{"note":"nested"}"#,
    r#"{"note":"nested"}"#
)]
#[case::usage_only_drops_extras("[]", r#","note":"root""#, CITED, CITED)]
fn provider_fields_reach_the_root(
    #[case] choices: &str,
    #[case] root: &str,
    #[case] provider: &str,
    #[case] expected: &str,
) {
    let event = format!(
        r#"{{"id":"root-id","object":"chat.completion.chunk","created":1,"model":"m","system_fingerprint":"root"{root},"choices":{choices},"provider_specific_fields":{provider}}}"#
    );
    let mut projected = parse_body(serde_json::from_str(&event).unwrap(), "", true)
        .unwrap()
        .unwrap();
    let rendered = projected.render(UsageMode::Typed).unwrap();
    let base = r#"{"id":"root-id","created":1,"model":"m","system_fingerprint":"root"}"#;
    let mut wanted: JsonObject = serde_json::from_str(base).unwrap();
    if provider != "null" {
        let nested = serde_json::from_str(provider).unwrap();
        wanted.insert(String::from("provider_specific_fields"), nested);
    }
    wanted.extend(serde_json::from_str::<JsonObject>(expected).unwrap());
    for key in CHECKED {
        assert_eq!(rendered.get(key), wanted.get(key), "{key} in {rendered:?}");
    }
    // The typed chunk keeps the stream's identity for the closing frames once the override has rendered.
    assert_eq!(projected.chunk.id, "root-id");
    assert_eq!(projected.chunk.created, 1_u64);
    assert_eq!(projected.chunk.system_fingerprint.as_deref(), Some("root"));
}

#[test]
fn provider_identity_fills_an_omitted_one() {
    let event = format!(
        r#"{{"object":"chat.completion.chunk","model":"m","choices":{TERMINAL},"provider_specific_fields":{{"id":"p","created":2}}}}"#
    );
    let mut projected = parse_body(serde_json::from_str(&event).unwrap(), "", true)
        .unwrap()
        .unwrap();
    let rendered = projected.render(UsageMode::Typed).unwrap();
    assert_eq!(projected.chunk.id, "p");
    assert_eq!(projected.chunk.created, 2_u64);
    assert_eq!(rendered.get("id"), Some(&Json::Text(String::from("p"))));
}

#[rstest]
#[case::alias(r#"{"reasoning":"r"}"#, "r")]
#[case::null_content_takes_the_alias(r#"{"reasoning":"r","reasoning_content":null}"#, "r")]
#[case::explicit_content_wins(r#"{"reasoning":"r","reasoning_content":"kept"}"#, "kept")]
fn reasoning_alias_fills_reasoning_content(#[case] delta: &str, #[case] expected: &str) {
    let event = format!(
        r#"{{"id":"i","object":"chat.completion.chunk","created":1,"model":"m","choices":[{{"index":0,"delta":{delta}}}]}}"#
    );
    let projected = parse_body(serde_json::from_str(&event).unwrap(), "", true)
        .unwrap()
        .unwrap();
    let reasoning = projected.chunk.choices[0]
        .delta
        .reasoning_content
        .as_deref();
    assert_eq!(reasoning, Some(expected));
}

fn relay_event(delta: &str) -> String {
    format!(
        r#"{{"id":"root-id","object":"chat.completion.chunk","created":1,"model":"m","system_fingerprint":"root","choices":[{{"index":0,"delta":{delta}}}],"provider_specific_fields":{FINGERPRINTED}}}"#
    )
}

#[rstest]
#[case::empty_tool_calls(r#"{"tool_calls":[]},"finish_reason":"stop""#, Some(r#"["a"]"#))]
#[case::annotations(r#"{"annotations":[{"type":"url_citation"}]}"#, None)]
#[case::reasoning_items(r#"{"reasoning_items":[{"type":"reasoning"}]}"#, None)]
#[case::empty_annotations(r#"{"annotations":[]}"#, None)]
#[case::empty_reasoning_items(r#"{"reasoning_items":[]}"#, None)]
fn relayed_frames_take_back_root_fields(#[case] delta: &str, #[case] citations: Option<&str>) {
    let mut accumulator = Accumulator::default();
    let text = relay_event(r#"{"content":"hi"}"#);
    let (first, _) = accumulator
        .push(text.as_bytes(), "", UsageMode::Typed)
        .unwrap();
    assert!(first.is_some());
    let later = relay_event(delta);
    let (shown, _) = accumulator
        .push(later.as_bytes(), "", UsageMode::Typed)
        .unwrap();
    let frame = shown.unwrap();
    let fingerprint = Json::Text(String::from("root"));
    assert_eq!(frame.get("system_fingerprint"), Some(&fingerprint));
    let cited = citations.map(|raw| serde_json::from_str::<Json>(raw).unwrap());
    assert_eq!(frame.get("citations"), cited.as_ref());
    let nested: Json = serde_json::from_str(FINGERPRINTED).unwrap();
    assert_eq!(frame.get("provider_specific_fields"), Some(&nested));
}

#[rstest]
#[case::follow_up_round(
    r#"{"mcp_tool_calls":[{"id":"c"}],"mcp_call_results":[{"tool_call_id":"c"}]}"#,
    true
)]
#[case::no_call_results(r#"{"mcp_tool_calls":[{"id":"c"}]}"#, false)]
#[case::provider_output(r#"{"mcp_call_results":[{"tool_call_id":"c"}],"x":1}"#, false)]
fn mcp_terminal_keeps_its_finish_reason(#[case] fields: &str, #[case] finished: bool) {
    let mut accumulator = Accumulator::default();
    let text = relay_event(r#"{"content":"hi"}"#);
    accumulator
        .push(text.as_bytes(), "", UsageMode::Typed)
        .unwrap();
    let delta = format!(r#"{{"provider_specific_fields":{fields}}},"finish_reason":"tool_calls""#);
    let terminal = relay_event(&delta);
    let (shown, _) = accumulator
        .push(terminal.as_bytes(), "", UsageMode::Typed)
        .unwrap();
    let frame = serde_json::to_string(&shown.unwrap()).unwrap();
    let reason = r#""finish_reason":"tool_calls""#;
    assert_eq!(frame.contains(reason), finished, "{frame}");
    assert!(frame.contains(&format!(
        r#""delta":{{"provider_specific_fields":{fields}}}"#
    )));
}

#[test]
fn mcp_follow_up_round_sends_each_finish_reason_once() {
    let mut accumulator = Accumulator::default();
    let results = r#"{"provider_specific_fields":{"mcp_tool_calls":[{"id":"c"}],"mcp_call_results":[{"tool_call_id":"c"}]}},"finish_reason":"tool_calls""#;
    let deltas = [
        r#"{"content":"hi"}"#,
        results,
        r#"{"role":"assistant","content":""}"#,
        r#"{"content":"done"}"#,
        r#"{},"finish_reason":"stop""#,
    ];
    let relayed = deltas.map(|delta| {
        let event = relay_event(delta);
        let pushed = accumulator.push(event.as_bytes(), "", UsageMode::Typed);
        pushed.unwrap().0
    });
    let mut frames: Vec<JsonObject> = relayed.into_iter().flatten().collect();
    let counter = CollectedCounter::bundled().unwrap();
    frames.extend(
        accumulator
            .finish(&counter)
            .now_or_never()
            .unwrap()
            .unwrap(),
    );
    let text = serde_json::to_string(&frames).unwrap();
    assert_eq!(
        text.matches(r#""finish_reason":"tool_calls""#).count(),
        1,
        "{text}"
    );
    assert_eq!(
        text.matches(r#""finish_reason":"stop""#).count(),
        1,
        "{text}"
    );
}
