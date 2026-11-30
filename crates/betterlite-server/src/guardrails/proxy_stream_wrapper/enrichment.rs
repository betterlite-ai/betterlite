use std::collections::BTreeMap;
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
use crate::guardrails::unified_guardrail::recorder::{
    AppliedGuardrailRecorder as _, MetadataGuardrailRecorder,
};
use crate::guardrails::unified_stream::StreamOutput;

// _UpstreamStreamBoundary: the first failure the wrapped stream itself yields, so a provider error is never blamed
#[derive(Clone, Default)]
pub struct UpstreamBoundary {
    first_failure: Arc<Mutex<Option<Arc<()>>>>,
}

impl UpstreamBoundary {
    #[must_use]
    pub fn wrap<'source>(&self, mut source: ItemStream<'source>) -> ItemStream<'source> {
        let first_failure = Arc::clone(&self.first_failure);
        Box::pin(async_stream::stream! {
            while let Some(item) = source.next().await {
                if let Err(error) = &item {
                    let mut slot = first_failure.lock().unwrap_or_else(PoisonError::into_inner);
                    if slot.is_none() {
                        *slot = Some(Arc::clone(&error.identity));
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
            .is_some_and(|first| Arc::ptr_eq(first, &error.identity))
    }
}

// _wrap_streaming_iterator_with_enrichment: a guardrail's own error gains its context, the provider's passes as it is
pub fn enrich_stream<'stream>(
    callback: &'stream dyn StreamingCallback,
    mut hooked: HookStream<'stream>,
    boundary: &'stream UpstreamBoundary,
    shared: SharedRequestData,
) -> ItemStream<'stream> {
    Box::pin(async_stream::stream! {
        while let Some(result) = hooked.next().await {
            match result {
                Ok(StreamOutput::Item(item)) => yield Ok(item),
                Ok(StreamOutput::BlockChunks(frames)) => {
                    for frame in frames {
                        yield Ok(StreamItem::Bytes(frame));
                    }
                }
                Err(error) => {
                    let mut wrapped = StreamWrapError::from(error);
                    let context = callback.error_context();
                    if !boundary.is_upstream(&wrapped) {
                        enrich(&mut wrapped, &context);
                        record_raising_guardrail(&shared, &context);
                    }
                    yield Err(wrapped);
                }
            }
        }
    })
}

// B3663's enrich_http_exception_with_guardrail_context: only an HTTP error over an object detail gains the two fields
fn enrich(error: &mut StreamWrapError, context: &GuardrailCallback) {
    match &mut error.failure {
        StreamWrapFailure::Proxy(ProxyHookError::Http { status, detail }) => {
            let Ok(parsed) = serde_json::from_str::<OpaqueParams>(detail.as_str()) else {
                return;
            };
            let mut fields = parsed.0;
            enrich_fields(*status, &mut fields, context);
            if let Ok(text) = serde_json::to_string(&fields) {
                *detail = text;
            }
        }
        StreamWrapFailure::Guardrail(GuardrailFailure::HttpObject { status, detail }) => {
            let mut fields: BTreeMap<String, GuardrailValue> = detail
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            enrich_fields(*status, &mut fields, context);
            *detail = fields.into_iter().collect();
        }
        StreamWrapFailure::Http(StreamHttpError {
            status_code,
            detail: HttpErrorDetail::Object(detail),
        }) => {
            let mut fields = detail.clone();
            enrich_fields(*status_code, &mut fields, context);
            *detail = fields;
        }
        StreamWrapFailure::Upstream(_)
        | StreamWrapFailure::Proxy(_)
        | StreamWrapFailure::InvalidFlag(_)
        | StreamWrapFailure::Guardrail(_)
        | StreamWrapFailure::Http(_)
        | StreamWrapFailure::Gate { .. }
        | StreamWrapFailure::Pipeline(_) => {}
    }
}

// The callback's two fields are added to an object detail; the error keeps its own fields otherwise
fn enrich_fields(
    status: u16,
    fields: &mut BTreeMap<String, GuardrailValue>,
    context: &GuardrailCallback,
) {
    let raised = raised_with_context(status, GuardrailValue::Object(fields.clone()), context);
    if let RaisedError::Http(HttpException {
        detail: GuardrailValue::Object(enriched),
        ..
    }) = raised
    {
        *fields = enriched;
    }
}

fn raised_with_context(
    status: u16,
    detail: GuardrailValue,
    context: &GuardrailCallback,
) -> RaisedError {
    let mut raised = RaisedError::Http(HttpException {
        status_code: status,
        detail,
    });
    add_guardrail_context(&mut raised, context, FastapiInstall::Installed);
    raised
}

// LiteLLM's _record_raising_guardrail: every error that is not the provider's names the callback
fn record_raising_guardrail(shared: &SharedRequestData, context: &GuardrailCallback) {
    let Some(name) = context.guardrail_name.as_deref() else {
        return;
    };
    let mut data = shared.0.lock().unwrap_or_else(PoisonError::into_inner);
    MetadataGuardrailRecorder.record(&mut data, Some(name));
}
