#![cfg(test)]

use rstest::rstest;

use super::Generated;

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
