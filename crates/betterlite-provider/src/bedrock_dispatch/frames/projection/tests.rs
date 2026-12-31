#![cfg(test)]

use super::{UsageMode, parse_body};
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

const CHECKED: [&str; 8] = [
    "id",
    "created",
    "model",
    "system_fingerprint",
    "citations",
    "hidden_params",
    "note",
    "provider_specific_fields",
];
const TERMINAL: &str = r#"[{"index":0,"delta":{},"finish_reason":"stop"}]"#;
const TEXT: &str = r#"[{"index":0,"delta":{"content":"hi"}}]"#;
const IDENTITY: &str =
    r#"{"citations":["a"],"hidden_params":{},"id":"p","created":2,"system_fingerprint":"nested"}"#;
const CITED: &str = r#"{"citations":["a"]}"#;
const TOOL_CALL: &str = r#"[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"f","arguments":"{}"}}]}}]"#;
const NULL_OUTPUT: &str = r#"[{"index":0,"delta":{"content":null,"function_call":null,"reasoning_content":null,"role":null}}]"#;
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
    r#"[{"index":0,"delta":{"content":"","tool_calls":[]}}]"#,
    "",
    CITED,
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
#[case::annotations_reset(r#"[{"index":0,"delta":{"annotations":[]}}]"#, "", CITED, "{}")]
#[case::reasoning_items_reset(r#"[{"index":0,"delta":{"reasoning_items":[]}}]"#, "", CITED, "{}")]
#[case::role_before_finish_resets(r#"[{"index":0,"delta":{"role":"assistant"}}]"#, "", CITED, "{}")]
#[case::role_on_finish_keeps(
    r#"[{"index":0,"delta":{"role":"assistant"},"finish_reason":"stop"}]"#,
    "",
    CITED,
    CITED
)]
#[case::null_output_keeps(NULL_OUTPUT, "", CITED, CITED)]
#[case::mcp_metadata_keeps(MCP_TERMINAL, "", CITED, CITED)]
#[case::usage_only_keeps("[]", "", CITED, CITED)]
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
    assert_eq!(projected.chunk.id, "root-id");
    assert_eq!(projected.chunk.created, 1_u64);
}
