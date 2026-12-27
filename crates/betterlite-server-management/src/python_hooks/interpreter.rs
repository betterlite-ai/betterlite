use std::sync::Arc;

use betterlite_guardrails::custom_code_execution::python_host::source::{
    InterpreterSource, InterpreterUnavailable,
};
use betterlite_pyhost::host::PythonHost;
use tokio::runtime::Handle;

use super::PythonHooks;

// The sandbox worker that asks is a plain or spawn_blocking thread, never a runtime worker, so block_on may wait here
pub struct HooksInterpreter {
    pub hooks: Arc<PythonHooks>,
    pub runtime: Handle,
}

impl InterpreterSource for HooksInterpreter {
    fn interpreter(&self) -> Result<PythonHost, InterpreterUnavailable> {
        let hooks = &self.hooks;
        let started = self
            .runtime
            .block_on(hooks.inner.get_or_try_init(|| hooks.start_runtime()));
        started
            .map(|runtime| runtime.host.clone())
            .map_err(|error| InterpreterUnavailable {
                message: error.to_string(),
            })
    }
}
