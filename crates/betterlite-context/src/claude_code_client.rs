mod tests;

pub const CLAUDE_CODE_USER_AGENTS: [&str; 2] = ["claude-cli/", "claude-code/"];

#[must_use]
pub fn is_claude_code_user_agent(user_agent: &str) -> bool {
    CLAUDE_CODE_USER_AGENTS
        .iter()
        .any(|prefix| user_agent.starts_with(prefix))
}
