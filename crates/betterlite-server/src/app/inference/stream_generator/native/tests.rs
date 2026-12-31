#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_models::decisions::Json;
use futures_util::StreamExt as _;
use indexmap::IndexMap;

use super::{metadata, write_back_edits};
use crate::api::anthropic_messages_routes::tests::support::logging_state;
use crate::app::inference::success_logging::tests::recording::{
    Logged, SeenSuccesses, record_successes,
};
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, ProxyCallback, pass_through,
};
use crate::guardrails::pipeline_executor::data::{RECORDS_KEY, metadata_key};
use crate::guardrails::proxy_stream_wrapper::env::{
    HookStream, ItemStream, IteratorCall, SharedRequestData,
};
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;
use crate::passthrough_runtime::PassThroughRuntime;
use crate::proxy_logging::deferred_stream::tests::support::{
    DataWriter, FakeBases, FakeGuard, Gate, Listed, hook_execution, installed_parts,
};
use crate::proxy_logging::state::callbacks::add_guardrail_callbacks;
use crate::proxy_logging::stream_guardrails::install_stream_parts;
use crate::state::ServerState;

const GUARD: &str = "end-of-stream";

pub(crate) fn assert_guardrail(row: &Logged) {
    assert_eq!(row.guardrails, [GUARD]);
    let Some(Json::List(records)) = row.litellm_metadata.get(RECORDS_KEY) else {
        panic!("missing guardrail records in callback metadata");
    };
    let [Json::Object(record)] = records.as_slice() else {
        panic!("expected exactly one callback record, got {records:?}");
    };
    assert_eq!(
        record.get("guardrail_name"),
        Some(&Json::Text(GUARD.to_owned()))
    );
}

struct EndGuard {
    guard: FakeGuard,
    seen: Arc<SeenSuccesses>,
    runtime: Arc<PassThroughRuntime>,
    failure: Option<GuardrailFailure>,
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
                metadata_key(call.request_data)
            };
            let metadata = call.request_data.entry(bucket.to_owned())
                .or_insert_with(|| GuardrailValue::Object(BTreeMap::new()));
            let GuardrailValue::Object(fields) = metadata else {
                panic!("expected a metadata bucket");
            };
            fields.insert(RECORDS_KEY.to_owned(), GuardrailValue::Array(vec![record]));
            if let Some(failure) = self.failure.clone() {
                yield Err(StreamHookError::Loop(StreamLoopError::Guardrail { source: failure }));
            }
        })
    }
}

#[test]
fn metadata_sync_keeps_distinct_records_in_both_maps() {
    let mut initial = logging_state();
    initial.litellm_params = serde_json::from_str(
        r#"{"metadata":{"standard_logging_guardrail_information":["early","shared"]}}"#,
    )
    .unwrap();
    initial.model_call_details = serde_json::from_str(
        r#"{"litellm_params":{"metadata":{"standard_logging_guardrail_information":["other"]}}}"#,
    )
    .unwrap();
    let state = Mutex::new(initial);
    let fields = serde_json::from_str(
        r#"{"metadata":{"standard_logging_guardrail_information":["ignored"]},"litellm_metadata":{"standard_logging_guardrail_information":["shared","last","last"]}}"#,
    ).unwrap();
    let data = SharedRequestData(Arc::new(Mutex::new(fields)));
    let before = metadata(&data, false);
    let after = metadata(&data, true);
    write_back_edits(&state, &before, &after);
    let logging = state.lock().unwrap();
    let Some(Json::Object(params)) = logging.model_call_details.get("litellm_params") else {
        panic!("no model call params");
    };
    assert_records(&logging.litellm_params, "early");
    assert_records(params, "other");
}

fn assert_records(params: &IndexMap<String, Json>, first: &str) {
    let Some(Json::Object(bucket)) = params.get("metadata") else {
        panic!("missing metadata");
    };
    let entries = [first, "shared", "last"].map(|name| Json::Text(name.to_owned()));
    assert_eq!(
        bucket.get(RECORDS_KEY),
        Some(&Json::List(Vec::from(entries)))
    );
}

pub(crate) fn recording_stream(
    server: &Arc<ServerState>,
    guarded: bool,
) -> (Arc<PassThroughRuntime>, Arc<SeenSuccesses>) {
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(server, &seen);
    let runtime = shared_runtime(server).unwrap();
    if guarded {
        install_guard(server, &runtime, &seen, None);
    }
    (runtime, seen)
}

pub(crate) fn install_guard(
    server: &ServerState,
    runtime: &Arc<PassThroughRuntime>,
    seen: &Arc<SeenSuccesses>,
    failure: Option<GuardrailFailure>,
) {
    let proxy = &server.shared.proxy_logging;
    let mode = LitellmParamsMode::One("post_call".to_owned());
    let bases = FakeBases(BTreeMap::from([(GUARD, Some(mode))]));
    install_stream_parts(proxy, installed_parts(&hook_execution(bases))).unwrap();
    let callback = EndGuard {
        guard: FakeGuard::new(GUARD, Gate::Run(true)),
        seen: Arc::clone(seen),
        runtime: Arc::clone(runtime),
        failure,
    };
    add_guardrail_callbacks(proxy, Arc::new(Listed(vec![Arc::new(callback)])));
}
