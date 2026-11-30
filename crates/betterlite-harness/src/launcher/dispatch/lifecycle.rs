use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session_runtime::error::SessionRuntimeError;
use crate::state::State;

use super::super::LaunchedSession;

impl<S, D> LaunchedSession<S, D>
where
    S: Sandbox + Clone + Send + 'static,
    D: BaseHarnessHandler<Config = DeepAgentsHarnessConfig> + Send + 'static,
{
    pub async fn start(&mut self) -> Result<(), SessionRuntimeError> {
        match self {
            Self::ClaudeCode(session) => session.start().await,
            Self::Codex(session) => session.start().await,
            Self::OpenCode(session) => session.start().await,
            Self::DeepAgents(session) => session.start().await,
        }
    }

    pub async fn stop(&mut self) -> State {
        match self {
            Self::ClaudeCode(session) => session.stop().await,
            Self::Codex(session) => session.stop().await,
            Self::OpenCode(session) => session.stop().await,
            Self::DeepAgents(session) => session.stop().await,
        }
    }
}
