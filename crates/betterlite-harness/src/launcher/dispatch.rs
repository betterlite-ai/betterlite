use rust_decimal::Decimal;

use crate::agent_api::args::StateInput;
use crate::agent_api::error::{AgentBuildError, AgentRunError};
use crate::agent_api::run::{RunSession as _, arun_agent};
use crate::agent_api::session::{aagent_resume, aagent_session};
use crate::agent_api::stream::{AsyncEventStream, StreamSession as _, astream_agent};
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::errors::HarnessError;
use crate::events::RunResult;
use crate::handlers::BaseHarnessHandler;
use crate::providers::claude_code::ClaudeCodeHarnessConfig;
use crate::providers::codex::transformation::CodexHarnessConfig;
use crate::providers::opencode::transformation::OpenCodeHarnessConfig;
use crate::sandbox::Sandbox;
use crate::session_runtime::endpoint::ServedEndpoints;
use crate::session_runtime::error::SessionRuntimeError;
use crate::state::State;
use crate::types::{Harness, JsonObject, Usage};

use super::LaunchedSession;
use super::args::{LaunchArgs, ResumeLaunch, cli_handler, resume_args, run_args, session_args};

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
            Harness::ClaudeCode => Ok(Self::ClaudeCode(aagent_session(session_args(
                args,
                cli_handler(ClaudeCodeHarnessConfig),
                endpoints,
            ))?)),
            Harness::Codex => Ok(Self::Codex(aagent_session(session_args(
                args,
                cli_handler(CodexHarnessConfig),
                endpoints,
            ))?)),
            Harness::OpenCode => Ok(Self::OpenCode(aagent_session(session_args(
                args,
                cli_handler(OpenCodeHarnessConfig),
                endpoints,
            ))?)),
            Harness::DeepAgents => Ok(Self::DeepAgents(aagent_session(session_args(
                args,
                deep_agents,
                endpoints,
            ))?)),
        }
    }

    pub fn resume(
        args: ResumeLaunch<S>,
        endpoints: ServedEndpoints,
        deep_agents: D,
    ) -> Result<Self, AgentBuildError> {
        let state = match args.state {
            StateInput::State(state) => *state,
            StateInput::Bytes(bytes) => State::loads(&bytes).map_err(AgentBuildError::State)?,
        };
        let harness = state.harness;
        let loaded = ResumeLaunch {
            state: StateInput::State(Box::new(state)),
            sandbox: args.sandbox,
            parameters: args.parameters,
            proxy: args.proxy,
            directory: args.directory,
        };
        match harness {
            Harness::ClaudeCode => Ok(Self::ClaudeCode(aagent_resume(resume_args(
                loaded,
                cli_handler(ClaudeCodeHarnessConfig),
                endpoints,
            ))?)),
            Harness::Codex => Ok(Self::Codex(aagent_resume(resume_args(
                loaded,
                cli_handler(CodexHarnessConfig),
                endpoints,
            ))?)),
            Harness::OpenCode => Ok(Self::OpenCode(aagent_resume(resume_args(
                loaded,
                cli_handler(OpenCodeHarnessConfig),
                endpoints,
            ))?)),
            Harness::DeepAgents => Ok(Self::DeepAgents(aagent_resume(resume_args(
                loaded,
                deep_agents,
                endpoints,
            ))?)),
        }
    }

    pub async fn run_once(
        args: LaunchArgs<S>,
        prompt: String,
        endpoints: ServedEndpoints,
        deep_agents: D,
    ) -> Result<RunResult, AgentRunError> {
        match args.harness {
            Harness::ClaudeCode => {
                arun_agent(run_args(
                    args,
                    prompt,
                    cli_handler(ClaudeCodeHarnessConfig),
                    endpoints,
                ))
                .await
            }
            Harness::Codex => {
                arun_agent(run_args(
                    args,
                    prompt,
                    cli_handler(CodexHarnessConfig),
                    endpoints,
                ))
                .await
            }
            Harness::OpenCode => {
                arun_agent(run_args(
                    args,
                    prompt,
                    cli_handler(OpenCodeHarnessConfig),
                    endpoints,
                ))
                .await
            }
            Harness::DeepAgents => arun_agent(run_args(args, prompt, deep_agents, endpoints)).await,
        }
    }

    pub fn stream_once(
        args: LaunchArgs<S>,
        prompt: String,
        endpoints: ServedEndpoints,
        deep_agents: D,
    ) -> Result<AsyncEventStream<'static>, AgentBuildError> {
        match args.harness {
            Harness::ClaudeCode => astream_agent(run_args(
                args,
                prompt,
                cli_handler(ClaudeCodeHarnessConfig),
                endpoints,
            )),
            Harness::Codex => astream_agent(run_args(
                args,
                prompt,
                cli_handler(CodexHarnessConfig),
                endpoints,
            )),
            Harness::OpenCode => astream_agent(run_args(
                args,
                prompt,
                cli_handler(OpenCodeHarnessConfig),
                endpoints,
            )),
            Harness::DeepAgents => astream_agent(run_args(args, prompt, deep_agents, endpoints)),
        }
    }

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
        match self {
            Self::ClaudeCode(session) => session.history().await,
            Self::Codex(session) => session.history().await,
            Self::OpenCode(session) => session.history().await,
            Self::DeepAgents(session) => session.history().await,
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
        match self {
            Self::ClaudeCode(session) => session.stop().await,
            Self::Codex(session) => session.stop().await,
            Self::OpenCode(session) => session.stop().await,
            Self::DeepAgents(session) => session.stop().await,
        }
    }
}
