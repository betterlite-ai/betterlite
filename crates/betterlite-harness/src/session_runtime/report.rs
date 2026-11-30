use rust_decimal::Decimal;

use crate::errors::HarnessError;
use crate::events::RunResult;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::{RunningEndpoint, SessionEndpoints, UsageCounters};
use crate::session_runtime::error::SessionRuntimeError;
use crate::session_runtime::registry::harness_capabilities;
use crate::state::{STATE_VERSION, State};
use crate::types::{Capability, JsonObject, Usage};

impl<S, H, E> AsyncSession<S, H, E>
where
    S: Sandbox + Clone,
    H: BaseHarnessHandler,
    E: SessionEndpoints,
{
    #[must_use]
    pub fn state(&self) -> State {
        let mut native = self.native_id.clone();
        if self.started && !self.closed {
            native = self.handler.native_session_id().or(native);
        }
        State {
            harness: self.config.harness,
            native_session_id: native,
            workdir: self.config.sandbox.workdir().to_owned(),
            model: self.config.parameters.settings.model.clone(),
            version: STATE_VERSION,
        }
    }

    pub async fn detach(&mut self) -> State {
        self.close().await;
        self.state()
    }

    pub async fn stop(&mut self) -> State {
        self.close().await;
        self.state()
    }

    #[must_use]
    pub fn usage_counters(&self) -> UsageCounters {
        match &self.endpoint {
            Some(endpoint) => endpoint.usage_counters(),
            None => UsageCounters {
                usage: self.ctx.outcome.usage,
                cost: self.ctx.outcome.cost,
            },
        }
    }

    pub fn record(&mut self, result: RunResult) {
        // every finished turn stays here so cost and usage can add up the whole session
        self.results.push(result);
    }

    #[must_use]
    pub fn cost(&self) -> Decimal {
        self.results
            .iter()
            .map(|result| result.cost)
            .fold(Decimal::ZERO, Decimal::saturating_add)
    }

    pub fn usage(&self) -> Result<Usage, HarnessError> {
        let mut usage = Usage::default();
        for result in &self.results {
            usage.input_tokens = usage
                .input_tokens
                .checked_add(result.usage.input_tokens)
                .ok_or(HarnessError::TokenOverflow { usage })?;
            usage.output_tokens = usage
                .output_tokens
                .checked_add(result.usage.output_tokens)
                .ok_or(HarnessError::TokenOverflow { usage })?;
            usage.calls = usage
                .calls
                .checked_add(result.usage.calls)
                .ok_or(HarnessError::TokenOverflow { usage })?;
        }
        Ok(usage)
    }

    pub async fn history(&mut self) -> Result<Vec<JsonObject>, SessionRuntimeError> {
        let capabilities = harness_capabilities(self.config.harness);
        if !capabilities.supported.contains(&Capability::History) {
            let unsupported = HarnessError::CapabilityUnsupported {
                harness: self.config.harness,
                capability: Capability::History,
            };
            return Err(SessionRuntimeError::Harness(unsupported));
        }
        self.ensure_ready().await?;
        self.handler
            .history(&self.ctx)
            .await
            .map_err(SessionRuntimeError::from)
    }

    #[must_use]
    pub const fn session_id(&self) -> &str {
        self.ctx.session_id.as_str()
    }

    #[must_use]
    pub const fn closed(&self) -> bool {
        self.closed
    }
}
