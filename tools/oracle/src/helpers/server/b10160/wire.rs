use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink,
};
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_guardrails::guardrails::callback_caps::traits::ProxyCallback;
use betterlite_server_guardrails::guardrails::hook_execution::execute::{
    BalanceError, GuardrailBalancer, GuardrailBases, HookAnswer, HookExecution, UnifiedCall,
    UnifiedHooks,
};
use betterlite_server_guardrails::guardrails::unified_guardrail::apply_record::InvocationClock;
use betterlite_server_guardrails::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use serde_json::Value;

// A block without a found callback reaches none of the parts, so each one refuses or answers empty
struct NoUnifiedHooks;

#[async_trait]
impl UnifiedHooks for NoUnifiedHooks {
    async fn run(&self, _call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        Err(ProxyHookError::Other(
            "the pipeline result helper runs no unified hook".to_owned(),
        ))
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
            guardrail_name: guardrail_name.to_owned(),
        })
    }
}

struct NoBases;

impl GuardrailBases for NoBases {
    fn base(&self, _callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        None
    }
}

struct NoSpanSink;

impl GuardrailSpanSink for NoSpanSink {
    fn emit(&self, _record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        Ok(())
    }
}

struct EpochClock;

impl InvocationClock for EpochClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

pub(super) fn hook_execution() -> HookExecution {
    HookExecution {
        unified: Arc::new(NoUnifiedHooks),
        balancer: Arc::new(NoBalancer),
        bases: Arc::new(NoBases),
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink: Arc::new(NoSpanSink),
        clock: Arc::new(EpochClock),
    }
}

// LiteLLM's HttpException.detail as the answer's JSON: a body written as an object text reads as the object
pub(super) fn detail_value(detail: &str) -> Value {
    if let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(detail) {
        return Value::Object(fields);
    }
    Value::String(detail.to_owned())
}
