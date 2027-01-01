#![cfg(test)]

use rstest::rstest;

use super::{Generated, media_part, media_tokens};
use betterlite_tokenizer::count::request::{Message, Part};
use betterlite_tokenizer::image::settings::Settings;

#[rstest]
#[case::function("response.function_call_arguments.delta")]
#[case::custom("response.custom_tool_call_input.delta")]
#[case::mcp("response.mcp_call_arguments.delta")]
fn generated_usage_limit(#[case] kind: &str) {
    let mut output = Generated::default();
    assert!(output.append("response.output_text.delta", "hi", 4));
    assert!(output.append(kind, "{}", 4));
    assert!(output.append("response.refusal.delta", "ignored", 4));
    assert!(!output.append(kind, "x", 4));
    assert!(!output.append("response.output_text.delta", "x", 4));
    assert_eq!(output.text, "hi");
    assert_eq!(output.arguments, "{}");
}

#[test]
fn response_image_tokens() {
    let mut messages: Vec<Message> = serde_json::from_str(r#"[{"role":"user","content":[
        {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAEAAAABA","detail":"high"}},
        {"type":"text","text":"hello"},
        {"type":"image_url","image_url":{"url":"https://example.invalid/auto"}}
    ]}]"#).unwrap();
    assert_eq!(media_tokens(&mut messages).unwrap(), 340);
    assert_eq!(media_tokens(&mut messages).unwrap(), 0);
}

#[rstest]
#[case::empty("", 0)]
#[case::inline("data:application/pdf;base64,JVBERg==", 85)]
fn response_file_tokens(#[case] data: &str, #[case] expected: u64) {
    let input = format!(r#"{{"type":"file","file":{{"filename":"cat","file_data":"{data}"}}}}"#);
    let mut part: Part = serde_json::from_str(&input).unwrap();
    assert_eq!(
        media_part(&mut part, &Settings::default()).unwrap(),
        expected
    );
    assert!(matches!(part, Part::Text(name) if name == "cat"));
}
