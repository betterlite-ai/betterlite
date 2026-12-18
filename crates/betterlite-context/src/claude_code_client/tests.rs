#![cfg(test)]

use rstest::rstest;

use super::is_claude_code_user_agent;

#[rstest]
#[case::cli("claude-cli/2.0", true)]
#[case::code("claude-code/2.0", true)]
#[case::cli_prefix_only("claude-cli/", true)]
#[case::code_prefix_only("claude-code/", true)]
#[case::case_sensitive("Claude-code/2.0", false)]
#[case::other("other/2.0", false)]
#[case::empty("", false)]
#[case::embedded("my-claude-code/2.0", false)]
fn recognizes_claude_code_user_agent_prefixes(#[case] agent: &str, #[case] expected: bool) {
    assert_eq!(is_claude_code_user_agent(agent), expected);
}
