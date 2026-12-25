use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_guardrails::guardrail_message_scope::exception::GuardrailCallback as ErrorContext;
use futures_util::stream;

use super::{CallbackContract, StreamParts, request_route};
use crate::guardrails::callback_caps::caps::IteratorKind;
use crate::guardrails::callback_caps::errors::GuardrailGateError;
use crate::guardrails::callback_caps::traits::{GuardrailCallback, GuardrailEvent, ProxyCallback};
use crate::guardrails::proxy_stream_wrapper::env::{
    FactFlag, GuardrailFacts, HookStream, ItemStream, IteratorCall, StreamingCallback,
};
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;

// One iterator override as the stream wrapper reads it: the listed callback and the parts its hook runs over
pub(super) struct CallbackStream {
    pub(super) callback: Arc<dyn ProxyCallback>,
    pub(super) parts: Option<StreamParts>,
}

impl CallbackStream {
    // Until startup installs the translations no ApplyGuardrail stream runs, and none skips its guardrail either
    fn unbridged<'stream>(&self) -> HookStream<'stream> {
        let name = self.guardrail_name().unwrap_or("None");
        let failure = GuardrailFailure::Other(format!(
            "guardrail {name} cannot scan a streamed response before the stream parts are installed, so the stream stops"
        ));
        let stopped = StreamHookError::Loop(StreamLoopError::Guardrail { source: failure });
        Box::pin(stream::iter([Err::<
            StreamOutput,
            StreamHookError<StreamWrapError>,
        >(stopped)]))
    }
}

impl StreamingCallback for CallbackStream {
    fn guardrail_name(&self) -> Option<&str> {
        self.callback
            .guardrail()
            .and_then(GuardrailCallback::guardrail_name)
    }

    fn should_run_post_call(
        &self,
        request_data: &RequestData,
    ) -> Result<bool, GuardrailSelectionError> {
        let Some(guardrail) = self.callback.guardrail() else {
            return Ok(true);
        };
        // a map of JSON values always serializes, so this conversion has no failure of its own to report
        let data: JsonMap = convert(request_data)
            .map_err(|_unwritable| GuardrailSelectionError::RequestedNotList)?;
        guardrail
            .should_run_guardrail(&data, GuardrailEvent::PostCall)
            .map_err(|error| match error {
                GuardrailGateError::TagMode => GuardrailSelectionError::TagMode {
                    guardrail_name: guardrail.guardrail_name().map(str::to_owned),
                },
                GuardrailGateError::RequestedNotList => GuardrailSelectionError::RequestedNotList,
            })
    }

    fn facts(&self) -> Option<GuardrailFacts> {
        let guardrail = self.callback.guardrail()?;
        Some(GuardrailFacts {
            uses_apply_guardrail_interface: self.callback.overrides().apply_guardrail,
            use_native_lifecycle_hooks: self.callback.use_native_lifecycle_hooks(),
            mask_response_content: FactFlag(guardrail.mask_response_content()),
        })
    }

    // the guardrail_mode an enriched error names is the event_hook of the callback's CustomGuardrail settings
    fn error_context(&self) -> ErrorContext {
        let event_hook = self.parts.as_ref().and_then(|parts| {
            let base = parts.pipelines.hooks.bases.base(self.callback.as_ref())?;
            let mode = base.settings.event_hook.as_ref()?;
            convert::<_, GuardrailValue>(mode).ok()
        });
        ErrorContext {
            guardrail_name: self.guardrail_name().map(str::to_owned),
            event_hook,
        }
    }

    fn iterator_hook<'stream>(
        &'stream self,
        source: ItemStream<'stream>,
        call: IteratorCall<'stream>,
    ) -> HookStream<'stream> {
        match call.kind {
            IteratorKind::Override => self.callback.iterator_hook(source, call),
            IteratorKind::ApplyGuardrail => {
                let Some(parts) = &self.parts else {
                    return self.unbridged();
                };
                let route = request_route(call.user_api_key_dict);
                let guardrail = CallbackContract(Arc::clone(&self.callback));
                parts
                    .translations
                    .iterator_hook(guardrail, source, call, route)
            }
        }
    }
}
