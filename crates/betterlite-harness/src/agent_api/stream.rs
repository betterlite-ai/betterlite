use std::pin::Pin;
use std::task::{Context, Poll};

use async_stream::stream;
use futures_core::Stream;
use futures_util::StreamExt as _;

use crate::agent_api::args::RunArgs;
use crate::agent_api::error::{AgentBuildError, AgentRunError};
use crate::agent_api::run::arun_agent;
use crate::agent_api::session::aagent_session;
use crate::events::{Event, RunResult};
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::SessionEndpoints;
use crate::session_runtime::error::SessionRuntimeError;
use crate::turn_runtime::TurnEvents as _;
use crate::turn_runtime::control::TurnControl;

type Source<'source> =
    Pin<Box<dyn Stream<Item = Result<Event, SessionRuntimeError>> + Send + 'source>>;

pub struct AsyncEventStream<'source> {
    source: Source<'source>,
    control: TurnControl,
    result: Option<RunResult>,
}

impl AsyncEventStream<'_> {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions
    pub const fn result(&self) -> Option<&RunResult> {
        self.result.as_ref()
    }

    // ast-grep-ignore: no-one-line-functions
    pub fn cancel(&self) {
        self.control.cancel();
    }

    pub async fn aclose(mut self) {
        self.control.cancel();
        while self.source.next().await.is_some() {}
    }
}

impl Stream for AsyncEventStream<'_> {
    type Item = Result<Event, SessionRuntimeError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        let polled = this.source.as_mut().poll_next(cx);
        if let Poll::Ready(Some(Ok(Event::Done { result }))) = &polled {
            this.result = Some(result.clone());
        }
        polled
    }
}

pub trait StreamSession {
    fn astream(&mut self, prompt: String) -> AsyncEventStream<'_>;
}

impl<S, H, E> StreamSession for AsyncSession<S, H, E>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
{
    fn astream(&mut self, prompt: String) -> AsyncEventStream<'_> {
        let control = TurnControl::default();
        let source: Source<'_> = Box::pin(self.turn_events(prompt, control.clone(), true));
        AsyncEventStream {
            source,
            control,
            result: None,
        }
    }
}

pub enum AgentOutcome {
    Result(RunResult),
    Stream(AsyncEventStream<'static>),
}

pub fn astream_agent<S, H, E>(
    args: RunArgs<S, H, E>,
) -> Result<AsyncEventStream<'static>, AgentBuildError>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
    <E as SessionEndpoints>::Running: 'static,
{
    let RunArgs { prompt, session } = args;
    let built = aagent_session(session)?;
    let control = TurnControl::default();
    let source = one_shot(built, prompt, control.clone());
    Ok(AsyncEventStream {
        source,
        control,
        result: None,
    })
}

pub async fn aagent<S, H, E>(
    args: RunArgs<S, H, E>,
    stream: bool,
) -> Result<AgentOutcome, AgentRunError>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
    <E as SessionEndpoints>::Running: 'static,
{
    if stream {
        let events = astream_agent(args)?;
        Ok(AgentOutcome::Stream(events))
    } else {
        let result = arun_agent(args).await?;
        Ok(AgentOutcome::Result(result))
    }
}

// LiteLLM's _one_shot: the session closes when Done passes, before the reader gets it
fn one_shot<S, H, E>(
    mut session: AsyncSession<S, H, E>,
    prompt: String,
    control: TurnControl,
) -> Source<'static>
where
    S: Sandbox + Clone + Send + 'static,
    H: BaseHarnessHandler + Send + 'static,
    E: SessionEndpoints + Send + 'static,
    <E as SessionEndpoints>::Running: 'static,
{
    Box::pin(stream! {
        if let Err(error) = session.start().await {
            session.close().await;
            yield Err(error);
            return;
        }
        let mut held: Vec<Result<Event, SessionRuntimeError>> = Vec::new();
        let mut turn = Box::pin(session.turn_events(prompt, control, true));
        while let Some(item) = turn.next().await {
            let done = matches!(&item, Ok(Event::Done { .. }));
            let failed = item.is_err();
            if done || failed || !held.is_empty() {
                held.push(item);
            } else {
                yield item;
            }
            if failed {
                break;
            }
        }
        drop(turn);
        session.close().await;
        for item in held {
            yield item;
        }
    })
}
