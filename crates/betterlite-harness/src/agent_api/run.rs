use std::future::Future;
use std::pin::pin;

use futures_core::Stream;
use futures_util::StreamExt as _;

use crate::agent_api::args::{RunArgs, SessionArgs};
use crate::agent_api::error::{AgentBuildError, AgentRunError};
use crate::events::{Event, RunResult};
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session::build_config;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::SessionEndpoints;
use crate::session_runtime::error::SessionRuntimeError;
use crate::turn_runtime::TurnEvents as _;
use crate::turn_runtime::control::TurnControl;

pub trait RunSession {
    fn arun(
        &mut self,
        prompt: String,
    ) -> impl Future<Output = Result<RunResult, AgentRunError>> + Send;
}

impl<S, H, E> RunSession for AsyncSession<S, H, E>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
{
    async fn arun(&mut self, prompt: String) -> Result<RunResult, AgentRunError> {
        collect_result(self.turn_events(prompt, TurnControl::default(), false)).await
    }
}

// LiteLLM's _collect: the last Done wins and a stream that ends without one is an error
pub(crate) async fn collect_result<StreamSource>(
    events: StreamSource,
) -> Result<RunResult, AgentRunError>
where
    StreamSource: Stream<Item = Result<Event, SessionRuntimeError>> + Send,
{
    let mut source = pin!(events);
    let mut result = None;
    while let Some(item) = source.next().await {
        if let Event::Done { result: done } = item? {
            result = Some(done);
        }
    }
    result.ok_or(AgentRunError::NoResult)
}

pub async fn arun_agent<S, H, E>(args: RunArgs<S, H, E>) -> Result<RunResult, AgentRunError>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
{
    let RunArgs {
        prompt,
        session: session_args,
    } = args;
    let SessionArgs {
        harness,
        sandbox,
        parameters,
        proxy,
        directory,
        handler,
        endpoints,
    } = session_args;
    let config = build_config(harness, sandbox, parameters, &proxy, &directory)
        .map_err(AgentBuildError::Build)?;
    let mut session = AsyncSession::new(config, handler, endpoints, None, false)
        .map_err(AgentBuildError::Session)?;
    session.start().await?;
    let result = session.arun(prompt).await;
    session.close().await;
    result
}
