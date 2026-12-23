use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::guardrail_records::invocation::{
    GuardrailHookName, GuardrailInvocation,
};
use betterlite_guardrails::guardrail_records::record::GuardrailSpanSink;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::detect_vendor_error::DetectVendorError;
use betterlite_guardrails::repello_lifecycle::config::RepelloAIParams;
use betterlite_guardrails::repello_lifecycle::hooks::{
    HookContext, HookTarget, scan_hook, streaming_iterator_hook,
};
use betterlite_guardrails::repello_lifecycle::{RepelloAILifecycle, initialize_guardrail};
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{base_builder, policy_builder};
use tokio::sync::mpsc;

use super::super::collected::Collected;
use super::super::stream::VendorStream;
use super::super::vendor_hook::{HookFuture, SharedEnvironment, VendorHook};
use super::super::{live::LiveGuardrail, ports::ClassPorts};
use super::{
    POST, PRE, STREAM, STREAM_CAPACITY, hook_identity, hook_post_success, hook_pre_call,
    hook_streaming_iterator, stream_value,
};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;

type BuildResult = Result<LiveGuardrail, ClassBuildError>;

struct RepelloHook {
    guard: Arc<RepelloAILifecycle>,
    sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
    clock: Arc<dyn InvocationClock>,
}

impl VendorHook for RepelloHook {
    hook_identity!("RepelloAIGuardrail", PRE | POST | STREAM);
    hook_pre_call!(this, _key, data, _call_type, {
        let mut invocation =
            begin_invocation(GuardrailHookName::PreCall, data, this.clock.as_ref())?;
        let suppressed = BTreeSet::new();
        let mut context = HookContext {
            suppressed: &suppressed,
            invocation: &mut invocation,
            sink: this.sink.as_ref(),
            log_target: None,
        };
        scan_hook(&this.guard, data, HookTarget::Prompt, &mut context).await?;
        Ok(())
    });
    hook_post_success!(this, _key, data, response, {
        let GuardrailValue::Object(fields) = &*response else {
            return Ok(None);
        };
        let mut invocation = begin_invocation(
            GuardrailHookName::PostCallSuccess,
            data,
            this.clock.as_ref(),
        )?;
        let suppressed = BTreeSet::new();
        let mut context = HookContext {
            suppressed: &suppressed,
            invocation: &mut invocation,
            sink: this.sink.as_ref(),
            log_target: None,
        };
        scan_hook(
            &this.guard,
            data,
            HookTarget::Response(fields),
            &mut context,
        )
        .await?;
        Ok(None)
    });
    hook_streaming_iterator!(this, stream, {
        let VendorStream {
            key: _key,
            data,
            mut input,
            output,
        } = stream;
        let (chunk_tx, chunk_rx) = mpsc::channel::<GuardrailValue>(STREAM_CAPACITY);
        let (scanned_tx, mut scanned_rx) = mpsc::channel::<GuardrailValue>(STREAM_CAPACITY);
        let hook_kind = GuardrailHookName::StreamingIterator;
        let mut invocation = begin_invocation(hook_kind, data, this.clock.as_ref())?;
        let suppressed = BTreeSet::new();
        let mut context = HookContext {
            suppressed: &suppressed,
            invocation: &mut invocation,
            sink: this.sink.as_ref(),
            log_target: None,
        };
        let forward = async move {
            while let Some(item) = input.recv().await {
                if chunk_tx.send(stream_value(item)).await.is_err() {
                    break;
                }
            }
        };
        let scan = streaming_iterator_hook(&this.guard, data, &mut context, chunk_rx, scanned_tx);
        let relay = async move {
            while let Some(value) = scanned_rx.recv().await {
                if output.send(StreamItem::Json(value)).await.is_err() {
                    break;
                }
            }
        };
        let ((), outcome, ()) = tokio::join!(forward, scan, relay);
        outcome?;
        Ok(None)
    });
}
pub(crate) fn build(ports: &ClassPorts, args: &LitellmParams, base: &GuardrailBase) -> BuildResult {
    let name = base.settings.guardrail_name.as_deref().unwrap_or_default();
    let params = RepelloAIParams::from_litellm(args, name, ports.strict_modes)
        .map_err(DetectVendorError::from)?;
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let client_builder = policy_builder(
        base_builder(),
        &ports.client.policy,
        TransportLimits::DEFAULT,
    );
    let mut collected = Collected::<RepelloAILifecycle>(None);
    initialize_guardrail(&params, &environment, client_builder, &mut collected)
        .map_err(DetectVendorError::from)?;
    let Some(guard) = collected.0 else {
        return Err(ClassBuildError::from(DetectVendorError::Unsupported {
            vendor: "repelloai",
            reason: "initialize_guardrail did not register a guardrail".to_owned(),
        }));
    };
    Ok(LiveGuardrail::Vendor(Box::new(RepelloHook {
        guard,
        sink: Arc::clone(&ports.sink),
        clock: Arc::clone(&ports.clock),
    })))
}
fn begin_invocation(
    hook: GuardrailHookName,
    data: &Object,
    clock: &dyn InvocationClock,
) -> Result<GuardrailInvocation, GuardrailFailure> {
    GuardrailInvocation::begin(hook, data, None, clock.now())
        .map_err(|error| GuardrailFailure::Other(error.to_string()))
}
