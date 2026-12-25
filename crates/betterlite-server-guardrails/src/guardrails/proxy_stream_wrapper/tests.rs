#![cfg(test)]

mod live_data;
mod support;

use std::collections::BTreeMap;
use std::error::Error as _;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_base::failure::{
    GuardrailFailure, ModifyResponseFailure, SensitiveDataRouteFailure,
};
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::unified_dispatch::emit::{HttpErrorDetail, StreamHttpError};
use betterlite_models::decisions::Json;
use betterlite_policy::pipeline::PipelineMode;
use futures_util::StreamExt as _;
use futures_util::stream;
use indexmap::IndexMap;
use rstest::rstest;

use betterlite_error::proxy_exception::ProxyException;

use crate::guardrails::callback_caps::caps::IteratorKind;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pipeline_executor::error::PipelineExecError;
use crate::guardrails::proxy_stream_wrapper::env::{FactFlag, GuardrailFacts, PipelineStop};
use crate::guardrails::proxy_stream_wrapper::error::{
    StreamWrapError, StreamWrapFailure, UpstreamError,
};
use crate::guardrails::proxy_stream_wrapper::kind::{
    CallbackFacts, classify_iterator_kind, effective_kind, stream_requires_translation,
};
use crate::guardrails::proxy_stream_wrapper::serve_log::{
    discard_for_failure, fire, record_served,
};

use support::{
    FakeCallback, FakeLogging, Harness, HookScript, RunnerAnswer, chat_completion, chunk, enrich,
    pipeline, rendered, source, text, upstream,
};

fn applied(data: &RequestData) -> Vec<String> {
    let Some(GuardrailValue::Object(metadata)) = data.get("metadata") else {
        return Vec::new();
    };
    let Some(GuardrailValue::Array(names)) = metadata.get("applied_guardrails") else {
        return Vec::new();
    };
    names
        .iter()
        .map(|name| match name {
            GuardrailValue::Text(text) => text.clone(),
            GuardrailValue::Null
            | GuardrailValue::Boolean(_)
            | GuardrailValue::SignedInteger(_)
            | GuardrailValue::UnsignedInteger(_)
            | GuardrailValue::Decimal(_)
            | GuardrailValue::Array(_)
            | GuardrailValue::Object(_) => String::from("?"),
        })
        .collect()
}

fn proxy_error() -> StreamWrapError {
    StreamWrapError::from(ProxyHookError::Http {
        status: 401,
        detail: String::from("no"),
    })
}

fn guardrail_raised() -> GuardrailFailure {
    GuardrailFailure::GuardrailRaised {
        guardrail_name: Some(String::from("g")),
        message: String::from("raised"),
        wrap_default_message: false,
        status_code: 400,
        blocked_content: false,
    }
}

fn modify_response(original: Option<GuardrailValue>) -> ModifyResponseFailure {
    ModifyResponseFailure {
        message: String::from("blocked"),
        model: String::from("gpt-4o"),
        request_data: BTreeMap::new(),
        guardrail_name: Some(String::from("g")),
        detection_info: BTreeMap::new(),
        original_response: original,
    }
}

fn http_object(status: u16, message: &str) -> GuardrailFailure {
    GuardrailFailure::HttpObject {
        status,
        detail: IndexMap::from([(
            String::from("error"),
            GuardrailValue::Text(message.to_owned()),
        )]),
    }
}

#[test]
fn kind_classify_prefers_the_iterator_hook_and_needs_apply_without_native() {
    let apply = CallbackFacts {
        defines_iterator_hook: false,
        defines_apply_guardrail: true,
        use_native_lifecycle_hooks: FactFlag(false),
    };
    assert_eq!(
        classify_iterator_kind(CallbackFacts {
            defines_iterator_hook: true,
            ..apply
        }),
        Some(IteratorKind::Override)
    );
    assert_eq!(
        classify_iterator_kind(apply),
        Some(IteratorKind::ApplyGuardrail)
    );
    assert_eq!(
        classify_iterator_kind(CallbackFacts {
            use_native_lifecycle_hooks: FactFlag(true),
            ..apply
        }),
        None
    );
    assert_eq!(
        classify_iterator_kind(CallbackFacts {
            defines_iterator_hook: false,
            defines_apply_guardrail: false,
            use_native_lifecycle_hooks: FactFlag(false),
        }),
        None
    );
}

#[test]
fn kind_effective_override_becomes_apply_guardrail_only_when_every_condition_holds() {
    let facts = GuardrailFacts {
        uses_apply_guardrail_interface: true,
        use_native_lifecycle_hooks: false,
        mask_response_content: FactFlag(false),
    };
    assert_eq!(
        effective_kind(IteratorKind::Override, true, Some(facts)),
        IteratorKind::ApplyGuardrail
    );
    assert_eq!(
        effective_kind(IteratorKind::Override, false, Some(facts)),
        IteratorKind::Override
    );
    assert_eq!(
        effective_kind(IteratorKind::ApplyGuardrail, true, Some(facts)),
        IteratorKind::ApplyGuardrail
    );
    assert_eq!(
        effective_kind(IteratorKind::Override, true, None),
        IteratorKind::Override
    );
}

#[rstest]
#[case::no_interface(false, false, false)]
#[case::native(true, true, false)]
#[case::masked(true, false, true)]
fn kind_effective_override_stays_when_a_fact_disables_translation(
    #[case] uses_apply_guardrail_interface: bool,
    #[case] use_native_lifecycle_hooks: bool,
    #[case] mask_response_content: bool,
) {
    let facts = GuardrailFacts {
        uses_apply_guardrail_interface,
        use_native_lifecycle_hooks,
        mask_response_content: FactFlag(mask_response_content),
    };
    assert_eq!(
        effective_kind(IteratorKind::Override, true, Some(facts)),
        IteratorKind::Override
    );
}

#[test]
fn kind_stream_requires_translation_only_for_an_anthropic_first_call_type() {
    let harness = Harness::new();
    assert!(stream_requires_translation(
        &harness.routes,
        Some("/v1/messages")
    ));
    assert!(!stream_requires_translation(&harness.routes, Some("/chat")));
    assert!(!stream_requires_translation(&harness.routes, None));
    assert!(!stream_requires_translation(&harness.routes, Some("")));
    assert!(!stream_requires_translation(
        &harness.routes,
        Some("/missing")
    ));
    assert!(!stream_requires_translation(
        &harness.routes,
        Some("/empty")
    ));
    assert!(!stream_requires_translation(&harness.routes, Some("/both")));
}

#[tokio::test]
async fn passthrough_sends_every_item_and_fires_deferred_logging() {
    let harness = Harness::new().logging(FakeLogging::with_deferred());
    let outcome = harness.run(source(vec![text("a"), text("b")]), None).await;
    assert_eq!(rendered(&outcome.items), ["a", "b"]);
    assert_eq!(harness.logging.scheduled(), 1);
    assert!(harness.logging.served().is_empty());
    assert_eq!(harness.pipelines.merges(), 0);
}

#[tokio::test]
async fn passthrough_error_fires_and_ends_with_the_error() {
    let harness = Harness::new().logging(FakeLogging::with_deferred());
    let mut incoming = source(vec![text("a")]);
    incoming.push(Err(UpstreamError {
        message: String::from("boom"),
    }));
    let outcome = harness.run(incoming, None).await;
    assert_eq!(rendered(&outcome.items), ["a", "error: boom"]);
    assert_eq!(harness.logging.scheduled(), 1);
}

#[tokio::test]
async fn passthrough_cancel_neither_records_nor_fires() {
    let harness = Harness::new().logging(FakeLogging::with_deferred());
    let mut data = RequestData::new();
    let wrapper = harness.wrapper(None);
    let mut stream = wrapper.wrap(
        stream::iter(source(vec![text("a"), text("b")])),
        &harness.api_key,
        &mut data,
    );
    assert_eq!(stream.next().await.unwrap().unwrap(), text("a"));
    drop(stream);
    assert_eq!(harness.logging.scheduled(), 0);
    assert!(harness.logging.served().is_empty());
}

#[tokio::test]
async fn chain_callbacks_wrap_in_list_order() {
    let first = Arc::new(FakeCallback::guardrail("first").script(HookScript::Tag("1")));
    let second = Arc::new(FakeCallback::guardrail("second").script(HookScript::Tag("2")));
    let harness = Harness::new().callbacks(vec![
        (Arc::clone(&first), IteratorKind::Override),
        (Arc::clone(&second), IteratorKind::ApplyGuardrail),
    ]);
    let outcome = harness.run(source(vec![text("x")]), Some("/chat")).await;
    assert_eq!(rendered(&outcome.items), ["x12"]);
    assert_eq!(first.hook_calls().len(), 1);
    assert_eq!(second.hook_calls().len(), 1);
}

#[tokio::test]
async fn chain_gated_guardrail_is_skipped() {
    let callback = Arc::new(FakeCallback::guardrail("gated").script(HookScript::Tag("!")));
    let harness = Harness::new()
        .callbacks(vec![(Arc::clone(&callback), IteratorKind::Override)])
        .gated(&["gated"]);
    let outcome = harness.run(source(vec![text("x")]), Some("/chat")).await;
    assert_eq!(rendered(&outcome.items), ["x"]);
    assert!(callback.hook_calls().is_empty());
}

#[tokio::test]
async fn chain_should_run_false_skips_the_guardrail() {
    let callback = Arc::new(FakeCallback::guardrail("skip").run(false));
    let harness = Harness::new().callbacks(vec![(Arc::clone(&callback), IteratorKind::Override)]);
    let outcome = harness.run(source(vec![text("x")]), Some("/chat")).await;
    assert_eq!(rendered(&outcome.items), ["x"]);
    assert!(callback.hook_calls().is_empty());
    assert_eq!(callback.run_checks(), 1);
}

#[tokio::test]
async fn chain_should_run_error_ends_the_stream_without_logging() {
    let callback = Arc::new(FakeCallback::guardrail("fail").run_error());
    let harness = Harness::new()
        .callbacks(vec![(Arc::clone(&callback), IteratorKind::Override)])
        .logging(FakeLogging::with_deferred());
    let outcome = harness.run(source(vec![text("x")]), Some("/chat")).await;
    assert_eq!(outcome.items.len(), 1);
    assert!(matches!(
        &outcome.items[0].as_ref().unwrap_err().failure,
        StreamWrapFailure::Gate { .. }
    ));
    assert!(callback.hook_calls().is_empty());
    assert_eq!(harness.logging.scheduled(), 0);
    assert!(harness.logging.served().is_empty());
}

#[tokio::test]
async fn chain_plain_logger_always_runs() {
    let logger = Arc::new(
        FakeCallback::logger()
            .run_error()
            .script(HookScript::Tag("!")),
    );
    let harness = Harness::new().callbacks(vec![(Arc::clone(&logger), IteratorKind::Override)]);
    let outcome = harness.run(source(vec![text("x")]), Some("/chat")).await;
    assert_eq!(rendered(&outcome.items), ["x!"]);
    assert_eq!(logger.run_checks(), 0);
    assert_eq!(logger.hook_calls().len(), 1);
}

#[tokio::test]
async fn chain_override_runs_its_own_hook_without_a_buffer_flag() {
    let callback = Arc::new(FakeCallback::guardrail("own"));
    let harness = Harness::new().callbacks(vec![(Arc::clone(&callback), IteratorKind::Override)]);
    harness.run(source(vec![text("x")]), Some("/chat")).await;
    let calls = callback.hook_calls();
    assert!(!calls[0].unified);
    assert_eq!(calls[0].buffer, None);
}

#[tokio::test]
async fn chain_apply_guardrail_kind_runs_the_unified_hook_unbuffered() {
    let callback = Arc::new(FakeCallback::guardrail("apply"));
    let harness =
        Harness::new().callbacks(vec![(Arc::clone(&callback), IteratorKind::ApplyGuardrail)]);
    harness.run(source(vec![text("x")]), Some("/chat")).await;
    let calls = callback.hook_calls();
    assert!(calls[0].unified);
    assert_eq!(calls[0].buffer, Some(false));
}

#[tokio::test]
async fn chain_translated_override_runs_the_unified_hook_with_the_buffer_default() {
    let facts = GuardrailFacts {
        uses_apply_guardrail_interface: true,
        use_native_lifecycle_hooks: false,
        mask_response_content: FactFlag(false),
    };
    let callback = Arc::new(FakeCallback::guardrail("translated").with_facts(facts));
    let harness = Harness::new().callbacks(vec![(Arc::clone(&callback), IteratorKind::Override)]);
    harness
        .run(source(vec![text("x")]), Some("/v1/messages"))
        .await;
    let calls = callback.hook_calls();
    assert!(calls[0].unified);
    assert_eq!(calls[0].buffer, Some(true));
}

#[tokio::test]
async fn chain_override_without_translation_route_stays_own() {
    let facts = GuardrailFacts {
        uses_apply_guardrail_interface: true,
        use_native_lifecycle_hooks: false,
        mask_response_content: FactFlag(false),
    };
    let callback = Arc::new(FakeCallback::guardrail("own").with_facts(facts));
    let harness = Harness::new().callbacks(vec![(Arc::clone(&callback), IteratorKind::Override)]);
    harness.run(source(vec![text("x")]), Some("/chat")).await;
    let calls = callback.hook_calls();
    assert!(!calls[0].unified);
    assert_eq!(calls[0].buffer, None);
}

#[tokio::test]
async fn chain_request_data_writes_reach_the_caller() {
    let callback = Arc::new(
        FakeCallback::guardrail("writer").writing("hook_key", GuardrailValue::Boolean(true)),
    );
    let harness = Harness::new().callbacks(vec![(Arc::clone(&callback), IteratorKind::Override)]);
    let outcome = harness.run(source(vec![text("x")]), Some("/chat")).await;
    assert_eq!(
        outcome.request_data.get("hook_key"),
        Some(&GuardrailValue::Boolean(true))
    );
}

#[tokio::test]
async fn chain_guardrail_error_records_served_and_fires() {
    let callback = Arc::new(
        FakeCallback::guardrail("raiser").script(HookScript::FailAfterFirst(guardrail_raised())),
    );
    let harness = Harness::new()
        .callbacks(vec![(Arc::clone(&callback), IteratorKind::Override)])
        .logging(FakeLogging::with_deferred());
    let outcome = harness.run(source(vec![chunk("Hi")]), Some("/chat")).await;
    assert_eq!(outcome.items.len(), 2);
    assert_eq!(
        harness.logging.served(),
        [Some(vec![Some(String::from("Hi"))])]
    );
    assert_eq!(harness.logging.scheduled(), 1);
}

#[tokio::test]
async fn chain_proxy_failure_with_chat_assembly_discards_deferred_logging() {
    let callback = Arc::new(
        FakeCallback::guardrail("blocker").script(HookScript::Fail(http_object(400, "blocked"))),
    );
    let harness = Harness::new()
        .callbacks(vec![(Arc::clone(&callback), IteratorKind::Override)])
        .logging(FakeLogging::with_assembled(chat_completion()));
    let outcome = harness.run(source(vec![text("x")]), Some("/chat")).await;
    assert_eq!(outcome.items.len(), 1);
    assert_eq!(harness.logging.scheduled(), 0);
    assert_eq!(harness.logging.assembled_for_failure(), [chat_completion()]);
    assert!(!harness.logging.deferred_present());
}

#[tokio::test]
async fn chain_drop_records_served_without_firing() {
    let callback = Arc::new(FakeCallback::guardrail("guard"));
    let harness = Harness::new()
        .callbacks(vec![(Arc::clone(&callback), IteratorKind::Override)])
        .logging(FakeLogging::with_deferred());
    let mut data = RequestData::new();
    let wrapper = harness.wrapper(Some("/chat"));
    let mut stream = wrapper.wrap(
        stream::iter(source(vec![chunk("Hi"), chunk("!")])),
        &harness.api_key,
        &mut data,
    );
    assert!(stream.next().await.is_some());
    drop(stream);
    assert_eq!(
        harness.logging.served(),
        [Some(vec![Some(String::from("Hi"))])]
    );
    assert_eq!(harness.logging.scheduled(), 0);
}

#[tokio::test]
async fn chain_pipeline_without_translation_is_skipped() {
    let harness = Harness::new()
        .pipelines(pipeline("p"))
        .logging(FakeLogging::with_deferred());
    let outcome = harness.run(source(vec![text("x")]), Some("/missing")).await;
    assert_eq!(rendered(&outcome.items), ["x"]);
    assert!(harness.runner.calls().is_empty());
    assert_eq!(harness.pipelines.merges(), 1);
    assert_eq!(harness.logging.scheduled(), 1);
}

#[tokio::test]
async fn chain_pipeline_gate_releases_the_buffered_items() {
    let harness = Harness::new()
        .pipelines(pipeline("p"))
        .logging(FakeLogging::with_deferred());
    let outcome = harness
        .run(source(vec![text("a"), text("b")]), Some("/chat"))
        .await;
    assert_eq!(rendered(&outcome.items), ["a", "b"]);
    let calls = harness.runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].mode, PipelineMode::PostCall);
    assert_eq!(calls[0].call_type, "completion");
    assert_eq!(calls[0].policy, "p");
    assert_eq!(calls[0].chunks, Some(vec![text("a"), text("b")]));
    assert!(calls[0].translated);
    assert_eq!(harness.pipelines.handles().len(), 1);
    assert_eq!(harness.logging.scheduled(), 1);
}

#[tokio::test]
async fn enrichment_upstream_error_passes_through_unblamed() {
    let callback = FakeCallback::guardrail("check").with_mode("post_call");
    let enriched = enrich(&callback, vec![Err(upstream("provider down"))]).await;
    assert_eq!(rendered(&enriched.items), ["error: provider down"]);
    assert!(enriched.request_data.is_empty());
}

#[tokio::test]
async fn enrichment_proxy_http_object_gains_context_and_record() {
    let callback = FakeCallback::guardrail("check")
        .with_mode("post_call")
        .script(HookScript::FailProxy(ProxyHookError::Http {
            status: 400,
            detail: String::from("{\"error\":\"no\"}"),
        }));
    let enriched = enrich(&callback, Vec::new()).await;
    let StreamWrapFailure::Proxy(ProxyHookError::Http { status, detail }) =
        &enriched.items[0].as_ref().unwrap_err().failure
    else {
        panic!("expected the proxy http failure");
    };
    assert_eq!(*status, 400);
    let parsed = serde_json::from_str::<OpaqueParams>(detail).unwrap().0;
    assert_eq!(
        parsed.get("guardrail_name"),
        Some(&GuardrailValue::Text(String::from("check")))
    );
    assert_eq!(
        parsed.get("guardrail_mode"),
        Some(&GuardrailValue::Text(String::from("post_call")))
    );
    assert_eq!(applied(&enriched.request_data), ["check"]);
}

#[tokio::test]
async fn enrichment_guardrail_http_object_gains_context_and_record() {
    let callback = FakeCallback::guardrail("check")
        .with_mode("post_call")
        .script(HookScript::Fail(http_object(402, "blocked")));
    let enriched = enrich(&callback, Vec::new()).await;
    let StreamWrapFailure::Guardrail(GuardrailFailure::HttpObject { status, detail }) =
        &enriched.items[0].as_ref().unwrap_err().failure
    else {
        panic!("expected the guardrail http object failure");
    };
    assert_eq!(*status, 402);
    assert_eq!(
        detail.get("guardrail_name"),
        Some(&GuardrailValue::Text(String::from("check")))
    );
    assert_eq!(
        detail.get("guardrail_mode"),
        Some(&GuardrailValue::Text(String::from("post_call")))
    );
    assert_eq!(applied(&enriched.request_data), ["check"]);
}

#[tokio::test]
async fn enrichment_stream_http_object_gains_context_and_record() {
    let callback = FakeCallback::guardrail("check").script(HookScript::FailHttp(StreamHttpError {
        status_code: 403,
        detail: HttpErrorDetail::Object(BTreeMap::from([(
            String::from("error"),
            GuardrailValue::Text(String::from("no")),
        )])),
    }));
    let enriched = enrich(&callback, Vec::new()).await;
    let StreamWrapFailure::Http(error) = &enriched.items[0].as_ref().unwrap_err().failure else {
        panic!("expected the stream http failure");
    };
    assert_eq!(error.status_code, 403);
    let HttpErrorDetail::Object(detail) = &error.detail else {
        panic!("expected an object detail");
    };
    assert_eq!(
        detail.get("guardrail_name"),
        Some(&GuardrailValue::Text(String::from("check")))
    );
    assert_eq!(applied(&enriched.request_data), ["check"]);
}

#[tokio::test]
async fn enrichment_text_detail_passes_but_records_the_guardrail() {
    let callback =
        FakeCallback::guardrail("check").script(HookScript::FailProxy(ProxyHookError::Http {
            status: 400,
            detail: String::from("plain"),
        }));
    let enriched = enrich(&callback, Vec::new()).await;
    let StreamWrapFailure::Proxy(ProxyHookError::Http { detail, .. }) =
        &enriched.items[0].as_ref().unwrap_err().failure
    else {
        panic!("expected the proxy http failure");
    };
    assert_eq!(detail, "plain");
    assert_eq!(applied(&enriched.request_data), ["check"]);
}

#[tokio::test]
async fn enrichment_unnamed_callback_records_nothing() {
    let callback = FakeCallback::logger().script(HookScript::FailProxy(ProxyHookError::Http {
        status: 400,
        detail: String::from("{\"error\":\"no\"}"),
    }));
    let enriched = enrich(&callback, Vec::new()).await;
    assert!(enriched.request_data.is_empty());
}

#[tokio::test]
async fn enrichment_sensitive_route_is_recorded() {
    let route = SensitiveDataRouteFailure {
        route_to_model: String::from("on-prem"),
        session_id: String::from("s"),
        guardrail_name: Some(String::from("check")),
        detection_info: BTreeMap::new(),
        message: None,
        sticky_session_routing: false,
    };
    let callback = FakeCallback::guardrail("check").script(HookScript::Fail(
        GuardrailFailure::SensitiveDataRoute(Box::new(route)),
    ));
    let enriched = enrich(&callback, Vec::new()).await;
    assert_eq!(applied(&enriched.request_data), ["check"]);
    assert_eq!(enriched.items.len(), 1);
}

#[tokio::test]
async fn enrichment_block_chunks_become_bytes_in_order() {
    let callback = FakeCallback::guardrail("blocker").script(HookScript::BlockChunks(vec![
        Vec::from("one"),
        Vec::from("two"),
    ]));
    let enriched = enrich(&callback, Vec::new()).await;
    assert_eq!(rendered(&enriched.items), ["one", "two"]);
    assert!(matches!(enriched.items[0], Ok(StreamItem::Bytes(_))));
}

#[tokio::test]
async fn pipeline_gate_empty_stream_sends_nothing_and_skips_the_runner() {
    let harness = Harness::new().pipelines(pipeline("p"));
    let (items, _) = harness
        .gate(CallType::Completion, Vec::new(), BTreeMap::new())
        .await;
    assert!(items.is_empty());
    assert!(harness.runner.calls().is_empty());
    assert!(harness.pipelines.handles().is_empty());
}

#[tokio::test]
async fn pipeline_gate_releases_the_buffered_items() {
    let harness = Harness::new().pipelines(pipeline("p"));
    let (items, _) = harness
        .gate(
            CallType::Completion,
            vec![Ok(text("a")), Ok(text("b"))],
            BTreeMap::new(),
        )
        .await;
    assert_eq!(rendered(&items), ["a", "b"]);
    let calls = harness.runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].chunks, Some(vec![text("a"), text("b")]));
    assert!(calls[0].translated);
    let handles = harness.pipelines.handles();
    assert_eq!(handles[0].policy, "p");
    assert_eq!(handles[0].original, vec![text("a"), text("b")]);
}

#[tokio::test]
async fn pipeline_gate_releases_the_rewrites_the_executor_made() {
    let harness = Harness::new()
        .pipelines(pipeline("p"))
        .answer(RunnerAnswer::appending(text("new")));
    let (items, _) = harness
        .gate(CallType::Completion, vec![Ok(text("a"))], BTreeMap::new())
        .await;
    assert_eq!(rendered(&items), ["a", "new"]);
}

#[tokio::test]
async fn pipeline_gate_modify_response_sends_block_frames_and_fills_original() {
    let harness = Harness::new()
        .pipelines(pipeline("p"))
        .stop(Some(PipelineStop::ModifyResponse(Box::new(
            modify_response(None),
        ))));
    let (items, _) = harness
        .gate(
            CallType::Completion,
            vec![Ok(text("a")), Ok(text("b"))],
            BTreeMap::new(),
        )
        .await;
    assert_eq!(rendered(&items), ["blocked"]);
    let blocks = harness.translation(CallType::Completion).blocks();
    assert_eq!(blocks.len(), 1);
    assert!(!blocks[0].stream_started);
    assert_eq!(blocks[0].sent, 0);
    assert_eq!(
        blocks[0].original,
        Some(GuardrailValue::Array(vec![
            GuardrailValue::Text(String::from("a")),
            GuardrailValue::Text(String::from("b")),
        ]))
    );
}

#[tokio::test]
async fn pipeline_gate_modify_response_keeps_a_set_original() {
    let own = GuardrailValue::Text(String::from("own"));
    let harness = Harness::new()
        .pipelines(pipeline("p"))
        .stop(Some(PipelineStop::ModifyResponse(Box::new(
            modify_response(Some(own.clone())),
        ))));
    let (items, _) = harness
        .gate(CallType::Completion, vec![Ok(text("a"))], BTreeMap::new())
        .await;
    assert_eq!(rendered(&items), ["blocked"]);
    let blocks = harness.translation(CallType::Completion).blocks();
    assert_eq!(blocks[0].original, Some(own));
}

#[tokio::test]
async fn pipeline_gate_unwritable_block_is_an_error() {
    let harness = Harness::new()
        .pipelines(pipeline("p"))
        .stop(Some(PipelineStop::ModifyResponse(Box::new(
            modify_response(None),
        ))))
        .refusing_blocks();
    let (items, _) = harness
        .gate(CallType::Completion, vec![Ok(text("a"))], BTreeMap::new())
        .await;
    assert!(matches!(
        &items[0].as_ref().unwrap_err().failure,
        StreamWrapFailure::Guardrail(GuardrailFailure::ModifyResponse(_))
    ));
}

#[tokio::test]
async fn pipeline_gate_http_stop_is_an_error_before_the_stream_started() {
    let harness = Harness::new()
        .pipelines(pipeline("p"))
        .stop(Some(PipelineStop::Http(StreamHttpError {
            status_code: 400,
            detail: HttpErrorDetail::Text(String::from("blocked")),
        })));
    let (items, _) = harness
        .gate(CallType::Completion, vec![Ok(text("a"))], BTreeMap::new())
        .await;
    let StreamWrapFailure::Http(error) = &items[0].as_ref().unwrap_err().failure else {
        panic!("expected the stream http failure");
    };
    assert_eq!(error.status_code, 400);
}

#[tokio::test]
async fn pipeline_gate_http_stop_on_a2a_sends_a_jsonrpc_error() {
    let harness = Harness::new()
        .pipelines(pipeline("p"))
        .stop(Some(PipelineStop::Http(StreamHttpError {
            status_code: 400,
            detail: HttpErrorDetail::Text(String::from("blocked")),
        })));
    let (items, _) = harness
        .gate(CallType::SendMessage, vec![Ok(text("a"))], BTreeMap::new())
        .await;
    let Ok(StreamItem::Json(GuardrailValue::Object(fields))) = &items[0] else {
        panic!("expected the a2a error chunk");
    };
    assert_eq!(
        fields.get("jsonrpc"),
        Some(&GuardrailValue::Text(String::from("2.0")))
    );
}

#[tokio::test]
async fn pipeline_gate_runner_error_is_a_pipeline_failure() {
    let harness = Harness::new()
        .pipelines(pipeline("p"))
        .answer(RunnerAnswer::Error);
    let (items, _) = harness
        .gate(CallType::Completion, vec![Ok(text("a"))], BTreeMap::new())
        .await;
    assert!(matches!(
        &items[0].as_ref().unwrap_err().failure,
        StreamWrapFailure::Pipeline(PipelineExecError::MetadataNotObject)
    ));
}

#[tokio::test]
async fn pipeline_gate_source_error_stops_before_the_pipelines() {
    let harness = Harness::new().pipelines(pipeline("p"));
    let (items, _) = harness
        .gate(
            CallType::Completion,
            vec![Ok(text("a")), Err(upstream("boom"))],
            BTreeMap::new(),
        )
        .await;
    assert_eq!(rendered(&items), ["error: boom"]);
    assert!(harness.runner.calls().is_empty());
    assert!(harness.pipelines.handles().is_empty());
}

#[tokio::test]
async fn pipeline_gate_stop_error_passes_through() {
    let harness = Harness::new()
        .pipelines(pipeline("p"))
        .stop(Some(PipelineStop::Error(upstream("gate"))));
    let (items, _) = harness
        .gate(CallType::Completion, vec![Ok(text("a"))], BTreeMap::new())
        .await;
    assert_eq!(rendered(&items), ["error: gate"]);
}

#[tokio::test]
async fn pipeline_gate_writes_reach_the_request_data() {
    let harness = Harness::new()
        .pipelines(pipeline("p"))
        .answer(RunnerAnswer::writing(
            "policy_key",
            GuardrailValue::Boolean(true),
        ));
    let (_, data) = harness
        .gate(CallType::Completion, vec![Ok(text("a"))], BTreeMap::new())
        .await;
    assert_eq!(data.get("policy_key"), Some(&GuardrailValue::Boolean(true)));
}

#[test]
fn serve_log_record_served_joins_the_chunk_texts() {
    let logging = FakeLogging::default();
    record_served(
        Some(&logging),
        &[
            chunk("Good"),
            chunk("bye"),
            StreamItem::Bytes(Vec::from("raw")),
        ],
    );
    assert_eq!(
        logging.served(),
        [Some(vec![Some(String::from("Goodbye"))])]
    );
}

#[test]
fn serve_log_record_served_without_logging_is_a_noop() {
    record_served(None, &[chunk("x")]);
    fire(None);
    assert!(!discard_for_failure(None, &proxy_error()));
}

#[test]
fn serve_log_fire_takes_the_parked_job_once() {
    let logging = FakeLogging::with_deferred();
    fire(Some(&logging));
    assert_eq!(logging.scheduled(), 1);
    assert!(!logging.deferred_present());
    fire(Some(&logging));
    assert_eq!(logging.scheduled(), 1);
}

#[test]
fn serve_log_discard_requires_a_proxy_error_and_a_chat_model_response() {
    assert!(!discard_for_failure(
        Some(&FakeLogging::with_assembled(chat_completion())),
        &upstream("boom")
    ));
    assert!(!discard_for_failure(
        Some(&FakeLogging::with_assembled(Json::Text(String::from(
            "chat.completion"
        )))),
        &proxy_error()
    ));
    assert!(!discard_for_failure(
        Some(&FakeLogging::default()),
        &proxy_error()
    ));
    assert!(discard_for_failure(
        Some(&FakeLogging::with_assembled(chat_completion())),
        &proxy_error()
    ));
}

#[test]
fn serve_log_discard_bills_the_assembled_response_and_clears_the_job() {
    let logging = FakeLogging::with_assembled(chat_completion());
    assert!(discard_for_failure(Some(&logging), &proxy_error()));
    assert_eq!(logging.assembled_for_failure(), [chat_completion()]);
    assert!(!logging.deferred_present());
    fire(Some(&logging));
    assert_eq!(logging.scheduled(), 0);
}

#[test]
fn serve_log_proxy_only_covers_http_proxy_and_guardrail_raised_errors() {
    let exception = ProxyException {
        message: String::from("m"),
        error_type: String::from("t"),
        param: None,
        code: String::from("c"),
        openai_code: None,
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    };
    let http = StreamWrapError::from(StreamHttpError {
        status_code: 400,
        detail: HttpErrorDetail::Text(String::from("blocked")),
    });
    assert!(http.is_proxy_only());
    assert!(StreamWrapError::from(guardrail_raised()).is_proxy_only());
    assert!(StreamWrapError::from(http_object(400, "blocked")).is_proxy_only());
    assert!(StreamWrapError::from(ProxyHookError::Proxy(Box::new(exception))).is_proxy_only());
    assert!(
        StreamWrapError::from(ProxyHookError::GuardrailRaised {
            message: String::from("m"),
            guardrail_name: None,
            status: 400,
            blocked_content: false,
        })
        .is_proxy_only()
    );
}

#[test]
fn serve_log_proxy_only_rejects_other_failures() {
    let proxy = StreamWrapError::from(GuardrailFailure::ModifyResponse(Box::new(modify_response(
        None,
    ))));
    assert!(!proxy.is_proxy_only());
    assert!(!upstream("boom").is_proxy_only());
    assert!(!StreamWrapError::from(PipelineExecError::MetadataNotObject).is_proxy_only());
    assert!(!StreamWrapError::from(GuardrailSelectionError::RequestedNotList).is_proxy_only());
}

#[tokio::test]
async fn chain_request_data_keeps_the_keys_the_stage_did_not_change() {
    let callback = Arc::new(FakeCallback::guardrail("pass"));
    let harness = Harness::new()
        .callbacks(vec![(Arc::clone(&callback), IteratorKind::Override)])
        .request_data(BTreeMap::from([(
            String::from("keep"),
            GuardrailValue::Boolean(true),
        )]));
    let outcome = harness.run(source(vec![text("x")]), Some("/chat")).await;
    assert_eq!(
        outcome.request_data.get("keep"),
        Some(&GuardrailValue::Boolean(true))
    );
}

#[tokio::test]
async fn chain_two_guardrail_writes_union_their_list_entries() {
    let inner = Arc::new(FakeCallback::guardrail("inner").writing(
        "names",
        GuardrailValue::Array(vec![GuardrailValue::Text(String::from("inner"))]),
    ));
    let outer = Arc::new(FakeCallback::guardrail("outer").writing(
        "names",
        GuardrailValue::Array(vec![
            GuardrailValue::Text(String::from("inner")),
            GuardrailValue::Text(String::from("outer")),
        ]),
    ));
    let harness = Harness::new()
        .callbacks(vec![
            (Arc::clone(&inner), IteratorKind::Override),
            (Arc::clone(&outer), IteratorKind::Override),
        ])
        .request_data(BTreeMap::from([(
            String::from("names"),
            GuardrailValue::Array(Vec::new()),
        )]));
    let outcome = harness.run(source(vec![text("x")]), Some("/chat")).await;
    let expected = GuardrailValue::Array(vec![
        GuardrailValue::Text(String::from("inner")),
        GuardrailValue::Text(String::from("outer")),
    ]);
    assert_eq!(outcome.request_data.get("names"), Some(&expected));
}

#[test]
fn serve_log_error_identity_compares_the_shared_token() {
    let first = StreamWrapError::from(UpstreamError {
        message: String::from("boom"),
    });
    let second = StreamWrapError::from(UpstreamError {
        message: String::from("boom"),
    });
    assert_ne!(first, second);
    let alias = &first;
    assert_eq!(*alias, first);
}

#[test]
fn serve_log_error_debug_and_source_describe_the_failure() {
    let error = StreamWrapError::from(UpstreamError {
        message: String::from("boom"),
    });
    assert!(format!("{error:?}").contains("boom"));
    let gate = StreamWrapError::from(GuardrailSelectionError::RequestedNotList);
    assert_eq!(
        gate.source().unwrap().to_string(),
        "the post-call gate of the guardrail failed"
    );
}
