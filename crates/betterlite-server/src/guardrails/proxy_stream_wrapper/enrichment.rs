use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_core::guardrails::streaming_rewrite::shapes::StreamItem;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::unified_dispatch::emit::{HttpErrorDetail, StreamHttpError};
use futures_util::StreamExt as _;

use crate::guardrail_message_scope::exception::{
    FastapiInstall, GuardrailCallback, HttpException, RaisedError, add_guardrail_context,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::proxy_stream_wrapper::env::{
    HookStream, ItemStream, SharedRequestData, StreamingCallback,
};
use crate::guardrails::proxy_stream_wrapper::error::{StreamWrapError, StreamWrapFailure};
use crate::guardrails::unified_stream::StreamOutput;

// _UpstreamStreamBoundary: the first failure the wrapped stream itself yields, so a provider error is never blamed
#[derive(Clone, Default)]
pub struct UpstreamBoundary {
    first_failure: Arc<Mutex<Option<Arc<()>>>>,
}

impl UpstreamBoundary {
    pub fn wrap<'source>(&self, source: ItemStream<'source>) -> ItemStream<'source> {
        let first_failure = Arc::clone(&self.first_failure);
        Box::pin(async_stream::stream! {
            let mut source = source;
            while let Some(item) = source.next().await {
                if let Err(error) = &item {
                    let mut slot = first_failure.lock().unwrap_or_else(PoisonError::into_inner);
                    if slot.is_none() {
                        *slot = Some(Arc::clone(error.identity()));
                    }
                }
                yield item;
            }
        })
    }

    // Python's `e is upstream.failure`: the same error object, not an equal one
    #[must_use]
    pub fn is_upstream(&self, error: &StreamWrapError) -> bool {
        let slot = self
            .first_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        slot.as_ref()
            .is_some_and(|first| Arc::ptr_eq(first, error.identity()))
    }
}

// _wrap_streaming_iterator_with_enrichment: a guardrail's own error gains its context, the provider's passes as it is
pub fn enrich_stream<'stream>(
    callback: &'stream dyn StreamingCallback,
    hooked: HookStream<'stream>,
    boundary: &'stream UpstreamBoundary,
    shared: SharedRequestData,
) -> ItemStream<'stream> {
    Box::pin(async_stream::stream! {
        let mut hooked = hooked;
        while let Some(result) = hooked.next().await {
            match result {
                Ok(StreamOutput::Item(item)) => yield Ok(item),
                Ok(StreamOutput::BlockChunks(frames)) => {
                    for frame in frames {
                        yield Ok(StreamItem::Bytes(frame));
                    }
                }
                Err(error) => {
                    let mut error = StreamWrapError::from(error);
                    let context = callback.error_context();
                    if !boundary.is_upstream(&error) {
                        enrich(&mut error, &context);
                        record_raising_guardrail(&shared, &error, &context);
                    }
                    yield Err(error);
                }
            }
        }
    })
}

// B3663's enrich_http_exception_with_guardrail_context: only an HTTP error over an object detail gains the two fields
fn enrich(error: &mut StreamWrapError, context: &GuardrailCallback) {
    match error.failure_mut() {
        StreamWrapFailure::Proxy(proxy) => enrich_proxy(proxy, context),
        StreamWrapFailure::Guardrail(failure) => enrich_guardrail(failure, context),
        StreamWrapFailure::Http(http) => enrich_http(http, context),
        StreamWrapFailure::Upstream(_)
        | StreamWrapFailure::InvalidFlag(_)
        | StreamWrapFailure::Gate { .. }
        | StreamWrapFailure::Pipeline(_) => {}
    }
}

fn enrich_proxy(error: &mut ProxyHookError, context: &GuardrailCallback) {
    if let ProxyHookError::Http { status, detail } = error {
        let Ok(parsed) = serde_json::from_str::<OpaqueParams>(detail.as_str()) else {
            return;
        };
        let mut raised = RaisedError::Http(HttpException {
            status_code: *status,
            detail: GuardrailValue::Object(parsed.0),
        });
        add_guardrail_context(&mut raised, context, FastapiInstall::Installed);
        let RaisedError::Http(enriched) = raised else {
            return;
        };
        if let Ok(text) = serde_json::to_string(&enriched.detail) {
            *detail = text;
        }
    }
}

fn enrich_guardrail(error: &mut GuardrailFailure, context: &GuardrailCallback) {
    if let GuardrailFailure::HttpObject { status, detail } = error {
        let mut raised = RaisedError::Http(HttpException {
            status_code: *status,
            detail: GuardrailValue::Object(
                detail
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            ),
        });
        add_guardrail_context(&mut raised, context, FastapiInstall::Installed);
        let RaisedError::Http(enriched) = raised else {
            return;
        };
        let GuardrailValue::Object(enriched_detail) = enriched.detail else {
            return;
        };
        *detail = enriched_detail.into_iter().collect();
    }
}

fn enrich_http(error: &mut StreamHttpError, context: &GuardrailCallback) {
    let StreamHttpError {
        status_code,
        detail: HttpErrorDetail::Object(detail),
    } = error
    else {
        return;
    };
    let mut raised = RaisedError::Http(HttpException {
        status_code: *status_code,
        detail: GuardrailValue::Object(detail.clone()),
    });
    add_guardrail_context(&mut raised, context, FastapiInstall::Installed);
    let RaisedError::Http(enriched) = raised else {
        return;
    };
    let GuardrailValue::Object(enriched_detail) = enriched.detail else {
        return;
    };
    *detail = enriched_detail;
}

// LiteLLM's _record_raising_guardrail; a reroute is not a raise
fn record_raising_guardrail(
    shared: &SharedRequestData,
    error: &StreamWrapError,
    context: &GuardrailCallback,
) {
    if matches!(
        error.failure(),
        StreamWrapFailure::Guardrail(GuardrailFailure::SensitiveDataRoute(_))
    ) {
        return;
    }
    let Some(name) = context.guardrail_name.as_deref() else {
        return;
    };
    shared.record_applied_guardrail(name);
}
