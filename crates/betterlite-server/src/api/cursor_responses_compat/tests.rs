#![cfg(test)]

use betterlite_core::api::cursor_responses_compat::{
    CursorResponsesCompatInput, Dialect, ServedModelLookup, parse_variant,
};
use betterlite_prompts::arguments::json::Object;
use rstest::rstest;

#[rstest]
#[case::flat(r#"{"tools":[{"type":"custom","name":"ApplyPatch","format":{"type":"text"}},{"type":"function","name":"read_file","parameters":{"type":"object"}}],"tool_choice":{"type":"function","name":"read_file"}}"#,
r#"{"tools":[{"type":"custom","custom":{"name":"ApplyPatch","format":{"type":"text"}}},{"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}],"tool_choice":{"type":"function","function":{"name":"read_file"}}}"#)]
#[case::grammar(r#"{"tool_choice":{"type":"custom","name":"patch","description":"edit","format":{"type":"grammar","definition":"start: patch","syntax":"lark"}}}"#,
r#"{"tool_choice":{"type":"custom","custom":{"name":"patch","description":"edit","format":{"type":"grammar","grammar":{"definition":"start: patch","syntax":"lark"}}}}}"#)]
#[case::strict(r#"{"tools":[{"type":"function","name":"run","description":"exec","strict":false}]}"#,
r#"{"tools":[{"type":"function","function":{"name":"run","description":"exec","strict":false}}]}"#)]
#[case::passthrough(r#"{"tools":["auto","none",null,42,{"type":"function","description":"no name"},{"type":"search","name":"net"}],"tool_choice":"required"}"#,
r#"{"tools":["auto","none",null,42,{"type":"function","description":"no name"},{"type":"search","name":"net"}],"tool_choice":"required"}"#)]
#[case::unknown(r#"{"tools":42,"tool_choice":{"type":"custom","name":"raw","format":{"type":"future","other":7}}}"#,
r#"{"tools":42,"tool_choice":{"type":"custom","custom":{"name":"raw","format":{"type":"future","other":7}}}}"#)]
fn tool_envelope(#[case] flat: &str, #[case] nested: &str) {
    let chat = input(nested);
    let response = input(flat);
    assert_eq!(response.clone().normalize(Dialect::Chat).body, chat.body);
    assert_eq!(chat.normalize(Dialect::Responses).body, response.body);
}

#[test]
fn mixed_envelopes() {
    let mixed = input(
        r#"{"tools":[{"type":"custom","name":"ignored","description":"top","custom":{"name":"nested","format":{"type":"grammar","syntax":"lark"}},"strict":false},{"type":"function","name":"flat","function":{},"format":"invalid"},{"type":"custom","custom":3,"name":"x","format":"text"}],"tool_choice":null}"#,
    );
    let chat = mixed.clone().normalize(Dialect::Chat);
    let expected = input(
        r#"{"tools":[{"type":"custom","custom":{"name":"nested","description":"top","format":{"type":"grammar","grammar":{"syntax":"lark"}}}},{"type":"function","function":{"name":"flat"}},{"type":"custom","custom":{"name":"x","format":"text"}}],"tool_choice":null}"#,
    );
    assert_eq!(chat.body, expected.body);
    let flat = mixed.normalize(Dialect::Responses);
    assert_eq!(flat.body, expected.normalize(Dialect::Responses).body);
}

#[rstest]
#[case::both(r#"{"messages":[{"role":"user"}],"input":"hello"}"#, Dialect::Chat)]
#[case::empty(r#"{"messages":[]}"#, Dialect::Chat)]
#[case::null(r#"{"messages":null}"#, Dialect::Chat)]
#[case::empty_stub(r#"{"messages":[],"input":[]}"#, Dialect::Responses)]
#[case::null_stub(r#"{"messages":null,"input":null}"#, Dialect::Responses)]
#[case::input_only(r#"{"input":"hello"}"#, Dialect::Responses)]
#[case::neither("{}", Dialect::Responses)]
fn body_detection(#[case] source: &str, #[case] expected: Dialect) {
    let body = input(source);
    assert_eq!(body.dialect(), expected);
    assert_eq!(body.clone().normalize(expected).body, body.body);
}

fn input(body: &str) -> CursorResponsesCompatInput {
    CursorResponsesCompatInput {
        body: serde_json::from_str::<Object>(body).unwrap(),
    }
}

struct Catalog;
impl ServedModelLookup for Catalog {
    fn is_recognized_model(&self, model: &str) -> bool {
        matches!(model, "claude-opus-5" | "claude-opus-5-thinking-none")
    }
    fn is_team_public_model(&self, model: &str) -> bool {
        matches!(model, "team" | "team-fast")
    }
    fn matches_model_pattern(&self, model: &str) -> bool {
        matches!(model, "wild" | "wild-thinking-max")
    }
}

#[rstest]
#[case::chat(
    r#"{"model":"claude-opus-5-thinking-xhigh-fast","messages":[]}"#,
    r#"{"model":"claude-opus-5","messages":[],"reasoning_effort":"xhigh"}"#
)]
#[case::bare(r#"{"model":"claude-opus-5-fast"}"#, r#"{"model":"claude-opus-5"}"#)]
#[case::explicit(
    r#"{"model":"claude-opus-5-thinking-high","messages":[],"reasoning_effort":"low"}"#,
    r#"{"model":"claude-opus-5","messages":[],"reasoning_effort":"low"}"#
)]
#[case::explicit_null(
    r#"{"model":"team-thinking-high","messages":null,"reasoning_effort":null}"#,
    r#"{"model":"team","messages":null,"reasoning_effort":null}"#
)]
#[case::nested(
    r#"{"model":"wild-thinking-medium","reasoning":{"effort":"low"}}"#,
    r#"{"model":"wild","reasoning":{"effort":"low"}}"#
)]
#[case::summary(
    r#"{"model":"team-thinking-minimal","reasoning":{"summary":"auto","effort":""}}"#,
    r#"{"model":"team","reasoning":{"summary":"auto","effort":"minimal"}}"#
)]
#[case::replace(
    r#"{"model":"wild-thinking-high","reasoning":42}"#,
    r#"{"model":"wild","reasoning":{"effort":"high"}}"#
)]
#[case::insert(
    r#"{"model":"claude-opus-5-thinking-max","input":"a"}"#,
    r#"{"model":"claude-opus-5","input":"a","reasoning":{"effort":"max"}}"#
)]
fn variant_resolution(#[case] source: &str, #[case] expected: &str) {
    let mut request = input(source);
    assert!(request.resolve(Some(&Catalog)));
    assert_eq!(request.body, input(expected).body);
}

#[rstest]
#[case::missing("{}")]
#[case::number(r#"{"model":42}"#)]
#[case::recognized(r#"{"model":"claude-opus-5-thinking-none"}"#)]
#[case::public(r#"{"model":"team-fast"}"#)]
#[case::pattern(r#"{"model":"wild-thinking-max"}"#)]
#[case::unknown(r#"{"model":"other-fast"}"#)]
#[case::ordinary(r#"{"model":"other"}"#)]
fn untouched(#[case] source: &str) {
    let mut request = input(source);
    assert!(!request.resolve(Some(&Catalog)));
    assert_eq!(request.body, input(source).body);
}

#[rstest]
#[case::none("a-thinking-none", "a", Some("none"))]
#[case::low("a-thinking-low", "a", Some("low"))]
#[case::last("a-thinking-high-thinking-max-fast", "a-thinking-high", Some("max"))]
#[case::unknown("a-thinking-extreme-fast", "a-thinking-extreme", None)]
#[case::empty("-thinking-high", "-thinking-high", None)]
#[case::once("a-fast-fast", "a-fast", None)]
fn suffix(#[case] model: &str, #[case] base: &str, #[case] effort: Option<&str>) {
    assert_eq!(parse_variant(model), (base, effort));
    let mut absent = input(r#"{"model":"team-thinking-low"}"#);
    assert!(!absent.resolve(None));
}
