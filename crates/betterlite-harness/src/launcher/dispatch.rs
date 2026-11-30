mod open;
mod resume;
mod run_once;
mod stream_once;

use rust_decimal::Decimal;

use crate::agent_api::args::SessionArgs;
use crate::agent_api::error::{AgentBuildError, AgentRunError};
use crate::agent_api::run::RunSession as _;
use crate::agent_api::session::aagent_session;
use crate::agent_api::stream::{AsyncEventStream, StreamSession as _};
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::errors::HarnessError;
use crate::events::RunResult;
use crate::handlers::BaseHarnessHandler;
use crate::providers::claude_code::ClaudeCodeHarnessConfig;
use crate::providers::codex::transformation::CodexHarnessConfig;
use crate::providers::opencode::transformation::OpenCodeHarnessConfig;
use crate::sandbox::Sandbox;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::ServedEndpoints;
use crate::session_runtime::error::SessionRuntimeError;
use crate::state::State;
use crate::types::{Harness, JsonObject, Usage};

use super::LaunchedSession;
use super::args::{LaunchArgs, ResumeLaunch};
use open::open_cli;
use resume::resume_session;
use run_once::run_session;
use stream_once::stream_session;

impl<S, D> LaunchedSession<S, D>
where
    S: Sandbox + Clone + Send + 'static,
    D: BaseHarnessHandler<Config = DeepAgentsHarnessConfig> + Send + 'static,
{
    pub fn open(
        args: LaunchArgs<S>,
        endpoints: ServedEndpoints,
        deep_agents: D,
    ) -> Result<Self, AgentBuildError> {
        match args.harness {
            Harness::ClaudeCode => Ok(Self::ClaudeCode(open_cli(
                args,
                endpoints,
                ClaudeCodeHarnessConfig,
            )?)),
            Harness::Codex => Ok(Self::Codex(open_cli(args, endpoints, CodexHarnessConfig)?)),
            Harness::OpenCode => Ok(Self::OpenCode(open_cli(
                args,
                endpoints,
                OpenCodeHarnessConfig,
            )?)),
            Harness::DeepAgents => Ok(Self::DeepAgents(aagent_session(SessionArgs {
                harness: args.harness,
                sandbox: args.sandbox,
                parameters: args.parameters,
                proxy: args.proxy,
                directory: args.directory,
                handler: deep_agents,
                endpoints,
            })?)),
        }
    }

    // ast-grep-ignore: no-one-line-functions - B143's resume entry point, and the whole flow is the call
    pub fn resume(
        args: ResumeLaunch<S>,
        endpoints: ServedEndpoints,
        deep_agents: D,
    ) -> Result<Self, AgentBuildError> {
        resume_session(args, endpoints, deep_agents)
    }

    // ast-grep-ignore: no-one-line-functions - B143's run_once entry point, and the whole flow is the call
    pub async fn run_once(
        args: LaunchArgs<S>,
        prompt: String,
        endpoints: ServedEndpoints,
        deep_agents: D,
    ) -> Result<RunResult, AgentRunError> {
        run_session(args, prompt, endpoints, deep_agents).await
    }

    // ast-grep-ignore: no-one-line-functions - B143's stream_once entry point, and the whole flow is the call
    pub fn stream_once(
        args: LaunchArgs<S>,
        prompt: String,
        endpoints: ServedEndpoints,
        deep_agents: D,
    ) -> Result<AsyncEventStream<'static>, AgentBuildError> {
        stream_session(args, prompt, endpoints, deep_agents)
    }

    #[must_use]
    pub const fn harness(&self) -> Harness {
        match self {
            Self::ClaudeCode(session) => session.config.harness,
            Self::Codex(session) => session.config.harness,
            Self::OpenCode(session) => session.config.harness,
            Self::DeepAgents(session) => session.config.harness,
        }
    }

    #[must_use]
    pub const fn session_id(&self) -> &str {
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
        match self {
            Self::ClaudeCode(session) => AsyncSession::history(session).await,
            Self::Codex(session) => AsyncSession::history(session).await,
            Self::OpenCode(session) => AsyncSession::history(session).await,
            Self::DeepAgents(session) => AsyncSession::history(session).await,
        }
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
    pub const fn results(&self) -> &[RunResult] {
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

    // detach and stop are the same close-then-state, as AsyncSession has them
    pub async fn stop(&mut self) -> State {
        self.close().await;
        self.state()
    }
}
