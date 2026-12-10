use std::sync::Arc;

use betterlite_server_management::python_hooks::PythonHooks;

use crate::job_scheduler::BoxFuture;
use crate::lifespan::{StartupHookError, StartupHooks};

pub struct PyStartupHooks {
    pub hooks: Arc<PythonHooks>,
}

impl StartupHooks for PyStartupHooks {
    fn run<'hooks>(
        &'hooks self,
        specs: &'hooks [String],
    ) -> BoxFuture<'hooks, Result<(), StartupHookError>> {
        Box::pin(async move {
            self.hooks
                .run_startup_hooks(specs)
                .await
                .map_err(|source| StartupHookError::Python { source })
        })
    }
}
