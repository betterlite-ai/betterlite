#![cfg_attr(
    not(test),
    expect(dead_code, reason = "B4847 calls interrupt, begin_turn and end_turn")
)]

pub mod endpoint;
pub mod error;
pub mod registry;
mod tests;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rust_decimal::Decimal;
use uuid::Uuid;

use crate::context::SessionContext;
use crate::errors::HarnessError;
use crate::events::RunResult;
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session::{SessionConfig, context_for};
use crate::session_runtime::endpoint::{
    EndpointRequest, RunningEndpoint as _, SessionEndpoints, UsageCounters,
};
use crate::session_runtime::error::SessionRuntimeError;
use crate::session_runtime::registry::{
    check_resume, harness_capabilities, uses_model_endpoint, validate_environment_for, validate_for,
};
use crate::state::{STATE_VERSION, State};
use crate::types::{Capability, JsonObject, Usage};

#[expect(
    clippy::struct_excessive_bools,
    reason = "started, closed and restart_needed are three independent LiteLLM session latches, never bits of one mode"
)]
pub struct AsyncSession<S, H, E>
where
    S: Sandbox + Clone,
    H: BaseHarnessHandler,
    E: SessionEndpoints,
{
    pub(crate) config: SessionConfig<S>,
    pub(crate) ctx: SessionContext<S>,
    pub(crate) handler: H,
    pub(crate) results: Vec<RunResult>,
    endpoint: Option<E::Running>,
    resume_from: Option<String>,
    native_id: Option<String>,
    started: bool,
    pub(crate) closed: bool,
    busy: Arc<AtomicBool>,
    restart_needed: bool,
    endpoints: E,
}

pub(crate) struct TurnPermit {
    busy: Arc<AtomicBool>,
}

impl Drop for TurnPermit {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::Release);
    }
}

impl<S, H, E> AsyncSession<S, H, E>
where
    S: Sandbox + Clone,
    H: BaseHarnessHandler,
    E: SessionEndpoints,
{
    pub fn new(
        config: SessionConfig<S>,
        handler: H,
        endpoints: E,
        resume_from: Option<String>,
        interactive: bool,
    ) -> Result<Self, SessionRuntimeError> {
        validate_for(config.harness, &config, interactive)?;
        let capabilities = harness_capabilities(config.harness);
        check_resume(config.harness, &capabilities, resume_from.as_deref())?;
        let ctx = context_for(&config, Uuid::new_v4());
        validate_environment_for(config.harness)(&ctx)?;
        Ok(Self {
            config,
            ctx,
            handler,
            results: Vec::new(),
            endpoint: None,
            native_id: resume_from.clone(),
            resume_from,
            started: false,
            closed: false,
            busy: Arc::new(AtomicBool::new(false)),
            restart_needed: false,
            endpoints,
        })
    }

    pub async fn start(&mut self) -> Result<(), SessionRuntimeError> {
        if self.closed {
            return Err(SessionRuntimeError::Harness(HarnessError::SessionClosed));
        }
        if self.started {
            return Ok(());
        }
        self.open_endpoint().await?;
        if let Err(error) = self.launch().await {
            self.close_endpoint().await;
            return Err(error);
        }
        self.started = true;
        Ok(())
    }

    async fn open_endpoint(&mut self) -> Result<(), SessionRuntimeError> {
        if !uses_model_endpoint(self.config.harness) || self.endpoint.is_some() {
            return Ok(());
        }
        let settings = &self.config.parameters.settings;
        let request = EndpointRequest {
            harness: self.config.harness,
            model: settings.model.clone(),
            gateway: settings.gateway.clone(),
            api_key: settings.api_key.clone(),
            api_base: settings.api_base.clone(),
            metadata: settings.metadata.clone(),
        };
        let running = self.endpoints.open(request).await?;
        self.ctx.endpoint = Some(running.access());
        self.endpoint = Some(running);
        Ok(())
    }

    async fn launch(&mut self) -> Result<(), SessionRuntimeError> {
        self.handler.start(&mut self.ctx).await?;
        let resume_id = if self.resume_from.is_some() || self.restart_needed {
            self.native_id.clone()
        } else {
            None
        };
        if let Some(native_id) = resume_id {
            self.handler.resume(&mut self.ctx, &native_id).await?;
        }
        Ok(())
    }

    pub(crate) async fn interrupt(&mut self) {
        if let Some(native_id) = self.handler.native_session_id() {
            self.native_id = Some(native_id);
        }
        if let Err(error) = self.handler.stop(&mut self.ctx).await {
            tracing::warn!(error = %error, "harness: handler stop failed");
        }
        self.restart_needed = true;
    }

    pub(crate) async fn ensure_ready(&mut self) -> Result<(), SessionRuntimeError> {
        if self.closed {
            return Err(SessionRuntimeError::Harness(HarnessError::SessionClosed));
        }
        if self.started {
            if self.restart_needed {
                self.launch().await?;
            }
        } else {
            self.start().await?;
        }
        self.restart_needed = false;
        Ok(())
    }

    async fn close_endpoint(&mut self) {
        self.ctx.endpoint = None;
        let Some(mut running) = self.endpoint.take() else {
            return;
        };
        if let Err(error) = running.stop().await {
            tracing::warn!(error = %error, "harness: endpoint shutdown failed");
        }
    }

    pub async fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        if self.started {
            if let Some(native_id) = self.handler.native_session_id() {
                self.native_id = Some(native_id);
            }
            if let Err(error) = self.handler.stop(&mut self.ctx).await {
                tracing::warn!(error = %error, "harness: handler stop failed");
            }
        }
        self.close_endpoint().await;
    }

    pub(crate) fn begin_turn(&self) -> Result<TurnPermit, SessionRuntimeError> {
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err(SessionRuntimeError::TurnRunning);
        }
        Ok(TurnPermit {
            busy: Arc::clone(&self.busy),
        })
    }

    // replacing this body with () still drops the permit, whose own Drop clears busy, so no test can tell the two apart
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn end_turn(&self, permit: TurnPermit) {
        self.busy.store(false, Ordering::Release);
        drop(permit);
    }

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
}
