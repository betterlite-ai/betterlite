use std::future::{Future, ready};
use std::io;

use futures_core::Stream;
use futures_util::stream;

use crate::context::SessionContext;
use crate::deepagents::transformation::config::DeepAgentsHarnessConfig;
use crate::errors::HarnessError;
use crate::events::Event;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;

const STUB_CONFIG: DeepAgentsHarnessConfig = DeepAgentsHarnessConfig;

pub(crate) struct StartFails;

impl BaseHarnessHandler for StartFails {
    type Config = DeepAgentsHarnessConfig;

    fn config(&self) -> &DeepAgentsHarnessConfig {
        &STUB_CONFIG
    }

    fn start<S: Sandbox>(
        &mut self,
        _context: &mut SessionContext<S>,
    ) -> impl Future<Output = Result<(), HarnessError>> + Send {
        ready(Err(HarnessError::InstallFailed(io::Error::other(
            "the handler start must fail",
        ))))
    }

    fn turn<S: Sandbox>(
        &mut self,
        _context: &mut SessionContext<S>,
        _prompt: &str,
    ) -> impl Stream<Item = Result<Event, HarnessError>> + Send {
        stream::empty()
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
