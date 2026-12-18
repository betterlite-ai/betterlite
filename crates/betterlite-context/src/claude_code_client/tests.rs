#![cfg(test)]

use super::is_claude_code_user_agent;

#[test]
fn recognizes_claude_code_user_agent_prefixes() {
    let cases = [
        ("claude-cli/2.0", true),
        ("claude-code/2.0", true),
        ("claude-cli/", true),
        ("claude-code/", true),
        ("Claude-code/2.0", false),
        ("other/2.0", false),
        ("", false),
        ("my-claude-code/2.0", false),
    ];
    for (agent, expected) in cases {
        assert_eq!(is_claude_code_user_agent(agent), expected, "{agent}");
    }
}
