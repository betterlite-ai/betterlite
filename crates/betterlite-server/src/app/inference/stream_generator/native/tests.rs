#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use futures_util::StreamExt as _;

use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, ProxyCallback, pass_through,
};
use crate::guardrails::proxy_stream_wrapper::env::{HookStream, ItemStream, IteratorCall};
use crate::passthrough_runtime::PassThroughRuntime;
use crate::proxy_logging::deferred_stream::tests::support::{
    DataWriter, FakeBases, FakeGuard, Gate, Listed, hook_execution, installed_parts,
};
use crate::proxy_logging::state::callbacks::add_guardrail_callbacks;
use crate::proxy_logging::stream_guardrails::install_stream_parts;
use crate::state::ServerState;

pub(crate) const GUARD: &str = "end-of-stream";

struct EndGuard {
    guard: FakeGuard,
    seen: Arc<SeenSuccesses>,
    runtime: Arc<PassThroughRuntime>,
}

#[async_trait]
impl ProxyCallback for EndGuard {
    fn overrides(&self) -> HookOverrides {
        DataWriter.overrides()
    }

    fn class_name(&self) -> &'static str {
        GUARD
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        true
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        Some(&self.guard)
    }

    fn iterator_hook<'stream>(
        &'stream self,
        source: ItemStream<'stream>,
        call: IteratorCall<'stream>,
    ) -> HookStream<'stream> {
        Box::pin(async_stream::stream! {
            let mut items = pass_through(source);
            while let Some(item) = items.next().await {
                yield item;
            }
            // The provider reached EOF, but the outer guardrail has yet to write its record.
            assert_eq!(self.runtime.worker.stats().accepted, 0);
            assert_eq!(self.runtime.messages_worker.stats().accepted, 0);
            assert!(self.seen.logged().is_empty());
            assert!(matches!(
                call.request_data.get("_litellm_client_requested_model"),
                Some(GuardrailValue::Text(_))
            ));
            let record = GuardrailValue::Object(BTreeMap::from([(
                "guardrail_name".to_owned(),
                GuardrailValue::Text(GUARD.to_owned()),
            )]));
            let bucket = if call.request_data.contains_key("messages") {
                "litellm_metadata"
            } else {
                "metadata"
            };
            let metadata = call.request_data.entry(bucket.to_owned())
                .or_insert_with(|| GuardrailValue::Object(BTreeMap::new()));
            let GuardrailValue::Object(fields) = metadata else {
                panic!("expected a metadata bucket");
            };
            fields.insert("standard_logging_guardrail_information".to_owned(), GuardrailValue::Array(vec![record]));
        })
    }
}

pub(crate) fn recording_stream(
    server: &Arc<ServerState>,
    guarded: bool,
) -> (Arc<PassThroughRuntime>, Arc<SeenSuccesses>) {
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(server, &seen);
    let runtime = shared_runtime(server).unwrap();
    if guarded {
        let proxy = &server.shared.proxy_logging;
        let mode = LitellmParamsMode::One("post_call".to_owned());
        let bases = FakeBases(BTreeMap::from([(GUARD, Some(mode))]));
        install_stream_parts(proxy, installed_parts(&hook_execution(bases))).unwrap();
        let callback = EndGuard {
            guard: FakeGuard::new(GUARD, Gate::Run(true)),
            seen: Arc::clone(&seen),
            runtime: Arc::clone(&runtime),
        };
        add_guardrail_callbacks(proxy, Arc::new(Listed(vec![Arc::new(callback)])));
    }
    (runtime, seen)
}
