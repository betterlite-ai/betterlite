#![cfg(test)]

use super::is_claude_code_user_agent;

#[test]
fn recognizes_claude_code_user_agent_prefixes() {
    assert!(is_claude_code_user_agent("claude-cli/2.0"));
    assert!(is_claude_code_user_agent("claude-code/2.0"));
    assert!(is_claude_code_user_agent("claude-cli/"));
    assert!(is_claude_code_user_agent("claude-code/"));
    assert!(!is_claude_code_user_agent("Claude-code/2.0"));
    assert!(!is_claude_code_user_agent("other/2.0"));
    assert!(!is_claude_code_user_agent(""));
    assert!(!is_claude_code_user_agent("my-claude-code/2.0"));
}
