#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_models::decisions::Json;
use futures_util::StreamExt as _;
use indexmap::IndexMap;
use rstest::rstest;

use super::{JsonMap, metadata, prepare_records, write_back_edits};
use crate::api::anthropic_messages_routes::tests::support::logging_state;
use crate::app::inference::success_logging::tests::recording::{
    Logged, SeenSuccesses, record_successes,
};
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, ProxyCallback, pass_through,
};
use crate::guardrails::pipeline_executor::data::{RECORDS_KEY, append_guardrail_information};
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

pub(crate) const GUARD: &str = "end-of-stream";

pub(crate) fn assert_guardrails(row: &Logged, expected: &[&str]) {
    assert_eq!(row.guardrails, expected);
    let records = expected
        .iter()
        .map(|&name| {
            Json::Object(IndexMap::from([(
                "guardrail_name".to_owned(),
                Json::Text(name.to_owned()),
            )]))
        })
        .collect();
    assert_eq!(
        row.litellm_metadata.get(RECORDS_KEY),
        Some(&Json::List(records))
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
        self.guard.name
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
                GuardrailValue::Text(self.guard.name.to_owned()),
            )]));
            append_guardrail_information(call.request_data, &[record]);
            if let Some(failure) = self.failure.clone() {
                yield Err(StreamHookError::Loop(StreamLoopError::Guardrail { source: failure }));
            }
        })
    }
}

#[rstest]
#[case::absent("{}", r#"{"metadata":{"standard_logging_guardrail_information":[]}}"#)]
#[case::null_bucket(
    r#"{"litellm_metadata":null}"#,
    r#"{"litellm_metadata":{"standard_logging_guardrail_information":[]}}"#
)]
#[case::null_records(
    r#"{"metadata":{"standard_logging_guardrail_information":null}}"#,
    r#"{"metadata":{"standard_logging_guardrail_information":[]}}"#
)]
#[case::single(
    r#"{"metadata":{"standard_logging_guardrail_information":{"guardrail_name":"early"}}}"#,
    r#"{"metadata":{"standard_logging_guardrail_information":[{"guardrail_name":"early"}]}}"#
)]
fn stage_records_start_with_the_selected_bucket(#[case] input: &str, #[case] expected: &str) {
    let mut data = serde_json::from_str(input).unwrap();
    prepare_records(&mut data);
    assert_eq!(data, serde_json::from_str::<RequestData>(expected).unwrap());
}

#[test]
fn empty_stage_list_does_not_override_logged_metadata() {
    let input = r#"{"metadata":{"tag":"keep"},"litellm_metadata":{}}"#;
    let mut fields = serde_json::from_str(input).unwrap();
    prepare_records(&mut fields);
    let data = SharedRequestData(Arc::new(Mutex::new(fields)));
    assert_eq!(
        metadata(&data, true),
        serde_json::from_str::<JsonMap>(input).unwrap()
    );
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
    let mut fields: RequestData = serde_json::from_str(
        r#"{"metadata":{"standard_logging_guardrail_information":["ignored"]},"litellm_metadata":{"standard_logging_guardrail_information":["shared","last","last"]}}"#,
    ).unwrap();
    let original = fields.clone();
    prepare_records(&mut fields);
    assert_eq!(fields, original);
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
        install_guards(server, &runtime, &seen, vec![(GUARD, None)]);
    }
    (runtime, seen)
}

pub(crate) fn install_guards(
    server: &ServerState,
    runtime: &Arc<PassThroughRuntime>,
    seen: &Arc<SeenSuccesses>,
    guards: Vec<(&'static str, Option<GuardrailFailure>)>,
) {
    let proxy = &server.shared.proxy_logging;
    let mut bases = BTreeMap::new();
    let mut callbacks: Vec<Arc<dyn ProxyCallback>> = Vec::new();
    for (name, failure) in guards {
        bases.insert(name, Some(LitellmParamsMode::One("post_call".to_owned())));
        callbacks.push(Arc::new(EndGuard {
            guard: FakeGuard::new(name, Gate::Run(true)),
            seen: Arc::clone(seen),
            runtime: Arc::clone(runtime),
            failure,
        }));
    }
    install_stream_parts(proxy, installed_parts(&hook_execution(FakeBases(bases)))).unwrap();
    add_guardrail_callbacks(proxy, Arc::new(Listed(callbacks)));
}
