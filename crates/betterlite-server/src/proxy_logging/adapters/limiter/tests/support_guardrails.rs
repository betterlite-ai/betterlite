#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink,
};
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::guardrails::hook_execution::execute::{
    BalanceError, GuardrailBalancer, GuardrailBases, HookAnswer, HookExecution, UnifiedCall,
    UnifiedHooks,
};
use crate::guardrails::pipeline_execution::PipelineCall;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::pipelines::PreCallPipelines;
use crate::guardrails::pre_call_hook::walk::ports::AlertHooks;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use crate::proxy_logging::adapters::BuiltinProxyHook;
use crate::proxy_logging::adapters::builtin::BuiltinHooks;
use crate::proxy_logging::adapters::limiter::error::proxy_error;
use crate::proxy_logging::startup::PROXY_HOOKS;

struct NoPipelines;

#[async_trait]
impl PreCallPipelines for NoPipelines {
    async fn execute(&self, _call: PipelineCall<'_>) -> Result<Option<JsonValue>, ProxyHookError> {
        Ok(None)
    }
}

struct NoUnified;

#[async_trait]
impl UnifiedHooks for NoUnified {
    async fn run(&self, _call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        Ok(HookAnswer::PreCall(PreCallReturn::Unchanged))
    }
}

struct NoBalancer;

impl GuardrailBalancer for NoBalancer {
    fn should_use_load_balancing(&self, _guardrail_name: &str) -> bool {
        false
    }

    fn available_guardrail(
        &self,
        guardrail_name: &str,
    ) -> Result<Arc<dyn ProxyCallback>, BalanceError> {
        Err(BalanceError::NoCallback {
            guardrail_name: String::from(guardrail_name),
        })
    }
}

struct NoBases;

impl GuardrailBases for NoBases {
    fn base(&self, _callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        None
    }
}

struct NoSink;

impl GuardrailSpanSink for NoSink {
    fn emit(&self, _record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        Ok(())
    }
}

struct FixedClock;

impl InvocationClock for FixedClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

struct NoAlerts;

impl AlertHooks for NoAlerts {
    fn start_hanging_request_check(&self, _data: Option<JsonMap>) {}
}

pub(super) fn guardrail_pre_call() -> Arc<PreCallHook> {
    let unified: Arc<dyn UnifiedHooks> = Arc::new(NoUnified);
    let balancer: Arc<dyn GuardrailBalancer> = Arc::new(NoBalancer);
    let bases: Arc<dyn GuardrailBases> = Arc::new(NoBases);
    let sink: Arc<dyn GuardrailSpanSink + Send + Sync> = Arc::new(NoSink);
    let clock: Arc<dyn InvocationClock> = Arc::new(FixedClock);
    let execution = Arc::new(HookExecution {
        unified,
        balancer,
        bases,
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink,
        clock,
    });
    let pipelines: Arc<dyn PreCallPipelines> = Arc::new(NoPipelines);
    let alerts: Arc<dyn AlertHooks> = Arc::new(NoAlerts);
    let cache: Arc<CallbackCache> = Arc::new(CallbackCache::default());
    Arc::new(PreCallHook::new(pipelines, execution, alerts, None, cache))
}

struct NamedCallback {
    name: String,
}

#[async_trait]
impl ProxyCallback for NamedCallback {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &str {
        &self.name
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }
}

pub(super) struct RejectingGuardrail;

#[async_trait]
impl ProxyCallback for RejectingGuardrail {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &'static str {
        "RejectingGuardrail"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        Some(self)
    }

    async fn pre_call(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        _data: &mut JsonMap,
        _call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        Err(proxy_error(
            400,
            String::from("guardrail rejected the request"),
            BTreeMap::new(),
        ))
    }
}

impl GuardrailCallback for RejectingGuardrail {
    fn guardrail_name(&self) -> Option<&str> {
        Some("rejecting-guardrail")
    }

    fn run_in_parallel(&self) -> bool {
        false
    }

    fn scan_raw_request(&self) -> bool {
        false
    }

    fn use_native_during_call_hook(&self) -> bool {
        false
    }

    fn event_hook_is_set(&self) -> bool {
        false
    }

    fn moderation_check(&self) -> Option<&str> {
        None
    }

    fn should_run_guardrail(
        &self,
        _data: &JsonMap,
        _event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        Ok(true)
    }

    fn mark_pre_call_hook_ran(&self, _data: &mut JsonMap) {}
}

pub(super) fn rejecting_guardrail() -> Arc<dyn ProxyCallback> {
    Arc::new(RejectingGuardrail)
}

pub(super) fn stub_builtins() -> BuiltinHooks {
    let entries: BTreeMap<String, BuiltinProxyHook> = PROXY_HOOKS
        .iter()
        .map(|(name, _requires_database)| {
            let label = *name;
            let hook: BuiltinProxyHook = Arc::new(
                move |_cache: &Arc<DualCache<LocalMemoryOps>>| -> Arc<dyn ProxyCallback> {
                    Arc::new(NamedCallback {
                        name: String::from(label),
                    })
                },
            );
            (String::from(*name), hook)
        })
        .collect();
    BuiltinHooks {
        entries,
        loggers: Vec::new(),
        skills: None,
        routing: None,
    }
}
