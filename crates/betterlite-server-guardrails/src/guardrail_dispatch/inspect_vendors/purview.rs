use super::common::{
    BTreeMap, ClassBuildError, ClassPorts, GuardrailBase, GuardrailFailure, GuardrailValue,
    HookFuture, InspectVendorError, LiveGuardrail, POST, PRE, PreCallOutcome, STREAM, StreamItem,
    UserAPIKeyAuth, VendorHook, VendorStream, drain, forward, has_bytes, hook_identity,
    hook_logging, hook_post_success, hook_pre_call, hook_streaming_iterator, text_value,
};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock as _;
use betterlite_auth::request_quota_view::RequestQuotaViewExt as _;
use betterlite_config::sections::local_ttl_cache;
use betterlite_context::local_ttl_cache::dual::{Diagnostics, DualLocalCache};
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_records::record::GuardrailSpanSink;
use betterlite_guardrails::hook_initializers::purview::PurviewArgs;
use betterlite_guardrails::microsoft_purview::purview_dlp_hooks as dlp;
use betterlite_guardrails::microsoft_purview::purview_dlp_hooks::error::PurviewHookError;
use betterlite_guardrails::purview_dlp_evaluation::MicrosoftPurviewDLPGuardrail;
use betterlite_guardrails::purview_dlp_evaluation::PurviewDlpGuardrailParams;
use betterlite_guardrails::purview_graph_client::user_id_resolution::KeyIdentity;
use betterlite_redact::secret::Redactor;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
struct PurviewHook {
    guard: Arc<MicrosoftPurviewDLPGuardrail>,
    base: GuardrailBase,
    cache: Arc<DualLocalCache>,
    redactor: Arc<Redactor>,
    sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
}
impl PurviewHook {
    fn context<'hook>(
        &'hook self,
        identity: KeyIdentity<'hook>,
    ) -> dlp::context::HookContext<'hook> {
        dlp::context::HookContext {
            identity,
            cache: Arc::clone(&self.cache),
            redactor: Arc::clone(&self.redactor),
            record_base: &self.base,
            invocation: None,
            sink: self.sink.as_ref(),
            log_target: None,
        }
    }
}
impl VendorHook for PurviewHook {
    hook_identity!("MicrosoftPurviewDLPGuardrail", PRE | POST | STREAM);
    hook_pre_call!(this, key, data, call_type, {
        let mut context = this.context(identity_of(Some(key)));
        let call = parse_call_type(call_type);
        let hook = dlp::purview_pre_call_hook::async_pre_call_hook;
        hook(this.guard.as_ref(), data, call, &mut context)
            .await
            .map_err(hook_failure)
    });
    hook_post_success!(this, key, data, response, {
        let mut context = this.context(identity_of(key));
        let hook = dlp::purview_post_success_hook::async_post_call_success_hook;
        let future = hook(this.guard.as_ref(), data, response.clone(), &mut context);
        let returned = future.await.map_err(hook_failure)?;
        *response = returned;
        Ok(Some(response.clone()))
    });
    hook_streaming_iterator!(this, stream, {
        let mut input = stream;
        let key = input.key;
        let mut context = this.context(stream_identity(key));
        let items = drain(&mut input.input).await;
        if has_bytes(&items) {
            forward(&input.output, items).await;
            return Ok(None);
        }
        let chunks = items
            .into_iter()
            .filter_map(|item| match item {
                StreamItem::Json(value) => Some(value),
                StreamItem::Bytes(_) => None,
            })
            .collect();
        // ast-grep-ignore: no-long-names
        let hook = dlp::purview_streaming_hook::async_post_call_streaming_iterator_hook;
        let future = hook(this.guard.as_ref(), chunks, &mut *input.data, &mut context);
        let returned = future.await.map_err(hook_failure)?;
        let forwarded = returned.into_iter().map(StreamItem::Json).collect();
        forward(&input.output, forwarded).await;
        Ok(None)
    });
    hook_logging!(this, kwargs, result, call_type, {
        let engine = dlp::purview_async_logging_hook::AuditEngine {
            guardrail: Arc::clone(&this.guard),
            record_base: this.base.clone(),
            cache: Arc::clone(&this.cache),
            sink: Arc::clone(&this.sink),
        };
        let hook = dlp::purview_async_logging_hook::async_logging_hook;
        hook(&engine, kwargs, result, parse_call_type(call_type)).await;
        Ok(())
    });
}
pub(crate) fn build(
    ports: &ClassPorts,
    args: &PurviewArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let timeout = args.timeout.map(timeout_duration).transpose()?;
    let guard = MicrosoftPurviewDLPGuardrail::new(
        PurviewDlpGuardrailParams {
            guardrail_name: args.guardrail_name.clone(),
            tenant_id: args.tenant_id.clone(),
            client_id: args.client_id.clone(),
            client_secret: args.client_secret.clone(),
            purview_app_name: Some(args.purview_app_name.clone()),
            user_id_field: Some(args.user_id_field.clone()),
            timeout,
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
    let cache = cache_for(ports, &redactor);
    LiveGuardrail::Vendor(Box::new(PurviewHook {
        guard: Arc::new(guard),
        base: base.clone(),
        cache,
        redactor,
        sink: Arc::clone(&ports.sink),
    }))
}
pub(super) fn cache_for(ports: &ClassPorts, redactor: &Arc<Redactor>) -> Arc<DualLocalCache> {
    let clock = Arc::clone(&ports.clock);
    let now: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(move || {
        clock
            .now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    });
    Arc::new(DualLocalCache::new(
        None,
        None,
        &local_ttl_cache::Settings::default(),
        now,
        Diagnostics {
            redactor: Arc::clone(redactor),
            emit: Arc::new(|_event| {}),
        },
    ))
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
pub(super) fn stream_identity(key: &BTreeMap<String, GuardrailValue>) -> KeyIdentity<'_> {
    KeyIdentity {
        user_id: key.get("user_id").and_then(text_value),
        end_user_id: key.get("end_user_id").and_then(text_value),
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
