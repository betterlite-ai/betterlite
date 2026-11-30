pub mod args;
pub mod dispatch;
mod tests;

use crate::cli_handler::CLIHarnessHandler;
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::handlers::BaseHarnessHandler;
use crate::providers::claude_code::ClaudeCodeHarnessConfig;
use crate::providers::codex::transformation::CodexHarnessConfig;
use crate::providers::opencode::transformation::OpenCodeHarnessConfig;
use crate::sandbox::Sandbox;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::ServedEndpoints;

pub enum LaunchedSession<S, D>
where
    S: Sandbox + Clone + Send + 'static,
    D: BaseHarnessHandler<Config = DeepAgentsHarnessConfig> + Send + 'static,
{
    ClaudeCode(AsyncSession<S, CLIHarnessHandler<ClaudeCodeHarnessConfig>, ServedEndpoints>),
    Codex(AsyncSession<S, CLIHarnessHandler<CodexHarnessConfig>, ServedEndpoints>),
    OpenCode(AsyncSession<S, CLIHarnessHandler<OpenCodeHarnessConfig>, ServedEndpoints>),
    DeepAgents(AsyncSession<S, D, ServedEndpoints>),
}
