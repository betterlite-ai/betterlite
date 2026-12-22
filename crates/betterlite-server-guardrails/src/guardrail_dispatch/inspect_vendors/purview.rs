use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use betterlite_auth::request_quota_view::RequestQuotaViewExt as _;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::local_ttl_cache;
use betterlite_context::local_ttl_cache::dual::{Diagnostics, DualLocalCache};
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_base::{GuardrailBase, failure::GuardrailFailure};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::guardrail_records::record::GuardrailSpanSink;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::inspect_vendor_error::InspectVendorError;
use betterlite_guardrails::hook_initializers::purview::PurviewArgs;
use betterlite_guardrails::microsoft_purview::purview_dlp_hooks::context::HookContext;
use betterlite_guardrails::microsoft_purview::purview_dlp_hooks::error::PurviewHookError;
use betterlite_guardrails::microsoft_purview::purview_dlp_hooks::purview_async_logging_hook;
use betterlite_guardrails::microsoft_purview::purview_dlp_hooks::purview_post_success_hook::async_post_call_success_hook;
use betterlite_guardrails::microsoft_purview::purview_dlp_hooks::purview_pre_call_hook::async_pre_call_hook;
use betterlite_guardrails::microsoft_purview::purview_dlp_hooks::purview_streaming_hook;
use betterlite_guardrails::purview_dlp_evaluation::MicrosoftPurviewDLPGuardrail;
use betterlite_guardrails::purview_dlp_evaluation::PurviewDlpGuardrailParams;
use betterlite_guardrails::purview_dlp_evaluation::user_id_blocking::resolve_user_id_for_blocking;
use betterlite_guardrails::purview_graph_client::user_id_resolution::KeyIdentity;
use betterlite_guardrails::straiker::delivery::envelope;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_redact::secret::Redactor;

use super::super::stream::VendorStream;
use super::super::vendor_hook::{HookFuture, VendorHook};
use super::super::{live::LiveGuardrail, ports::ClassPorts};
use super::fields::text_value;
use super::hooks::{
    POST, PRE, STREAM, hook_identity, hook_post_success, hook_pre_call, hook_streaming_iterator,
};
use super::stream_buffer::{drain, forward};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock as _;
struct PurviewHook {
    guard: Arc<MicrosoftPurviewDLPGuardrail>,
    base: GuardrailBase,
    cache: Arc<DualLocalCache>,
    redactor: Arc<Redactor>,
    sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
}
impl VendorHook for PurviewHook {
    hook_identity!("MicrosoftPurviewDLPGuardrail", PRE | POST | STREAM);
    hook_pre_call!(this, key, data, call_type, {
        let identity = identity_of(Some(key));
        let mut context = HookContext {
            identity,
            cache: Arc::clone(&this.cache),
            redactor: Arc::clone(&this.redactor),
            record_base: &this.base,
            invocation: None,
            sink: this.sink.as_ref(),
            log_target: None,
        };
        let call = parse_call_type(call_type);
        let hook = async_pre_call_hook;
        hook(this.guard.as_ref(), data, call, &mut context)
            .await
            .map_err(hook_failure)
    });
    hook_post_success!(this, key, data, response, {
        let identity = identity_of(key);
        let mut context = HookContext {
            identity,
            cache: Arc::clone(&this.cache),
            redactor: Arc::clone(&this.redactor),
            record_base: &this.base,
            invocation: None,
            sink: this.sink.as_ref(),
            log_target: None,
        };
        let hook = async_post_call_success_hook;
        let future = hook(this.guard.as_ref(), data, response.clone(), &mut context);
        let returned = future.await.map_err(hook_failure)?;
        *response = returned;
        Ok(Some(response.clone()))
    });
    hook_streaming_iterator!(this, stream, {
        let mut input = stream;
        let identity = KeyIdentity {
            user_id: input.key.get("user_id").and_then(text_value),
            end_user_id: input.key.get("end_user_id").and_then(text_value),
        };
        let mut context = HookContext {
            identity,
            cache: Arc::clone(&this.cache),
            redactor: Arc::clone(&this.redactor),
            record_base: &this.base,
            invocation: None,
            sink: this.sink.as_ref(),
            log_target: None,
        };
        let request = envelope::json_object(&*input.data)
            .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
        resolve_user_id_for_blocking(&this.guard.base, &request, &context.identity)
            .map_err(|error| hook_failure(PurviewHookError::from(error)))?;
        let items = drain(&mut input.input).await;
        let chunks = items
            .into_iter()
            .map(|item| match item {
                StreamItem::Json(value) => value,
                StreamItem::Bytes(bytes) => GuardrailValue::Text(decode_replacing_invalid(&bytes)),
            })
            .collect();
        // ast-grep-ignore: no-long-names
        let hook = purview_streaming_hook::async_post_call_streaming_iterator_hook;
        let future = hook(this.guard.as_ref(), chunks, &mut *input.data, &mut context);
        let returned = future.await.map_err(hook_failure)?;
        let forwarded = returned.into_iter().map(StreamItem::Json).collect();
        forward(&input.output, forwarded).await;
        Ok(None)
    });
    fn logging_hook<'call>(
        &'call self,
        kwargs: &'call mut Object,
        result: &'call mut GuardrailValue,
        call_type: &'call str,
    ) -> HookFuture<'call, ()> {
        Box::pin(async move {
            let engine = purview_async_logging_hook::AuditEngine {
                guardrail: Arc::clone(&self.guard),
                record_base: self.base.clone(),
                cache: Arc::clone(&self.cache),
                sink: Arc::clone(&self.sink),
            };
            let hook = purview_async_logging_hook::async_logging_hook;
            hook(&engine, kwargs, result, parse_call_type(call_type)).await;
            Ok(())
        })
    }
}
pub(crate) fn build(
    ports: &ClassPorts,
    args: &PurviewArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let guard = MicrosoftPurviewDLPGuardrail::new(
        PurviewDlpGuardrailParams {
            guardrail_name: args.guardrail_name.clone(),
            tenant_id: args.tenant_id.clone(),
            client_id: args.client_id.clone(),
            client_secret: args.client_secret.clone(),
            purview_app_name: Some(args.purview_app_name.clone()),
            user_id_field: Some(args.user_id_field.clone()),
            timeout: args.timeout.map(timeout_duration).transpose()?,
        },
        ports.client.client.clone(),
    );
    Ok(assemble(guard, ports, base))
}
pub(super) fn timeout_duration(seconds: f64) -> Result<Duration, InspectVendorError> {
    Duration::try_from_secs_f64(seconds)
        .map_err(|source| InspectVendorError::Timeout("timeout", source))
}
pub(super) fn assemble(
    guard: MicrosoftPurviewDLPGuardrail,
    ports: &ClassPorts,
    base: &GuardrailBase,
) -> LiveGuardrail {
    let redactor = Arc::clone(&ports.stream_parts.redactor);
    let clock = Arc::clone(&ports.clock);
    let now: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(move || {
        clock
            .now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    });
    let cache = Arc::new(DualLocalCache::new(
        None,
        None,
        &local_ttl_cache::Settings::default(),
        now,
        Diagnostics {
            redactor: Arc::clone(&redactor),
            emit: Arc::new(|_event| {}),
        },
    ));
    LiveGuardrail::Vendor(Box::new(PurviewHook {
        guard: Arc::new(guard),
        base: base.clone(),
        cache,
        redactor,
        sink: Arc::clone(&ports.sink),
    }))
}
pub(super) fn identity_of(key: Option<&UserAPIKeyAuth>) -> KeyIdentity<'_> {
    let Some(credential) = key else {
        return KeyIdentity::default();
    };
    let view = credential.request_quota_view();
    KeyIdentity {
        user_id: view.user_id,
        end_user_id: view.end_user_id,
    }
}
pub(super) fn parse_call_type(name: &str) -> Option<CallType> {
    serde_json::to_string(name)
        .ok()
        .and_then(|encoded| serde_json::from_str::<CallType>(&encoded).ok())
}
pub(super) fn hook_failure(error: PurviewHookError) -> GuardrailFailure {
    match error {
        PurviewHookError::Http(http) => GuardrailFailure::HttpObject {
            status: http.status,
            detail: http.detail.clone(),
        },
        other @ PurviewHookError::Record { .. } => GuardrailFailure::Other(other.to_string()),
    }
}
