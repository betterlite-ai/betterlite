// the similarity check compares functions within one file, and the four constructors differ only by variant
mod open;
mod resume;
mod run_once;
mod stream_once;

use rust_decimal::Decimal;

use crate::agent_api::error::AgentRunError;
use crate::agent_api::run::RunSession as _;
use crate::agent_api::stream::{AsyncEventStream, StreamSession as _};
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::errors::HarnessError;
use crate::events::RunResult;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session_runtime::error::SessionRuntimeError;
use crate::state::State;
use crate::types::{Harness, JsonObject, Usage};

use super::LaunchedSession;

impl<S, D> LaunchedSession<S, D>
where
    S: Sandbox + Clone + Send + 'static,
    D: BaseHarnessHandler<Config = DeepAgentsHarnessConfig> + Send + 'static,
{
    #[must_use]
    pub fn harness(&self) -> Harness {
        match self {
            Self::ClaudeCode(session) => session.config.harness,
            Self::Codex(session) => session.config.harness,
            Self::OpenCode(session) => session.config.harness,
            Self::DeepAgents(session) => session.config.harness,
        }
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        match self {
            Self::ClaudeCode(session) => session.ctx.session_id.as_str(),
            Self::Codex(session) => session.ctx.session_id.as_str(),
            Self::OpenCode(session) => session.ctx.session_id.as_str(),
            Self::DeepAgents(session) => session.ctx.session_id.as_str(),
        }
    }

    pub async fn start(&mut self) -> Result<(), SessionRuntimeError> {
        match self {
            Self::ClaudeCode(session) => session.start().await,
            Self::Codex(session) => session.start().await,
            Self::OpenCode(session) => session.start().await,
            Self::DeepAgents(session) => session.start().await,
        }
    }

    pub async fn arun(&mut self, prompt: String) -> Result<RunResult, AgentRunError> {
        match self {
            Self::ClaudeCode(session) => session.arun(prompt).await,
            Self::Codex(session) => session.arun(prompt).await,
            Self::OpenCode(session) => session.arun(prompt).await,
            Self::DeepAgents(session) => session.arun(prompt).await,
        }
    }

    pub fn astream(&mut self, prompt: String) -> AsyncEventStream<'_> {
        match self {
            Self::ClaudeCode(session) => session.astream(prompt),
            Self::Codex(session) => session.astream(prompt),
            Self::OpenCode(session) => session.astream(prompt),
            Self::DeepAgents(session) => session.astream(prompt),
        }
    }

    pub async fn history(&mut self) -> Result<Vec<JsonObject>, SessionRuntimeError> {
        history_of(self).await
    }

    #[must_use]
    pub fn cost(&self) -> Decimal {
        match self {
            Self::ClaudeCode(session) => session.cost(),
            Self::Codex(session) => session.cost(),
            Self::OpenCode(session) => session.cost(),
            Self::DeepAgents(session) => session.cost(),
        }
    }

    pub fn usage(&self) -> Result<Usage, HarnessError> {
        match self {
            Self::ClaudeCode(session) => session.usage(),
            Self::Codex(session) => session.usage(),
            Self::OpenCode(session) => session.usage(),
            Self::DeepAgents(session) => session.usage(),
        }
    }

    #[must_use]
    pub fn results(&self) -> &[RunResult] {
        match self {
            Self::ClaudeCode(session) => session.results.as_slice(),
            Self::Codex(session) => session.results.as_slice(),
            Self::OpenCode(session) => session.results.as_slice(),
            Self::DeepAgents(session) => session.results.as_slice(),
        }
    }

    #[must_use]
    pub fn state(&self) -> State {
        match self {
            Self::ClaudeCode(session) => session.state(),
            Self::Codex(session) => session.state(),
            Self::OpenCode(session) => session.state(),
            Self::DeepAgents(session) => session.state(),
        }
    }

    pub async fn close(&mut self) {
        match self {
            Self::ClaudeCode(session) => session.close().await,
            Self::Codex(session) => session.close().await,
            Self::OpenCode(session) => session.close().await,
            Self::DeepAgents(session) => session.close().await,
        }
    }

    pub async fn detach(&mut self) -> State {
        match self {
            Self::ClaudeCode(session) => session.detach().await,
            Self::Codex(session) => session.detach().await,
            Self::OpenCode(session) => session.detach().await,
            Self::DeepAgents(session) => session.detach().await,
        }
    }

    pub async fn stop(&mut self) -> State {
        self.detach().await
    }
}

async fn history_of<S, D>(
    session: &mut LaunchedSession<S, D>,
) -> Result<Vec<JsonObject>, SessionRuntimeError>
where
    S: Sandbox + Clone + Send + 'static,
    D: BaseHarnessHandler<Config = DeepAgentsHarnessConfig> + Send + 'static,
{
    match session {
        LaunchedSession::ClaudeCode(session) => session.history().await,
        LaunchedSession::Codex(session) => session.history().await,
        LaunchedSession::OpenCode(session) => session.history().await,
        LaunchedSession::DeepAgents(session) => session.history().await,
    }
}
