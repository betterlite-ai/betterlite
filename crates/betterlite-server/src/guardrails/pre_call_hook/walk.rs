pub mod ports;

mod callbacks;

use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::routes::CallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::pipeline::PipelineMode;

use self::callbacks::{parallel_guardrails, raw_request_snapshot, report_callback, run_callback};
use self::ports::PreCallMode;
use super::PreCallHook;
use super::metadata::process_guardrail_metadata;
use super::prompt::{PROMPT_ID, process_prompt_template};
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::{ProxyHookError, SensitiveRouteError};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::hook_execution::execute::CallContext;
use crate::guardrails::hook_execution::pre_call_runners::run_parallel;
use crate::guardrails::hook_execution::sensitive_route::handle_sensitive_data_route;
use crate::guardrails::pipeline_execution::PipelineCall;
use crate::guardrails::pipeline_slots::slots::pipeline_managed_names;
use crate::passthrough::EndpointType;

pub struct PreCallWalk<'call> {
    pub hook: &'call PreCallHook,
    pub user_api_key_dict: Option<&'call UserAPIKeyAuth>,
    pub call_type: CallType,
    pub mode: PreCallMode,
    pub endpoint_type: EndpointType,
}

enum CallbackRun {
    Ran,
    Skipped,
    Routed(Box<SensitiveRouteError>),
    Failed(ProxyHookError),
}

impl PreCallWalk<'_> {
    // LiteLLM's ProxyLogging.pre_call_hook body: prompt, pipelines, the callback walk, parallel guardrails, metadata
    pub async fn walk(
        &self,
        callbacks: &[Arc<dyn ProxyCallback>],
        data: &mut JsonMap,
        logging: Option<&mut LoggingState>,
    ) -> Result<(), ProxyHookError> {
        let capabilities = self.hook.cache.capabilities(callbacks);
        self.apply_prompt(data, logging).await?;
        let raw_snapshot = raw_request_snapshot(&capabilities.resolved_callbacks, data);
        self.run_pipelines(data, callbacks, raw_snapshot.as_ref())
            .await?;
        let managed = self.managed_guardrails(data);
        if self.returns_early(&capabilities) {
            process_guardrail_metadata(self.hook.hooks.as_ref(), data);
            return Ok(());
        }
        let parallel = parallel_guardrails(&capabilities.resolved_callbacks, &managed, self.mode);
        let deferred = self
            .run_callbacks(
                &capabilities.resolved_callbacks,
                data,
                raw_snapshot.as_ref(),
                &managed,
            )
            .await?;
        self.apply_deferred(deferred, data).await;
        self.run_parallel_guardrails(&parallel, data, raw_snapshot.as_ref())
            .await?;
        process_guardrail_metadata(self.hook.hooks.as_ref(), data);
        Ok(())
    }

    // the first SensitiveDataRoute is kept and the remaining callbacks still run, so a later block wins
    async fn run_callbacks(
        &self,
        callbacks: &[Arc<dyn ProxyCallback>],
        data: &mut JsonMap,
        raw_snapshot: Option<&JsonMap>,
        managed: &BTreeSet<String>,
    ) -> Result<Option<Box<SensitiveRouteError>>, ProxyHookError> {
        let mut deferred = None;
        for callback in callbacks {
            let started = self.hook.hooks.clock.now();
            match run_callback(self, callback, data, raw_snapshot, managed).await {
                CallbackRun::Skipped => {}
                CallbackRun::Ran => report_callback(self, callback.as_ref(), started).await,
                CallbackRun::Routed(route) => {
                    if deferred.is_none() {
                        deferred = Some(route);
                    }
                    report_callback(self, callback.as_ref(), started).await;
                }
                CallbackRun::Failed(error) => return Err(error),
            }
        }
        Ok(deferred)
    }

    async fn apply_deferred(&self, deferred: Option<Box<SensitiveRouteError>>, data: &mut JsonMap) {
        let Some(route) = deferred else {
            return;
        };
        handle_sensitive_data_route(
            self.hook.hooks.as_ref(),
            &route,
            data,
            self.user_api_key_dict,
        )
        .await;
    }

    async fn run_parallel_guardrails(
        &self,
        parallel: &[Arc<dyn ProxyCallback>],
        data: &mut JsonMap,
        raw_snapshot: Option<&JsonMap>,
    ) -> Result<(), ProxyHookError> {
        if parallel.is_empty() {
            return Ok(());
        }
        let context = self.context();
        run_parallel(
            self.hook.hooks.as_ref(),
            parallel,
            data,
            raw_snapshot,
            context,
        )
        .await
    }

    async fn apply_prompt(
        &self,
        data: &mut JsonMap,
        logging: Option<&mut LoggingState>,
    ) -> Result<(), ProxyHookError> {
        let Some(logging) = logging else {
            return Ok(());
        };
        if matches!(self.mode, PreCallMode::GuardrailsOnly)
            || !matches!(
                self.call_type,
                CallType::Completion | CallType::Acompletion | CallType::Aresponses
            )
            || !data.get(PROMPT_ID).is_some_and(|value| !value.is_null())
        {
            return Ok(());
        }
        let Some(templates) = self.hook.prompt_templates() else {
            return Ok(());
        };
        process_prompt_template(data, logging, self.call_type, templates.as_ref()).await
    }

    async fn run_pipelines(
        &self,
        data: &mut JsonMap,
        callbacks: &[Arc<dyn ProxyCallback>],
        raw_snapshot: Option<&JsonMap>,
    ) -> Result<(), ProxyHookError> {
        if matches!(self.mode, PreCallMode::SkipGuardrails) {
            return Ok(());
        }
        let Some(key) = self.user_api_key_dict else {
            return Ok(());
        };
        // a pre-call pipeline answers no response, so only the data it changed matters here
        let _response = self
            .hook
            .pipelines
            .execute(PipelineCall {
                data,
                key,
                call_type: self.call_type,
                event_hook: PipelineMode::PreCall,
                raw_snapshot,
                response: None,
                callbacks,
            })
            .await?;
        Ok(())
    }

    fn managed_guardrails(&self, data: &JsonMap) -> BTreeSet<String> {
        if matches!(self.mode, PreCallMode::SkipGuardrails) {
            return BTreeSet::new();
        }
        pipeline_managed_names(data, PipelineMode::PreCall)
    }

    fn returns_early(&self, capabilities: &CallbackCapabilities) -> bool {
        (matches!(self.mode, PreCallMode::SkipGuardrails) || !capabilities.guardrails.has_guardrail)
            && !capabilities.request.has_content_enforcer
            && (matches!(self.mode, PreCallMode::GuardrailsOnly)
                || !capabilities.request.has_pre_call_override)
    }

    fn context(&self) -> CallContext<'_> {
        CallContext {
            user_api_key_dict: self.user_api_key_dict,
            call_type: self.call_type,
        }
    }
}
