use std::future::{Future, ready};

use futures_core::Stream;
use futures_util::stream;

use crate::context::SessionContext;
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::errors::HarnessError;
use crate::events::Event;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::types::Usage;

const STUB_CONFIG: DeepAgentsHarnessConfig = DeepAgentsHarnessConfig;

pub(crate) struct StubDeepAgents;

impl BaseHarnessHandler for StubDeepAgents {
    type Config = DeepAgentsHarnessConfig;

    fn config(&self) -> &DeepAgentsHarnessConfig {
        &STUB_CONFIG
    }

    fn start<S: Sandbox>(
        &mut self,
        _context: &mut SessionContext<S>,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send {
        ready(Ok(()))
    }

    fn turn<S: Sandbox>(
        &mut self,
        context: &mut SessionContext<S>,
        prompt: &str,
    ) -> impl Stream<Item = Result<Event, HarnessError>> + Send {
        context.outcome.final_text = prompt.to_owned();
        context.outcome.usage = Usage {
            input_tokens: 5,
            output_tokens: 6,
            calls: 1,
        };
        stream::iter([Ok(Event::Text {
            delta: prompt.to_owned(),
        })])
    }

    fn stop<S: Sandbox>(
        &mut self,
        _context: &mut SessionContext<S>,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send {
        ready(Ok(()))
    }

    fn native_session_id(&self) -> Option<String> {
        None
    }

    fn resume<S: Sandbox>(
        &mut self,
        _context: &mut SessionContext<S>,
        _native_session_id: &str,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send {
        ready(Ok(()))
    }
}
