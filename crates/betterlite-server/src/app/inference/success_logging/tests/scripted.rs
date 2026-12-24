#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use tokio::time::sleep;

use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::testing::RecordingProxyHooks;

// the recording route hooks, with a during-call hook that takes its time and a post-call hook that records a guardrail entry
pub(crate) struct ScriptedHooks {
    pub(crate) inner: Arc<RecordingProxyHooks>,
    pub(crate) during_delay: Duration,
    pub(crate) guardrail_entry: Option<JsonValue>,
}

impl ProxyHooks for ScriptedHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        self.inner.pre_call_hook(call)
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        let inner = self.inner.during_call_hook(call);
        Box::pin(sleep(self.during_delay).then(move |()| inner))
    }

    fn post_call_success_hook<'call>(
        &'call self,
        mut call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        if let Some(entry) = &self.guardrail_entry {
            let metadata = call
                .data
                .entry("metadata".to_owned())
                .or_insert_with(|| JsonValue::Object(JsonMap::new()));
            if let JsonValue::Object(fields) = metadata {
                fields.insert(
                    "standard_logging_guardrail_information".to_owned(),
                    entry.clone(),
                );
            }
        }
        self.inner.post_call_success_hook(call)
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        self.inner.post_call_failure_hook(input)
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        self.inner.post_call_response_headers_hook(call)
    }

    fn set_prompt_templates(&self, templates: Arc<dyn PromptTemplates>) {
        self.inner.set_prompt_templates(templates);
    }
}
