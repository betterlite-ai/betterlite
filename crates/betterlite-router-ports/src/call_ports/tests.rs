#![cfg(test)]
mod adapter_cases;
mod applied;
mod messages_cases;
mod pure_cases;
mod support;
use self::support::{
    Absent, FakeDispatcher, NO_ROUTER, OverLimit, PlannedAttempt, Refusing, ScriptedSync,
    StaticMessagesSource, chat_request, deployments_config, entry, fallback_run, fallbacks_config,
    first_deployment, forward_call, generic_fallbacks, json, lock, messages_attempt, mock_result,
    native_input, parts, server_error, stream_result, two_deployments, with_backup,
};
use crate::call_ports::MessagesDispatcher;
use crate::call_ports::controls::FallbackControlsAdapter;
use crate::call_ports::deployments::GenericDeploymentsAdapter;
use crate::call_ports::endpoints::EndpointModelsAdapter;
use crate::call_ports::errors::router_from_generic;
use crate::call_ports::fallbacks::{BlockingFallbacksAdapter, GenericFallbacksAdapter, WalkErrors};
use crate::call_ports::messages_call::MessagesCallAdapter;
use crate::call_ports::messages_entry::MessagesEntryAdapter;
use crate::call_ports::pre_call::{PreCallChecksAdapter, PreCallConfig};
use crate::call_ports::providers::GenericProvidersAdapter;
use crate::call_ports::refusal::{RefusalChecksAdapter, RefusalConfig};
use crate::completion_ports::prompts::UnmanagedPrompts;
use crate::completion_ports::tests::support::{Target, Walks, completion, text};
use crate::completion_ports::tests::{
    CoolingAfter, ORDERED, assert_upstream_failure, failure_cause, ordered, request_tags, routed,
    scripted, weighted_request, weights_json,
};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_config::sections::fallback_plans;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::passthrough_call::PassthroughReply;
use betterlite_core::api::passthrough_call::{PassthroughBody, PassthroughCallError};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_router::budget_windows::budget::{BudgetPeriod, ProviderBudget};
use betterlite_router::budget_windows::service::BudgetWindows;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::hops::{
    FallbackAccessCheck, FallbackBudgetCheck, HopCheck,
};
use betterlite_router::retry_policy::policy::RetryPolicy;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::routing_budget_state::spend_redis::{SpendRead, SpendRedis};
use betterlite_router::routing_budgets::{BudgetPosition, BudgetStage, Filter, ProviderLookup};
use betterlite_router::static_eligibility::optional::DeploymentPreCallCheck;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::{
    AttemptScope, FallbackRun, PromptCalls, Selection, SyncAnswer, SyncAttempt,
};
use betterlite_sdk::router_completion::{ATTEMPTED_TARGETS, RouterCompletion};
use betterlite_sdk::router_generic::ports::{
    EndpointModels as _, FallbackControls, GenericAttempt, GenericDeployments, GenericFallbacks,
    GenericProviders, MessagesAttempt, MessagesCall, MessagesCallAnswer, RefusalChecks as _,
};
use betterlite_sdk::router_generic::{ANTHROPIC_MESSAGES, RouterGeneric, RouterGenericParts};
use betterlite_sdk::router_single_calls::ports::{
    BlockingFallbacks, PreCallChecks as PreCallChecksPort,
};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};
use std::alloc::System;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[global_allocator]
static FALLBACK_ALLOCATOR: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;
fn messages_generic(
    router: Arc<ProxyRouter>,
    source: Arc<dyn RouterSource>,
    dispatcher: Arc<dyn MessagesDispatcher>,
) -> RouterGeneric {
    let completion = messages_completion(router);
    RouterGeneric::new(
        RouterGenericParts {
            completion,
            fallbacks: Arc::new(generic_fallbacks(Arc::clone(&source))),
            deployments: Arc::new(GenericDeploymentsAdapter {
                source: Arc::clone(&source),
                config: Arc::new(deployments_config(JsonObject::new())),
            }),
            providers: Arc::new(GenericProvidersAdapter {
                source: Arc::clone(&source),
            }),
            endpoints: Arc::new(EndpointModelsAdapter {
                source: Arc::clone(&source),
            }),
            controls: Arc::new(FallbackControlsAdapter {
                source: Arc::clone(&source),
            }),
            refusal: Arc::new(default_refusal(Arc::clone(&source))),
            messages: Arc::new(MessagesCallAdapter {
                source: Arc::clone(&source),
                dispatcher,
            }),
            entry: Arc::new(MessagesEntryAdapter {
                source,
                config: support::messages_config(),
            }),
        },
        Vec::new(),
    )
    .unwrap()
}
fn messages_completion(router: Arc<ProxyRouter>) -> RouterCompletion {
    completion(
        router,
        Arc::new(Target::default()),
        Arc::new(Walks::default()),
        Arc::new(UnmanagedPrompts),
    )
}
fn call_adapter(dispatcher: Arc<dyn MessagesDispatcher>) -> MessagesCallAdapter {
    MessagesCallAdapter {
        source: Arc::new(two_deployments()),
        dispatcher,
    }
}
fn fallback_settings(fallbacks: &str, policy: &str) -> fallback_plans::Settings {
    fallback_plans::Settings {
        fallbacks: serde_json::from_str(fallbacks).unwrap(),
        context_window_fallbacks: Vec::new(),
        content_policy_fallbacks: serde_json::from_str(policy).unwrap(),
        max_fallbacks: 5,
        expose_router_debug_in_errors: false,
    }
}
fn default_refusal(source: Arc<dyn RouterSource>) -> RefusalChecksAdapter {
    RefusalChecksAdapter {
        source,
        config: Arc::new(RefusalConfig::default()),
    }
}
fn backed_refusal(settings: fallback_plans::Settings) -> RefusalChecksAdapter {
    RefusalChecksAdapter {
        source: Arc::new(with_backup()),
        config: Arc::new(RefusalConfig { settings }),
    }
}
fn pre_call_adapter(
    source: Arc<dyn RouterSource>,
    checks: Vec<Arc<dyn DeploymentPreCallCheck>>,
) -> PreCallChecksAdapter {
    PreCallChecksAdapter {
        source,
        config: Arc::new(PreCallConfig { checks }),
    }
}
const REFUSAL: &str = r#"{"stop_reason":"refusal","stop_details":{"category":"hate"}}"#;
#[test]
fn refusal_needs_policy_fallback() {
    let configured = backed_refusal(fallback_settings("[]", r#"[{"chat":["backup"]}]"#));
    let answer = json(REFUSAL);
    assert!(configured.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
    let empty = default_refusal(Arc::new(with_backup()));
    assert!(!empty.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
    assert!(!configured.raises("chat_completion", "chat", &answer, &RequestMap::new()));
    let ordinary = json(r#"{"stop_reason":"end_turn"}"#);
    assert!(!configured.raises("anthropic_messages", "chat", &ordinary, &RequestMap::new()));
    let disabled = RequestMap::from([(String::from("disable_fallbacks"), Json::Bool(true))]);
    assert!(!configured.raises("anthropic_messages", "chat", &answer, &disabled));
    let absent = RefusalChecksAdapter {
        source: Arc::new(Absent),
        config: configured.config,
    };
    assert!(!absent.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
}
#[test]
fn refusal_reads_request_chains() {
    let (adapter, answer) = (default_refusal(Arc::new(with_backup())), json(REFUSAL));
    let override_request = RequestMap::from([(
        String::from("content_policy_fallbacks"),
        json(r#"[{"chat":["backup"]}]"#),
    )]);
    assert!(adapter.raises("anthropic_messages", "chat", &answer, &override_request));
    let disabled_request =
        RequestMap::from([(String::from("content_policy_fallbacks"), Json::Null)]);
    assert!(!adapter.raises("anthropic_messages", "chat", &answer, &disabled_request));
    let attempted = RequestMap::from([(
        String::from(ATTEMPTED_TARGETS),
        Json::List(vec![text("chat"), text("backup")]),
    )]);
    assert!(!adapter.raises("anthropic_messages", "chat", &answer, &attempted));
    let ordinary = backed_refusal(fallback_settings(r#"[{"chat":["backup"]}]"#, "[]"));
    assert!(ordinary.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
    let wildcard = backed_refusal(fallback_settings(r#"[{"*":["backup"]}]"#, "[]"));
    assert!(wildcard.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
}
#[test]
fn refusal_wildcard_default() {
    let adapter = backed_refusal(fallback_settings(r#"[{"*":[]}]"#, "[]"));
    let answer = json(REFUSAL);
    assert!(adapter.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
}
#[test]
fn endpoint_rewrites_model() {
    let adapter = EndpointModelsAdapter {
        source: Arc::new(two_deployments()),
    };
    let request = RequestMap::new();
    let rewrite = |path: &str| adapter.rewrite(path, "chat", "cohere/command-r", &request);
    assert_eq!(rewrite("/v1/chat/completions"), "/v1/command-r/completions");
    assert!(rewrite("/v1/model/chat/invoke") == "/v1/model/command-r/invoke");
}
#[test]
fn endpoint_keeps_untouched_paths() {
    let adapter = EndpointModelsAdapter {
        source: Arc::new(two_deployments()),
    };
    assert_eq!(
        adapter.rewrite("/v1/models", "chat", "cohere/command-r", &RequestMap::new()),
        "/v1/models"
    );
    let empty = adapter.rewrite("", "chat", "cohere/command-r", &RequestMap::new());
    assert!(empty.is_empty());
    let absent = EndpointModelsAdapter {
        source: Arc::new(Absent),
    };
    assert_eq!(
        absent.rewrite(
            "/v1/chat/completions",
            "chat",
            "cohere/command-r",
            &RequestMap::new()
        ),
        "/v1/chat/completions"
    );
}
#[tokio::test]
async fn blocking_fallback_next_deploy() {
    let adapter = BlockingFallbacksAdapter {
        source: Arc::new(two_deployments()),
        config: fallbacks_config(),
    };
    assert_eq!(BlockingFallbacks::num_retries(&adapter), 1);
    let attempt = Arc::new(ScriptedSync {
        seen: Mutex::default(),
    });
    let handed: Arc<dyn SyncAttempt> = Arc::<ScriptedSync>::clone(&attempt);
    let run = fallback_run(chat_request("chat"), r#"[{"chat":["openai/gpt-4o-mini"]}]"#);
    let answer = adapter.run(Box::new(run), handed).await.unwrap();
    let seen = lock(&attempt.seen).clone();
    assert!(seen.len() >= 2);
    assert!(seen.first().and_then(|item| item.get("model")) == Some(&text("chat")));
    let target = text("openai/gpt-4o-mini");
    assert!(seen.last().and_then(|item| item.get("model")) == Some(&target));
    let SyncAnswer::Response(body) = answer else {
        panic!("expected a response answer");
    };
    let Json::Object(fields) = *body else {
        panic!("expected an object answer");
    };
    assert_eq!(fields.get("model"), Some(&target));
}
async fn preserved(outcome: GenericOutcome) -> GenericOutcome {
    let adapter = generic_fallbacks(Arc::new(two_deployments()));
    let attempt = PlannedAttempt::new();
    lock(&attempt.outcomes).push_back(Ok(outcome));
    let run = fallback_run(chat_request("chat"), "null");
    adapter.run(Box::new(run), attempt).await.unwrap()
}
#[tokio::test]
async fn generic_fallback_preserves_bytes() {
    let payload = vec![0_u8, 1_u8, 255_u8];
    let answer = preserved(GenericOutcome::Bytes(payload.clone())).await;
    assert!(matches!(answer, GenericOutcome::Bytes(bytes) if bytes == payload));
}
#[tokio::test]
async fn generic_fallback_preserves_http() {
    let reply = PassthroughReply {
        status: 201,
        headers: vec![(String::from("x-test"), String::from("kept"))],
        body: PassthroughBody::Full(Box::new(bytes::Bytes::from_static(b"raw"))),
    };
    let answer = preserved(GenericOutcome::Http(reply)).await;
    let GenericOutcome::Http(received) = answer else {
        panic!("expected an HTTP answer");
    };
    assert_eq!(received.status, 201);
    assert!(received.headers == vec![(String::from("x-test"), String::from("kept"))]);
    let PassthroughBody::Full(body) = received.body else {
        panic!("expected a full HTTP body");
    };
    assert_eq!(*body, bytes::Bytes::from_static(b"raw"));
}
#[tokio::test]
async fn generic_fallback_preserves_json_list() {
    let payload = Json::List(vec![text("kept"), Json::Bool(true)]);
    let answer = preserved(GenericOutcome::Json(payload.clone())).await;
    assert!(matches!(answer, GenericOutcome::Json(body) if body == payload));
}
#[tokio::test]
async fn generic_fallback_rejects_malformed_chain() {
    let adapter = generic_fallbacks(Arc::new(two_deployments()));
    let run = fallback_run(chat_request("chat"), r#"{"chat":"backup"}"#);
    let outcome = adapter.run(Box::new(run), PlannedAttempt::new()).await;
    let error = outcome.err().unwrap();
    let failure = router_from_generic(error);
    assert_eq!(class_name(&failure.class), "BadRequestError");
    assert!(class_message(&failure.class).starts_with("fallbacks is not a valid fallback list"));
}
#[test]
fn pre_call_refuses_over_limit() {
    let check: Arc<dyn DeploymentPreCallCheck> = Arc::new(OverLimit);
    let adapter = pre_call_adapter(Arc::new(two_deployments()), vec![check]);
    let router = two_deployments();
    let deployment = first_deployment(&router);
    let error = PreCallChecksPort::check(&adapter, &deployment, &RequestMap::new()).unwrap_err();
    assert_eq!(error.to_string(), "deployment dep-a is over its limit");
    assert_eq!(class_name(&error.class), "RateLimitError");
    let ErrorClass::RateLimit(details) = error.class else {
        panic!("expected a rate limit error");
    };
    assert_eq!(details.context.model.as_deref(), Some("openai/gpt-4o"));
    assert_eq!(details.context.provider.as_deref(), Some(""));
    let refusing: Arc<dyn DeploymentPreCallCheck> = Arc::new(Refusing);
    let refused = pre_call_adapter(Arc::new(two_deployments()), vec![refusing]);
    let failure = PreCallChecksPort::check(&refused, &deployment, &RequestMap::new()).unwrap_err();
    assert_eq!(failure.to_string(), "the deployment refused the request");
    assert_eq!(class_name(&failure.class), "Exception");
    let clear = pre_call_adapter(Arc::new(two_deployments()), Vec::new());
    PreCallChecksPort::check(&clear, &deployment, &RequestMap::new()).unwrap();
}
#[tokio::test]
async fn messages_adapter_fixed_answer() {
    let fake = FakeDispatcher::new();
    let body = json(r#"{"id":"msg_fixed","type":"message"}"#);
    let result =
        MessagesNativeCallResult::Native(Box::new(MessagesEntryResult::Response(body.clone())));
    *lock(&fake.outcome) = Some(Ok(result));
    let adapter = call_adapter(Arc::<FakeDispatcher>::clone(&fake));
    let forwarded = IndexMap::from([
        (String::from("is_async"), Json::Bool(true)),
        (String::from("keep"), text("ok")),
    ]);
    let called = MessagesCall::call(&adapter, native_input(forwarded))
        .await
        .unwrap();
    let MessagesEntryResult::Response(answer) = called.answer else {
        panic!("expected a native response");
    };
    assert!(answer == body && called.source.hidden_params() == HiddenParams::new());
    assert!(!called.source.has_buffered_provider_output());
    assert_eq!(called.source.chunks(), None);
    assert!(called.source.messages().is_none() && called.source.model().is_none());
    let seen = lock(&fake.seen).take().unwrap();
    assert!(!seen.forwarded.contains_key("is_async"));
    assert_eq!(seen.forwarded.get("keep"), Some(&text("ok")));
    assert_eq!(seen.request.unwrap().model, "claude");
}
#[tokio::test]
async fn messages_entry_wraps_midstream_fallback() {
    let router = with_backup();
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let fake = FakeDispatcher::new();
    lock(&fake.outcomes).push_back(Ok(support::failing_stream_result()));
    lock(&fake.outcomes).push_back(Ok(stream_result(b"event: backup\n\n".to_vec())));
    let dispatcher: Arc<dyn MessagesDispatcher> = Arc::<FakeDispatcher>::clone(&fake);
    let generic = messages_generic(router, source, dispatcher);
    let mut request = chat_request("chat");
    request.insert(String::from("stream"), Json::Bool(true));
    request.insert(String::from("fallbacks"), json(r#"[{"chat":["backup"]}]"#));
    let answer = generic
        .generic_call(GenericRequest {
            call_type: String::from(ANTHROPIC_MESSAGES),
            args: request,
            logging: None,
            caller: None,
        })
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = answer else {
        panic!("expected a fallback wrapped stream");
    };
    assert!(stream.next_chunk().await.unwrap() == Some(b"event: backup\n\n".to_vec()));
}
#[tokio::test]
async fn no_router_messages_updates() {
    let fake = FakeDispatcher::new();
    let dispatcher: Arc<dyn MessagesDispatcher> = Arc::<FakeDispatcher>::clone(&fake);
    let messages = MessagesCallAdapter {
        source: Arc::new(Absent),
        dispatcher,
    };
    let error = MessagesCall::call(&messages, native_input(IndexMap::new()))
        .await
        .err()
        .unwrap()
        .class();
    assert_eq!(class_message(&error), NO_ROUTER);
    let mut update_request = chat_request("chat");
    let deployments = GenericDeploymentsAdapter {
        source: Arc::new(Absent),
        config: Arc::new(deployments_config(JsonObject::new())),
    };
    let deployment = first_deployment(&two_deployments());
    let update_error = deployments
        .update(&deployment, &mut update_request, "generic_api_call")
        .unwrap_err();
    assert_eq!(update_error.to_string(), NO_ROUTER);
    let adapter = generic_fallbacks(Arc::new(Absent));
    let fallback_update = adapter
        .update("chat", &mut update_request, "metadata")
        .unwrap_err();
    assert_eq!(fallback_update.to_string(), NO_ROUTER);
}
#[tokio::test]
async fn no_router_fallback_runs() {
    let run = Box::new(fallback_run(chat_request("chat"), "null"));
    let generic = generic_fallbacks(Arc::new(Absent));
    let failure = generic.run(run.clone(), PlannedAttempt::new()).await;
    let fallback_error = failure.err().unwrap();
    assert!(class_message(&router_from_generic(fallback_error).class) == NO_ROUTER);
    let sync_attempt = Arc::new(ScriptedSync {
        seen: Mutex::default(),
    });
    let blocking = BlockingFallbacksAdapter {
        source: Arc::new(Absent),
        config: fallbacks_config(),
    };
    let blocking_error = blocking.run(run, sync_attempt).await.err().unwrap();
    assert_eq!(blocking_error.to_string(), NO_ROUTER);
}
#[tokio::test]
async fn no_router_attempt_checks() {
    let deployment = first_deployment(&two_deployments());
    let pre_call = pre_call_adapter(Arc::new(Absent), Vec::new());
    let check_error =
        PreCallChecksPort::check(&pre_call, &deployment, &RequestMap::new()).unwrap_err();
    assert_eq!(check_error.to_string(), NO_ROUTER);
    let attempt_error = MessagesAttempt::attempt(
        &messages_attempt(Arc::new(Absent)),
        chat_request("chat"),
        PlannedAttempt::new(),
    )
    .await
    .err()
    .unwrap();
    assert!(class_message(&router_from_generic(attempt_error).class) == NO_ROUTER);
}
#[test]
fn no_router_default_answers() {
    let request = RequestMap::from([(String::from("num_retries"), json("3"))]);
    assert_eq!(
        FallbackControls::controls(
            &FallbackControlsAdapter {
                source: Arc::new(Absent),
            },
            &request
        ),
        JsonObject::new()
    );
    let params = JsonObject::from([(String::from("model"), text("openai/gpt-4o"))]);
    assert_eq!(
        GenericProviders::provider(
            &GenericProvidersAdapter {
                source: Arc::new(Absent),
            },
            &params
        ),
        None
    );
    let refusal = default_refusal(Arc::new(Absent));
    assert!(!refusal.raises(
        "anthropic_messages",
        "chat",
        &json(REFUSAL),
        &RequestMap::new()
    ));
}
#[tokio::test]
async fn messages_call_mock_answer() {
    let fake = FakeDispatcher::new();
    *lock(&fake.outcome) = Some(Ok(mock_result("fixed")));
    let adapter = call_adapter(Arc::<FakeDispatcher>::clone(&fake));
    let called = MessagesCall::call(&adapter, native_input(IndexMap::new()))
        .await
        .unwrap();
    let MessagesEntryResult::Response(body) = called.answer else {
        panic!("expected a mock response");
    };
    let Json::Object(fields) = body else {
        panic!("expected a mock message object");
    };
    assert!(fields.get("id") == Some(&text("msg_013Zva2CMHLNnXjNJJKqJ2EF")));
    let Some(Json::List(content)) = fields.get("content") else {
        panic!("expected mock content");
    };
    let Json::Object(block) = &content[0] else {
        panic!("expected a content block");
    };
    assert_eq!(block.get("text"), Some(&text("fixed")));
    assert!(called.source.hidden_params().is_empty());
    assert!(!called.source.has_buffered_provider_output());
    assert!(called.source.chunks().is_none() && called.source.messages().is_none());
    assert!(called.source.model().is_none());
}
#[tokio::test]
async fn messages_call_stream_answer() {
    let hidden = JsonObject::from([(String::from("llm_provider-test"), text("seen"))]);
    let source = Arc::new(StaticMessagesSource {
        hidden: hidden.clone(),
        buffered: true,
        chunk_list: Some(vec![json(r#"{"chunk":true}"#)]),
        message_list: Some(vec![json(r#"{"message":true}"#)]),
        model_name: Some(String::from("provider-model")),
    });
    let fake = FakeDispatcher::with_source(source);
    *lock(&fake.outcome) = Some(Ok(stream_result(b"frame".to_vec())));
    let adapter = call_adapter(Arc::<FakeDispatcher>::clone(&fake));
    let called = MessagesCall::call(&adapter, native_input(IndexMap::new()))
        .await
        .unwrap();
    let MessagesEntryResult::Stream(mut stream) = called.answer else {
        panic!("expected a stream result");
    };
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"frame".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(called.source.hidden_params(), hidden);
    assert!(called.source.has_buffered_provider_output());
    assert!(called.source.chunks() == Some(vec![json(r#"{"chunk":true}"#)]));
    assert!(called.source.messages() == Some(vec![json(r#"{"message":true}"#)]));
    assert_eq!(called.source.model().as_deref(), Some("provider-model"));
}
#[tokio::test]
async fn messages_call_missing_native_answer() {
    let fake = FakeDispatcher::new();
    *lock(&fake.outcome) = Some(Ok(MessagesNativeCallResult::Native(Box::new(
        MessagesEntryResult::None,
    ))));
    let adapter = call_adapter(Arc::<FakeDispatcher>::clone(&fake));
    let absent_answer = MessagesCall::call(&adapter, native_input(IndexMap::new()))
        .await
        .err()
        .unwrap()
        .class();
    let message = class_message(&absent_answer);
    assert!(message == "the anthropic messages call answered with no response");
}
#[tokio::test]
async fn messages_call_runs_chat_bridge() {
    let fake = FakeDispatcher::new();
    *lock(&fake.outcome) = Some(Ok(MessagesNativeCallResult::Chat(Box::new(forward_call(
        "chat-model",
    )))));
    *lock(&fake.chat_outcome) = Some(Ok(MessagesCallAnswer {
        answer: MessagesEntryResult::Response(json(r#"{"content":"bridged"}"#)),
        source: Arc::clone(&fake.source),
    }));
    let adapter = call_adapter(Arc::<FakeDispatcher>::clone(&fake));
    let called = MessagesCall::call(&adapter, native_input(IndexMap::new()))
        .await
        .unwrap();
    let MessagesEntryResult::Response(body) = called.answer else {
        panic!("expected a bridged response");
    };
    assert_eq!(body, json(r#"{"content":"bridged"}"#));
    assert_eq!(lock(&fake.chat_model).as_deref(), Some("chat-model"));
}
#[tokio::test]
async fn messages_call_redacts_failure() {
    let fake = FakeDispatcher::new();
    let raw = String::from("Bearer abcdefghij1234567890 failed");
    let failure = MessagesFailure {
        class: String::from("NotFoundError"),
        message: raw,
        status: None,
        model: Some(String::from("claude")),
        provider: Some(String::from("anthropic")),
    };
    *lock(&fake.outcome) = Some(Err(failure));
    let adapter = call_adapter(Arc::<FakeDispatcher>::clone(&fake));
    let error = MessagesCall::call(&adapter, native_input(IndexMap::new()))
        .await
        .err()
        .unwrap()
        .class();
    assert!(class_name(&error) == "NotFoundError" && class_status(&error) == Some(404));
    assert_eq!(class_message(&error), "REDACTED failed");
    let metadata = error.metadata();
    assert_eq!(metadata.model.as_deref(), Some("claude"));
    assert_eq!(metadata.provider.as_deref(), Some("anthropic"));
}
#[rstest]
#[case::auth("AuthenticationError", Some(418_u16), Some(418_u16))]
#[case::not_found("NotFoundError", None, Some(404_u16))]
#[case::permission("PermissionDeniedError", None, Some(403_u16))]
#[case::bad_request("BadRequestError", None, Some(400_u16))]
#[case::unprocess("UnprocessableEntityError", None, Some(422_u16))]
#[case::ctx("ContextWindowExceededError", None, Some(400_u16))]
#[case::cp("ContentPolicyViolationError", None, Some(400_u16))]
#[case::unavailable("ServiceUnavailableError", None, Some(503_u16))]
#[case::bad_gateway("BadGatewayError", None, Some(502_u16))]
#[case::internal("InternalServerError", None, Some(500_u16))]
#[case::connection("APIConnectionError", None, Some(500_u16))]
#[case::resp("APIResponseValidationError", None, Some(500_u16))]
#[case::unsupported("UnsupportedParamsError", None, Some(400_u16))]
#[case::timeout_default("Timeout", None, Some(408_u16))]
#[case::timeout_status("Timeout", Some(504_u16), Some(504_u16))]
#[case::rate_limit("RateLimitError", None, Some(429_u16))]
#[case::api_default("APIError", None, Some(500_u16))]
#[case::api_status("APIError", Some(418_u16), Some(418_u16))]
#[case::budget("BudgetExceededError", None, Some(422_u16))]
#[case::schema("JSONSchemaValidationError", None, Some(500_u16))]
#[case::guardrail("GuardrailRaisedException", None, Some(400_u16))]
#[case::g451("GuardrailRaisedException", Some(451_u16), Some(451_u16))]
#[case::midstream("MidStreamFallbackError", None, Some(503_u16))]
#[case::ctx400("AnthropicContextManagementError", Some(400_u16), Some(400_u16))]
#[case::ctx500("AnthropicContextManagementError", Some(500_u16), Some(500_u16))]
#[case::unknown("MysteryError", None, None)]
#[tokio::test]
async fn messages_call_failure_classes(
    #[case] class: &str,
    #[case] status: Option<u16>,
    #[case] expected_status: Option<u16>,
) {
    let expected_name = if class == "AnthropicContextManagementError" {
        if status == Some(400_u16) {
            "BadRequestError"
        } else {
            "InternalServerError"
        }
    } else if class == "MysteryError" {
        "Exception"
    } else {
        class
    };
    let fake = FakeDispatcher::new();
    let failure = MessagesFailure {
        class: class.to_owned(),
        message: String::from("failed"),
        status,
        model: Some(String::from("claude")),
        provider: Some(String::from("anthropic")),
    };
    *lock(&fake.outcome) = Some(Err(failure));
    let adapter = call_adapter(Arc::<FakeDispatcher>::clone(&fake));
    let error = MessagesCall::call(&adapter, native_input(IndexMap::new()))
        .await
        .err()
        .unwrap()
        .class();
    assert!(class_name(&error) == expected_name && class_status(&error) == expected_status);
}
#[tokio::test]
async fn prompt_rejects_non_boolean_deployment_selector() {
    let gateway = messages_completion(two_deployments());
    let mut request = chat_request("chat");
    request.insert(String::from("prompt_id"), json("\"greeting\""));
    request.insert(String::from("specific_deployment"), json("\"yes\""));
    let scope = AttemptScope::default();
    let error = gateway
        .parts
        .prompts
        .factory(PromptCalls(&gateway, &scope), request)
        .await
        .err()
        .unwrap();
    assert_eq!(class_name(&error.class), "BadRequestError");
    assert_eq!(class_status(&error.class), Some(400));
    assert!(class_message(&error.class) == "specific_deployment must be a boolean");
}
fn upstream_error() -> GenericError {
    GenericError::from(PassthroughCallError::UpstreamStatus {
        status: 429,
        headers: vec![(String::from("retry-after"), String::from("3"))],
        body: bytes::Bytes::from_static(b"slow"),
    })
}
#[test]
fn fallback_keeps_upstream_status() {
    let mapped = router_from_generic(upstream_error());
    let mut errors = WalkErrors::default();
    let retry = errors.record(upstream_error());
    assert_eq!(retry.response_headers, mapped.response_headers);
    assert!(class_status(&mapped.class).is_none() && class_name(&mapped.class) == "Exception");
    let headers = mapped.response_headers.as_deref().unwrap();
    assert_eq!(headers.get("retry-after"), Some("3"));
    let routing = router_from_generic(GenericError::from(PassthroughCallError::Routing {
        status: 418,
        message: String::from("refused"),
    }));
    assert!(class_name(&routing.class) == "APIError" && class_status(&routing.class) == Some(418));
}
struct OverBudget(BudgetWindows);
impl ProviderLookup for OverBudget {
    fn lookup(&self, deployments: &[DeploymentSpec]) -> Vec<Option<String>> {
        vec![Some(String::from("openai")); deployments.len()]
    }
}
#[async_trait]
impl SpendRedis for OverBudget {
    async fn read_spends(&self, keys: &[String]) -> SpendRead {
        SpendRead::Values(
            keys.iter()
                .map(|key| (key.clone(), Some(Decimal::ONE)))
                .collect(),
        )
    }
}
impl RouteServices for OverBudget {
    fn routing_budgets(&self) -> Option<BudgetStage<'_>> {
        Some(BudgetStage {
            filter: Filter {
                windows: &self.0,
                cache: self,
                providers: self,
                observer: None,
            },
            position: BudgetPosition::AfterAffinity,
        })
    }
}
#[tokio::test]
async fn blocking_selection_skips_an_exhausted_provider_budget() {
    let routing = routed(
        two_deployments(),
        OverBudget(BudgetWindows::new(
            Some(IndexMap::from([(
                String::from("openai"),
                ProviderBudget {
                    budget_limit: Some(Decimal::ONE),
                    period: Some(BudgetPeriod {
                        spec: String::from("1d"),
                        seconds: Duration::from_hours(24),
                    }),
                },
            )])),
            None,
            &[],
        )),
    );
    let request = weighted_request("chat", Some(weights_json(&[("chat", "dep-a")])));
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let blocking = routing.select_sync(&selection).await.unwrap();
    assert_eq!(blocking.model_info.get("id"), Some(&text("dep-a")));
    let asynchronous = routing.select(&selection).await.unwrap_err();
    assert!(asynchronous.to_string() == "No deployments available - crossed budget");
}
async fn failed_attempts(chain: &str) -> (GenericError, Arc<PlannedAttempt>) {
    let adapter = generic_fallbacks(Arc::new(with_backup()));
    let attempt = PlannedAttempt::new();
    let errors = ["primary down", "primary down", "backup down", "backup down"];
    lock(&attempt.outcomes)
        .extend(errors.map(|message| Err(GenericError::from(server_error(message)))));
    let run = Box::new(fallback_run(chat_request("chat"), chain));
    let handed = Arc::clone(&attempt);
    (adapter.run(run, handed).await.err().unwrap(), attempt)
}
#[tokio::test]
async fn plain_error_keeps_retry_stamps() {
    let (error, _) = failed_attempts("null").await;
    let FailureCause::Class(ErrorClass::InternalServer(details)) = failure_cause(error) else {
        panic!("the internal server error survives the walk");
    };
    assert!(details.max_retries == Some(1_u32) && details.num_retries == Some(1_u32));
}
#[tokio::test]
async fn ordinary_class_failure_keeps_primary_error() {
    let (error, attempt) = failed_attempts(r#"[{"chat":["backup"]}]"#).await;
    assert!(request_tags(&lock(&attempt.seen)).contains("backup:0"));
    let message = class_message(&router_from_generic(error).class);
    assert_eq!(message, "primary down");
}
fn parameter_error(tag: &str) -> GenericError {
    let mut error = support::bad_request("same failure");
    if let ErrorClass::BadRequest(details) = &mut error {
        details.body_param = Some(format!("{tag}_param"));
        details.body_code = Some(format!("{tag}_code"));
    }
    GenericError::from(error)
}
#[tokio::test]
async fn parameterized_fallback_keeps_primary_fields_and_retry_counters() {
    let mut adapter = generic_fallbacks(Arc::new(two_deployments()));
    let policy: RetryPolicy = serde_json::from_str(r#"{"BadRequestErrorRetries":1}"#).unwrap();
    Arc::get_mut(&mut adapter.config).unwrap().policies.global = Some(policy);
    let attempt = PlannedAttempt::new();
    let errors = ["primary", "primary", "backup"].map(parameter_error);
    lock(&attempt.outcomes).extend(errors.map(Err));
    let handed = Arc::clone(&attempt);
    let chain = r#"[{"model":"chat","api_key":"sk-other","num_retries":0}]"#;
    let run = fallback_run(chat_request("chat"), chain);
    let error = adapter.run(Box::new(run), handed).await.err().unwrap();
    let seen = lock(&attempt.seen);
    assert_eq!(seen.len(), 3_usize);
    assert_eq!(seen[2].get("api_key"), Some(&text("sk-other")));
    let FailureCause::Class(ErrorClass::BadRequest(details)) = failure_cause(error) else {
        panic!("the bad request error survives the walk");
    };
    assert_eq!(details.message, "same failure");
    assert_eq!(details.body_param.as_deref(), Some("primary_param"));
    assert_eq!(details.body_code.as_deref(), Some("primary_code"));
    assert!(details.max_retries == Some(1_u32) && details.num_retries == Some(1_u32));
}
#[derive(Default)]
struct Live(AtomicUsize, AtomicUsize);
struct TrackedBody(Vec<u8>, Arc<Live>);
impl AsRef<[u8]> for TrackedBody {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}
impl Drop for TrackedBody {
    fn drop(&mut self) {
        self.1.0.fetch_sub(1, Ordering::SeqCst);
    }
}
fn tracked_upstream(byte: u8, live: &Arc<Live>) -> GenericError {
    let count = live.0.fetch_add(1, Ordering::SeqCst).saturating_add(1);
    live.1.fetch_max(count, Ordering::SeqCst);
    let body = TrackedBody(vec![byte; 0x0001_0000], Arc::clone(live));
    GenericError::from(PassthroughCallError::UpstreamStatus {
        status: 429,
        headers: vec![
            (String::from("x-detail"), format!("{byte:08192}")),
            (String::from("retry-after"), "invalid".repeat(16_384_usize)),
        ],
        body: bytes::Bytes::from_owner(body),
    })
}
fn distinct_targets(count: usize, first: &str, extra: &str) -> String {
    let entries: Vec<String> = (0_usize..count)
        .map(|index| {
            let fields = if index == 0 { first } else { extra };
            format!(r#"{{"model":"backup-{index}","padding":"{index:01024}"{fields}}}"#)
        })
        .collect();
    format!("[{}]", entries.join(","))
}
#[derive(Default)]
struct TrackedWalk {
    bodies: Arc<Live>,
    calls: AtomicUsize,
    baseline: Mutex<Option<usize>>,
    peak_growth: AtomicUsize,
}
#[async_trait]
impl GenericAttempt for TrackedWalk {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        let backup = request.get("model") != Some(&text("chat"));
        let messages = request.get("messages").unwrap();
        assert!(request.contains_key("tools"));
        if backup {
            assert!(serde_json::to_string(messages).unwrap().len() >= 0x0002_0000_usize);
            let group = Json::Text("x".repeat(0x0002_0000));
            let metadata = &request["metadata"];
            assert!(matches!(metadata, Json::Object(map) if map["original_model_group"] == group));
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        let now = FALLBACK_ALLOCATOR.stats();
        let live = now.bytes_allocated.saturating_sub(now.bytes_deallocated);
        let baseline = *lock(&self.baseline).get_or_insert(live);
        self.peak_growth
            .fetch_max(live.saturating_sub(baseline), Ordering::SeqCst);
        Err(tracked_upstream(u8::from(backup), &self.bodies))
    }
}
fn wide_run(wildcard: bool) -> Box<FallbackRun> {
    let padding = "x".repeat(0x0002_0000);
    let metadata = format!(r#","metadata":{{"original_model_group":"{padding}"}}"#);
    let first = format!(r#"{metadata},"messages":[{{"role":"user","content":"{padding}"}}]"#);
    let mut targets = distinct_targets(64, &first, "");
    if wildcard {
        targets = format!(r#"[{{"*":{targets}}}]"#);
    }
    let mut run = fallback_run(chat_request("chat"), &targets);
    let tools = Json::List(vec![Json::Text(padding)]);
    run.request.insert(String::from("tools"), tools);
    run.request
        .insert(String::from("fallbacks"), run.fallbacks.clone());
    let history = (0_u8..128).map(|key| Json::Text(format!("{key:01024}")));
    let stamp = Json::List(history.collect());
    run.request.insert(String::from(ATTEMPTED_TARGETS), stamp);
    Box::new(run)
}
#[rstest]
#[case::client(false)]
#[case::wildcard(true)]
#[tokio::test]
async fn wide_chain_drops_completed_siblings(#[case] wildcard: bool) {
    let mut adapter = generic_fallbacks(Arc::new(two_deployments()));
    let config = Arc::get_mut(&mut adapter.config).unwrap();
    config.num_retries = 0;
    config.max_fallbacks = 10_000;
    let handler = Arc::new(TrackedWalk::default());
    let attempt = Arc::clone(&handler);
    let outcome = adapter.run(wide_run(wildcard), attempt).await;
    let error = outcome.err().unwrap();
    assert_eq!(handler.calls.load(Ordering::SeqCst), 65_usize);
    // Compare dispatches to exclude the fixed catalog and chain setup from the walk's growth.
    assert!(handler.peak_growth.load(Ordering::SeqCst) < 0x0020_0000_usize);
    assert!(handler.bodies.1.load(Ordering::SeqCst) <= 2_usize);
    assert_eq!(handler.bodies.0.load(Ordering::SeqCst), 1_usize);
    let FailureCause::Passthrough(PassthroughCallError::UpstreamStatus {
        status,
        headers,
        body,
    }) = failure_cause(error)
    else {
        panic!("the primary upstream failure survives the walk");
    };
    let detail = headers.iter().find(|pair| pair.0 == "x-detail").unwrap();
    assert!(status == 429_u16 && body.iter().all(|byte| *byte == 0_u8));
    assert!(detail.1.len() == 8192_usize && detail.1.ends_with('0'));
}
struct SkipChecks;
#[async_trait]
impl FallbackAccessCheck for SkipChecks {
    async fn authorized(&self, _: &str, _: &HopCheck<'_>) -> bool {
        panic!("same group needs no access check")
    }
}
#[async_trait]
impl FallbackBudgetCheck for SkipChecks {
    async fn within_budget(&self, _: &str, _: &HopCheck<'_>) -> bool {
        panic!("same group needs no budget check")
    }
}
async fn measured_walk(count: usize, skip: bool) -> usize {
    let mut adapter = generic_fallbacks(Arc::new(two_deployments()));
    let attempt = PlannedAttempt::new();
    let mut run = fallback_run(chat_request("chat"), "null");
    if skip {
        let config = Arc::get_mut(&mut adapter.config).unwrap();
        config.num_retries = 0;
        config.max_fallbacks = 1;
        config.access = Some(Arc::new(SkipChecks));
        config.budget = Some(Arc::new(SkipChecks));
        run.fallbacks = Json::List(vec![json(r#"{"model":"chat"}"#); count]);
        run.request
            .insert(String::from("fallbacks"), run.fallbacks.clone());
    } else {
        lock(&attempt.outcomes).push_back(Ok(GenericOutcome::Json(text("primary"))));
        let mock = r#","mock_testing_fallbacks":true"#;
        run.fallbacks = json(&distinct_targets(count, mock, mock));
    }
    let handed = Arc::clone(&attempt);
    let allocations = Region::new(FALLBACK_ALLOCATOR);
    let result = adapter.run(Box::new(run), handed).await;
    let bytes = allocations.change().bytes_allocated;
    if skip {
        assert!(result.is_err());
    } else {
        assert!(matches!(result.unwrap(), GenericOutcome::Json(body) if body == text("primary")));
    }
    let seen = lock(&attempt.seen);
    assert!(seen.len() == 1_usize && seen[0].get("model") == Some(&text("chat")));
    bytes
}
#[tokio::test]
async fn same_group_allocations() {
    let baseline = measured_walk(1, true).await;
    let large = measured_walk(512, true).await;
    assert!(large.saturating_sub(baseline) < 0x0080_0000_usize);
}
#[tokio::test]
async fn successful_primary_skips_large_mock_fallback_list() {
    let baseline = measured_walk(0, false).await;
    let large = measured_walk(512, false).await;
    assert!(large.saturating_sub(baseline) < 0x0200_0000_usize);
}
fn ordered_backup_adapter(reads: &Arc<AtomicUsize>) -> GenericFallbacksAdapter {
    let entries = vec![
        ordered(entry("chat", "dep-a", "openai/gpt-4o"), 1_u8),
        ordered(entry("chat", "dep-b", "openai/gpt-4o-mini"), 2_u8),
        ordered(entry("backup", "dep-c", "openai/gpt-4.1"), 1_u8),
        ordered(entry("backup", "dep-d", "openai/gpt-4.1-mini"), 2_u8),
    ];
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    let mut adapter = generic_fallbacks(Arc::new(router));
    let config = Arc::get_mut(&mut adapter.config).unwrap();
    config.max_fallbacks = 5_i64;
    config.services = Arc::new(CoolingAfter(Arc::clone(reads)));
    adapter
}
#[tokio::test]
async fn mocked_ordered_backup_propagates_next_order_failure() {
    let reads = Arc::new(AtomicUsize::new(0));
    let adapter = ordered_backup_adapter(&reads);
    let chain = r#"[{"chat":[{"model":"backup","mock_testing_fallbacks":true,"num_retries":1}]}]"#;
    let run = fallback_run(chat_request("chat"), chain);
    let (error, attempt) = scripted(&adapter, ORDERED, run).await;
    assert!(request_tags(&lock(&attempt.1)) == "chat:0,chat:0,chat:2,chat:2,backup:2,backup:2");
    assert_upstream_failure(error, 503_u16, b"next order down");
    assert_eq!(reads.load(Ordering::Relaxed), 6_usize);
}
