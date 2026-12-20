use std::sync::Arc;

use betterlite_config::sections::content_filter_records::BlockedWord;
use betterlite_guardrails::content_filter_guard::ContentFilterGuardrail;
use betterlite_guardrails::content_filter_init::args::ContentFilterArgs;
use betterlite_guardrails::content_filter_streaming::hook::StreamFilterSettings;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::router_kind_error::RouterKindError;

use super::completion::RouterImages;
use super::content_stream::filter_stream;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::ports::ClassPorts;
use crate::guardrail_dispatch::stream::VendorStream;
use crate::guardrail_dispatch::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};

pub(super) struct ContentFilterHook {
    pub(super) guard: ContentFilterGuardrail<RouterImages>,
    pub(super) settings: StreamFilterSettings,
    // the blocked words as the filter source reads them, built once instead of on every stream
    pub(super) words: Vec<BlockedWord>,
}

// LiteLLM hands the router over at init, so the slot is read once here and never per request
pub(in crate::guardrail_dispatch) fn build(
    ports: &ClassPorts,
    args: &ContentFilterArgs,
) -> Result<LiveGuardrail, ClassBuildError> {
    let router = ports
        .completion
        .get()
        .filter(|completion| completion.has_router())
        .map(|completion| RouterImages(Arc::clone(completion)));
    let guard = ContentFilterGuardrail::new(args.clone(), router).map_err(RouterKindError::from)?;
    let settings = StreamFilterSettings {
        guardrail_name: args.name.clone(),
        event_hook: guard
            .base
            .settings
            .event_hook
            .clone()
            .unwrap_or_else(|| args.event_hook.clone()),
        guardrail_id: guard.config_guardrail_id.clone(),
        policy_template: guard.config_policy_template.clone(),
        pattern_redaction_format: guard.pattern_redaction_format.clone(),
        keyword_redaction_tag: guard.keyword_redaction_tag.clone(),
    };
    let mut words = Vec::with_capacity(guard.blocked_words.len());
    for (keyword, (action, description)) in &guard.blocked_words {
        words.push(BlockedWord {
            keyword: keyword.clone(),
            action: *action,
            description: description.clone(),
        });
    }
    Ok(LiveGuardrail::Vendor(Box::new(ContentFilterHook {
        guard,
        settings,
        words,
    })))
}

impl VendorHook for ContentFilterHook {
    fn class_name(&self) -> &'static str {
        "ContentFilterGuardrail"
    }

    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: true,
            filter_listed_models: false,
            request: RequestHooks::default(),
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks {
                chunk: false,
                iterator: true,
            },
        }
    }

    fn streaming_iterator<'call>(
        &'call self,
        stream: VendorStream<'call>,
    ) -> HookFuture<'call, Option<VendorStream<'call>>> {
        Box::pin(filter_stream(self, stream))
    }

    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
        log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(self.guard.apply_guardrail(inputs, data, input_type, log))
    }
}
