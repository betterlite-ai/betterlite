#![cfg(test)]

mod support;

use std::collections::BTreeSet;
use std::error::Error;
use std::sync::Arc;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_core::routes::catalog::RouteCatalog;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::unified_dispatch::emit::HttpErrorDetail;
use betterlite_guardrails::unified_dispatch::registry::TranslationRegistry;
use betterlite_policy::pipeline::json_value::JsonValue as PolicyJsonValue;
use betterlite_policy::pipeline::{
    PipelineAction, PipelineExecutionResult, PipelineMode, PipelineStep,
};
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;

use super::entry::CallbackStream;
use super::error::StreamPartsError;
use super::{StreamGuardrails, StreamParts, install_stream_parts, stream_guardrails, stream_parts};
use crate::guardrails::callback_caps::caps::IteratorKind;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback as _, HeaderHooks, HookOverrides, PostCallHooks, ProxyCallback, RequestHooks,
    StreamingHooks,
};
use crate::guardrails::pipeline_executor::executor::ExecuteSteps;
use crate::guardrails::pipeline_executor::executor::translation::NoEndpointTranslation;
use crate::guardrails::post_call_hooks::chunk::StreamTranslation;
use crate::guardrails::proxy_stream_wrapper::chain::ProxyStreamWrapper;
use crate::guardrails::proxy_stream_wrapper::env::{
    CallbackSet as _, FactFlag, GuardrailFacts, IteratorCall, PipelineRunner, PipelineSource as _,
    PipelineStop, StreamingCallback as _,
};
use crate::guardrails::proxy_stream_wrapper::error::{StreamWrapError, UpstreamError};
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;
use crate::proxy_logging::state::CallbackEntry;
use crate::proxy_logging::testing::proxy_logging;
use support::{FakeTranslations, Gate, Probe, ProbeGuardrail, Quiet, ROUTE, parts, routes, text};

fn iterating() -> HookOverrides {
    let mut hooks = HookOverrides::default();
    hooks.streaming.iterator = true;
    hooks
}

fn applying() -> HookOverrides {
    HookOverrides {
        apply_guardrail: true,
        filter_listed_models: false,
        request: RequestHooks::default(),
        post_call: PostCallHooks::default(),
        headers: HeaderHooks::default(),
        streaming: StreamingHooks {
            chunk: false,
            iterator: false,
        },
    }
}

fn probe(class: &'static str, hooks: HookOverrides) -> Arc<dyn ProxyCallback> {
    Arc::new(Probe::named(class, hooks, Gate::Run(true)))
}

// The guardrails one stream reads from a logging that lists these callbacks, with the parts installed when given
async fn guards(
    callbacks: Vec<Arc<dyn ProxyCallback>>,
    installed: Option<StreamParts>,
) -> StreamGuardrails {
    let logging = proxy_logging().unwrap().logging;
    logging
        .callbacks
        .write()
        .unwrap()
        .extend(callbacks.into_iter().map(CallbackEntry::Built));
    if let Some(stream_parts_given) = installed {
        install_stream_parts(&logging, stream_parts_given).unwrap();
    }
    stream_guardrails(&logging).await
}

fn api_key() -> UserApiKey {
    UserApiKey::from([(
        "request_route".to_owned(),
        GuardrailValue::Text(ROUTE.to_owned()),
    )])
}

fn caller() -> Principal {
    serde_json::from_str(r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#)
        .unwrap()
}

// Every item the wrapper serves, an error as its text, for one upstream item on the chat route
async fn served(stream_guards: &StreamGuardrails) -> Vec<String> {
    let registry = TranslationRegistry::<NoEndpointTranslation> {
        entries: Vec::new(),
    };
    let catalog = RouteCatalog {
        source: String::new(),
        call_types: Vec::new(),
        routes: Vec::new(),
    };
    let principal = caller();
    let tool_calls = Arc::new(DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap());
    let wrapper = ProxyStreamWrapper {
        callbacks: stream_guards,
        pipelines: stream_guards,
        runner: stream_guards,
        registry: &registry,
        routes: &catalog,
        principal: &principal,
        tool_calls: &tool_calls,
        request_route: Some(ROUTE),
        logging: None,
        live_data: None,
    };
    let key = api_key();
    let mut data = RequestData::new();
    let upstream = stream::iter([Ok::<StreamItem, UpstreamError>(text("hello"))]);
    let items: Vec<Result<StreamItem, StreamWrapError>> =
        wrapper.wrap(upstream, &key, &mut data).collect().await;
    items
        .into_iter()
        .map(|item| match item {
            Ok(_) => "item".to_owned(),
            Err(error) => error.to_string(),
        })
        .collect()
}

#[tokio::test]
async fn stream_guardrails_iterator_overrides_list_the_marked_callbacks_with_their_kinds() {
    let native: Arc<dyn ProxyCallback> = Arc::new(Probe {
        native: true,
        ..Probe::named("native", applying(), Gate::Run(true))
    });
    let quiet: Arc<dyn ProxyCallback> = Arc::new(Quiet);
    let listed = guards(
        vec![
            probe("own", iterating()),
            quiet,
            probe("applies", applying()),
            native,
        ],
        None,
    )
    .await;
    let entries: Vec<(Option<String>, IteratorKind)> = listed
        .iterator_overrides()
        .iter()
        .map(|listed_entry| {
            let name = listed_entry.callback.guardrail_name().map(str::to_owned);
            (name, listed_entry.kind)
        })
        .collect();
    assert_eq!(
        entries,
        [
            (Some("own".to_owned()), IteratorKind::Override),
            (Some("applies".to_owned()), IteratorKind::ApplyGuardrail),
        ]
    );
}

#[tokio::test]
async fn stream_guardrails_override_callback_blocks_the_stream_through_the_wrapper() {
    let listed = guards(vec![probe("own", iterating())], None).await;
    assert_eq!(served(&listed).await, ["blocked by own"]);
}

#[tokio::test]
async fn stream_guardrails_apply_guardrail_callback_blocks_through_the_translations() {
    let translations = Arc::new(FakeTranslations::new(StreamTranslation::Absent));
    let installed = parts(Arc::clone(&translations), false);
    let listed = guards(vec![probe("applies", applying())], Some(installed)).await;
    assert_eq!(served(&listed).await, ["rejected by applies"]);
    assert_eq!(routes(&translations.hooked), [Some(ROUTE.to_owned())]);
    assert_eq!(routes(&translations.asked), [Some(ROUTE.to_owned())]);
}

#[tokio::test]
async fn stream_guardrails_apply_guardrail_callback_fails_closed_without_parts() {
    let listed = guards(vec![probe("applies", applying())], None).await;
    assert_eq!(
        served(&listed).await,
        [
            "guardrail applies cannot scan a streamed response before the stream parts are installed, so the stream stops"
        ]
    );
}

#[tokio::test]
async fn stream_guardrails_second_install_is_refused() {
    let logging = proxy_logging().unwrap().logging;
    let translations = Arc::new(FakeTranslations::new(StreamTranslation::Absent));
    assert!(stream_parts(&logging).is_none());
    install_stream_parts(&logging, parts(Arc::clone(&translations), false)).unwrap();
    assert!(stream_parts(&logging).is_some());
    let second = install_stream_parts(&logging, parts(translations, true));
    assert!(matches!(second, Err(StreamPartsError::AlreadyInstalled)));
    assert!(stream_parts(&logging).unwrap().deployments.is_none());
}

fn entry(callback: Arc<dyn ProxyCallback>, installed: Option<StreamParts>) -> CallbackStream {
    CallbackStream {
        callback,
        parts: installed,
    }
}

#[rstest]
#[case::plain_logger(None, Ok(true))]
#[case::guardrail_runs(Some(Gate::Run(true)), Ok(true))]
#[case::guardrail_skips(Some(Gate::Run(false)), Ok(false))]
#[case::tag_mode(
    Some(Gate::TagMode),
    Err(GuardrailSelectionError::TagMode { guardrail_name: Some("gated".to_owned()) })
)]
#[case::requested_not_list(Some(Gate::NotList), Err(GuardrailSelectionError::RequestedNotList))]
fn stream_guardrails_should_run_post_call_asks_the_guardrail(
    #[case] gate: Option<Gate>,
    #[case] expected: Result<bool, GuardrailSelectionError>,
) {
    let callback: Arc<dyn ProxyCallback> = match gate {
        Some(answer) => Arc::new(Probe::named("gated", iterating(), answer)),
        None => Arc::new(Quiet),
    };
    let checked = entry(callback, None).should_run_post_call(&RequestData::new());
    assert_eq!(checked, expected);
}

#[test]
fn stream_guardrails_facts_read_the_callback_and_its_guardrail() {
    let applies = entry(probe("applies", applying()), None);
    let expected = GuardrailFacts {
        uses_apply_guardrail_interface: true,
        use_native_lifecycle_hooks: false,
        mask_response_content: FactFlag(false),
    };
    assert_eq!(applies.facts(), Some(expected));
    let native = Arc::new(Probe {
        native: true,
        ..Probe::named("native", iterating(), Gate::Run(true))
    });
    let native_facts = entry(native, None).facts().unwrap();
    assert!(native_facts.use_native_lifecycle_hooks);
    assert!(!native_facts.uses_apply_guardrail_interface);
    assert_eq!(entry(Arc::new(Quiet), None).facts(), None);
}

#[test]
fn stream_guardrails_error_context_names_the_event_hook_from_the_bases() {
    let translations = Arc::new(FakeTranslations::new(StreamTranslation::Absent));
    let with_parts = entry(probe("own", iterating()), Some(parts(translations, false)));
    let context = with_parts.error_context();
    assert_eq!(context.guardrail_name.as_deref(), Some("own"));
    assert_eq!(
        context.event_hook,
        Some(GuardrailValue::Text("post_call".to_owned()))
    );
    let bare = entry(probe("own", iterating()), None).error_context();
    assert_eq!(bare.guardrail_name.as_deref(), Some("own"));
    assert_eq!(bare.event_hook, None);
}

#[tokio::test]
async fn stream_guardrails_default_iterator_hook_passes_items_and_upstream_errors() {
    let key = UserApiKey::new();
    let mut data = RequestData::new();
    let call = IteratorCall {
        user_api_key_dict: &key,
        request_data: &mut data,
        kind: IteratorKind::Override,
        buffer_until_moderated_default: false,
    };
    let failure = StreamWrapError::from(UpstreamError {
        message: "upstream broke".to_owned(),
    });
    let upstream = Box::pin(stream::iter([Ok(text("a")), Err(failure)]));
    let hooked: Vec<_> = Quiet.iterator_hook(upstream, call).collect().await;
    assert_eq!(hooked.len(), 2);
    assert!(matches!(&hooked[0], Ok(StreamOutput::Item(item)) if *item == text("a")));
    assert!(matches!(
        &hooked[1],
        Err(StreamHookError::Loop(StreamLoopError::Source { source })) if source.to_string() == "upstream broke"
    ));
}

#[tokio::test]
async fn stream_guardrails_default_apply_guardrail_answers_the_inputs_and_masks_nothing() {
    let inputs = GuardrailApiInputs {
        texts: Some(vec!["kept".to_owned()]),
        images: None,
        tools: None,
        tool_calls: None,
        structured_messages: None,
        model: None,
        stream_holdback_chars: None,
    };
    let mut fields = Object::new();
    let answered = Quiet
        .apply_guardrail(inputs.clone(), &mut fields, GuardrailInputType::Request)
        .await
        .unwrap();
    assert_eq!(answered, inputs);
    assert!(fields.is_empty());
    let guardrail = ProbeGuardrail {
        name: "plain",
        gate: Gate::Run(true),
    };
    assert!(!guardrail.mask_response_content());
}

fn pipeline_data() -> RequestData {
    let stored = r#"{"metadata": {"_guardrail_pipelines": [
        ["streamed", {"mode": "post_call", "steps": [{"guardrail": "scan"}]}],
        ["assembled", {"mode": "post_call", "steps": [{"guardrail": "slow"}]}],
        ["early", {"mode": "pre_call", "steps": [{"guardrail": "scan"}]}]
    ]}}"#;
    serde_json::from_str(stored).unwrap()
}

#[rstest]
#[case::no_translation(StreamTranslation::Absent, &[], &[])]
#[case::assembling(StreamTranslation::Present { assembles: true }, &["streamed", "assembled"], &["scan", "slow"])]
#[case::chunk_only(StreamTranslation::Present { assembles: false }, &["streamed"], &["scan"])]
#[tokio::test]
async fn stream_guardrails_pipeline_source_answers_the_streamable_post_call_pipelines(
    #[case] translation: StreamTranslation,
    #[case] policies: &[&str],
    #[case] gated: &[&str],
) {
    let translations = Arc::new(FakeTranslations::new(translation));
    let listed = guards(Vec::new(), Some(parts(Arc::clone(&translations), false))).await;
    let pipelines = listed.streamable_post_call_pipelines(&pipeline_data(), &api_key());
    let names: Vec<&str> = pipelines
        .iter()
        .map(|(policy, _)| policy.as_str())
        .collect();
    assert_eq!(names, policies);
    let expected: BTreeSet<String> = gated.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(listed.gated_names(&pipelines), expected);
    assert_eq!(routes(&translations.asked), [Some(ROUTE.to_owned())]);
}

fn model_request(metadata: &str) -> RequestData {
    serde_json::from_str(&format!(r#"{{"model": "gpt", "metadata": {metadata}}}"#)).unwrap()
}

#[tokio::test]
async fn stream_guardrails_model_level_guardrails_merge_only_with_a_router() {
    let translations = Arc::new(FakeTranslations::new(StreamTranslation::Absent));
    let routed = guards(Vec::new(), Some(parts(Arc::clone(&translations), true))).await;
    let mut merged = model_request("{}");
    routed.merge_model_level_guardrails(&mut merged);
    assert_eq!(merged, model_request(r#"{"guardrails": ["model-guard"]}"#));
    let mut unreadable = model_request(r#""not an object""#);
    routed.merge_model_level_guardrails(&mut unreadable);
    assert_eq!(unreadable, model_request(r#""not an object""#));
    let unrouted = guards(Vec::new(), Some(parts(translations, false))).await;
    let mut kept = model_request("{}");
    unrouted.merge_model_level_guardrails(&mut kept);
    assert_eq!(kept, model_request("{}"));
}

fn pipeline_result(
    action: PipelineAction,
    original: Option<GuardrailFailure>,
) -> PipelineExecutionResult {
    PipelineExecutionResult {
        terminal_action: action,
        step_results: Vec::new(),
        modified_data: None,
        error_message: None,
        modify_response_message: None,
        original_exception: original
            .map(|failure| -> Box<dyn Error + Send + Sync> { Box::new(failure) }),
    }
}

// The stop the installed source answers for one result over the request {"model": "gpt"} and one buffered item
async fn stop_for(result: PipelineExecutionResult) -> (Option<PipelineStop>, RequestData) {
    let translations = Arc::new(FakeTranslations::new(StreamTranslation::Absent));
    let listed = guards(Vec::new(), Some(parts(translations, false))).await;
    let mut data = model_request("{}");
    let stop = listed.handle_pipeline_result(result, &mut data, "policy", &[text("hello")]);
    (stop, data)
}

#[tokio::test]
async fn stream_guardrails_allowed_result_does_not_stop_and_keeps_metadata_writes() {
    let mut result = pipeline_result(PipelineAction::Allow, None);
    let written: PolicyJsonValue =
        serde_json::from_str(r#"{"metadata": {"note": "kept"}}"#).unwrap();
    result.modified_data = Some(written);
    let (stop, data) = stop_for(result).await;
    assert!(stop.is_none());
    assert_eq!(data, model_request(r#"{"note": "kept"}"#));
}

#[tokio::test]
async fn stream_guardrails_block_without_an_exception_answers_the_pipeline_400() {
    let (stop, _) = stop_for(pipeline_result(PipelineAction::Block, None)).await;
    let Some(PipelineStop::Http(error)) = stop else {
        panic!("expected the pipeline's http error");
    };
    assert_eq!(error.status_code, 400);
    let HttpErrorDetail::Object(detail) = error.detail else {
        panic!("expected the pipeline's object detail");
    };
    assert!(detail.contains_key("error"));
}

#[tokio::test]
async fn stream_guardrails_block_with_an_http_exception_keeps_its_text_detail() {
    let original = GuardrailFailure::Http {
        status: 403,
        detail: "plain refusal".to_owned(),
    };
    let (stop, _) = stop_for(pipeline_result(PipelineAction::Block, Some(original))).await;
    let Some(PipelineStop::Http(error)) = stop else {
        panic!("expected the original http error");
    };
    assert_eq!(error.status_code, 403);
    assert_eq!(
        error.detail,
        HttpErrorDetail::Text("plain refusal".to_owned())
    );
}

#[tokio::test]
async fn stream_guardrails_block_with_another_exception_ends_the_stream() {
    let original = GuardrailFailure::Other("scanner down".to_owned());
    let (stop, _) = stop_for(pipeline_result(PipelineAction::Block, Some(original))).await;
    let Some(PipelineStop::Error(error)) = stop else {
        panic!("expected the stream error");
    };
    assert_eq!(error.to_string(), "scanner down");
}

#[tokio::test]
async fn stream_guardrails_modify_response_carries_the_buffered_items_and_request() {
    let (stop, data) = stop_for(pipeline_result(PipelineAction::ModifyResponse, None)).await;
    let Some(PipelineStop::ModifyResponse(failure)) = stop else {
        panic!("expected the modify response failure");
    };
    assert_eq!(failure.message, "Response modified by pipeline");
    assert_eq!(failure.model, "gpt");
    assert_eq!(failure.guardrail_name.as_deref(), Some("pipeline:policy"));
    assert_eq!(failure.request_data, data);
    assert_eq!(
        failure.original_response,
        Some(GuardrailValue::Array(vec![GuardrailValue::Text(
            "hello".to_owned()
        )]))
    );
}

fn missing_step() -> PipelineStep {
    serde_json::from_str(r#"{"guardrail": "missing"}"#).unwrap()
}

// One post_call run of the given steps through the source's runner
async fn run_steps(
    stream_guards: &StreamGuardrails,
    steps: &[PipelineStep],
) -> PipelineExecutionResult {
    let principal = caller();
    let tool_calls = Arc::new(DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).unwrap());
    let mut data = RequestData::new();
    let request = ExecuteSteps {
        steps,
        mode: PipelineMode::PostCall,
        data: &mut data,
        user_api_key_dict: &principal,
        tool_calls: &tool_calls,
        call_type: "acompletion",
        policy_name: "policy",
        raw_request_snapshot: None,
        streaming_chunks: None,
        endpoint_translation: None,
    };
    PipelineRunner::<NoEndpointTranslation>::execute_steps(stream_guards, request)
        .await
        .unwrap()
}

#[tokio::test]
async fn stream_guardrails_runner_executes_the_installed_pipeline_steps() {
    let translations = Arc::new(FakeTranslations::new(StreamTranslation::Absent));
    let listed = guards(Vec::new(), Some(parts(translations, false))).await;
    let result = run_steps(&listed, &[missing_step()]).await;
    let ran: Vec<&str> = result
        .step_results
        .iter()
        .map(|step| step.guardrail_name.as_str())
        .collect();
    assert_eq!(ran, ["missing"]);
}

#[tokio::test]
async fn stream_guardrails_without_parts_no_pipeline_runs_and_a_result_fails_closed() {
    let listed = guards(Vec::new(), None).await;
    assert!(
        listed
            .streamable_post_call_pipelines(&pipeline_data(), &api_key())
            .is_empty()
    );
    let result = run_steps(&listed, &[missing_step()]).await;
    assert_eq!(result.terminal_action, PipelineAction::Block);
    assert!(result.step_results.is_empty());
    let mut data = model_request("{}");
    let stop = listed.handle_pipeline_result(result, &mut data, "policy", &[]);
    let Some(PipelineStop::Error(error)) = stop else {
        panic!("expected the missing parts error");
    };
    assert_eq!(
        error.to_string(),
        "the streaming guardrail pipelines cannot run before the stream parts are installed"
    );
    let mut kept = model_request("{}");
    listed.merge_model_level_guardrails(&mut kept);
    assert_eq!(kept, model_request("{}"));
}
