use std::convert::Infallible;
use std::sync::Arc;

use betterlite_guardrails::guardrail_registry::handler::InMemoryGuardrailHandler;
use betterlite_guardrails::guardrail_registry::rows::GuardrailRows;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_policy::validation::lookup::GuardrailRegistry;
use tokio::sync::{RwLockReadGuard, TryLockError};

// PolicyValidator reads IN_MEMORY_GUARDRAIL_HANDLER at each call, so this reads the live handler instead of a copy
pub struct LiveGuardrails<Rows: GuardrailRows> {
    pub runtime: Arc<GuardrailRuntime<Rows>>,
}

impl<Rows: GuardrailRows> Clone for LiveGuardrails<Rows> {
    fn clone(&self) -> Self {
        Self {
            runtime: Arc::clone(&self.runtime),
        }
    }
}

impl<Rows: GuardrailRows> GuardrailRegistry for LiveGuardrails<Rows> {
    type Error = TryLockError;

    fn list_guardrail_names(&self) -> Result<Vec<String>, TryLockError> {
        let handler = self.runtime.handler().try_read()?;
        Ok(names(&handler))
    }
}

pub struct StartupGuardrails<'runtime>(
    pub(super) RwLockReadGuard<'runtime, InMemoryGuardrailHandler>,
);

impl GuardrailRegistry for StartupGuardrails<'_> {
    type Error = Infallible;

    fn list_guardrail_names(&self) -> Result<Vec<String>, Infallible> {
        Ok(names(&self.0))
    }
}

fn names(handler: &InMemoryGuardrailHandler) -> Vec<String> {
    handler
        .list_in_memory_guardrails()
        .into_iter()
        .map(|guardrail| guardrail.guardrail_name)
        .collect()
}
