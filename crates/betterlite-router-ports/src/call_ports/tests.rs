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
use crate::call_ports::errors::{FallbackState, router_from_generic};
use crate::call_ports::fallbacks::{BlockingFallbacksAdapter, GenericFallbacksAdapter};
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
use betterlite_config::sections::fallback_plans::{self, chains::FallbackChainEntry};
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
    AttemptScope, PromptCalls, Selection, SyncAnswer, SyncAttempt,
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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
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
fn chain(source: &str) -> Vec<FallbackChainEntry> {
    match serde_json::from_str(source) {
        Ok(entries) => entries,
        Err(error) => panic!("invalid fallback chain: {error}"),
    }
}
fn fallback_settings(
    fallbacks: &str,
    content_policy: &[FallbackChainEntry],
) -> fallback_plans::Settings {
    fallback_plans::Settings {
        fallbacks: chain(fallbacks),
        context_window_fallbacks: Vec::new(),
        content_policy_fallbacks: content_policy.to_vec(),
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
    let configured = backed_refusal(fallback_settings("[]", &chain(r#"[{"chat":["backup"]}]"#)));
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
    let ordinary = backed_refusal(fallback_settings(r#"[{"chat":["backup"]}]"#, &[]));
    assert!(ordinary.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
    let wildcard = backed_refusal(fallback_settings(r#"[{"*":["backup"]}]"#, &[]));
    assert!(wildcard.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
}
#[test]
fn refusal_wildcard_default() {
    let adapter = backed_refusal(fallback_settings(r#"[{"*":[]}]"#, &[]));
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
        seen: Mutex::new(Vec::new()),
    });
    let handed: Arc<dyn SyncAttempt> = Arc::<ScriptedSync>::clone(&attempt);
    let run = fallback_run(chat_request("chat"), r#"[{"chat":["openai/gpt-4o-mini"]}]"#);
    let answer = BlockingFallbacks::run(&adapter, Box::new(run), handed)
        .await
        .unwrap();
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
async fn run_attempt(
    adapter: &GenericFallbacksAdapter,
    attempt: Arc<dyn GenericAttempt>,
) -> Result<GenericOutcome, GenericError> {
    let run = fallback_run(chat_request("chat"), "null");
    GenericFallbacks::run(adapter, Box::new(run), attempt).await
}
#[tokio::test]
async fn generic_fallback_preserves_bytes() {
    let adapter = generic_fallbacks(Arc::new(two_deployments()));
    let (attempt, payload) = (PlannedAttempt::new(), vec![0_u8, 1_u8, 255_u8]);
    lock(&attempt.outcomes).push_back(Ok(GenericOutcome::Bytes(payload.clone())));
    let answer = run_attempt(&adapter, attempt).await.unwrap();
    let GenericOutcome::Bytes(bytes) = answer else {
        panic!("expected a byte answer");
    };
    assert_eq!(bytes, payload);
}
#[tokio::test]
async fn generic_fallback_preserves_http() {
    let adapter = generic_fallbacks(Arc::new(two_deployments()));
    let attempt = PlannedAttempt::new();
    let reply = PassthroughReply {
        status: 201,
        headers: vec![(String::from("x-test"), String::from("kept"))],
        body: PassthroughBody::Full(Box::new(bytes::Bytes::from_static(b"raw"))),
    };
    lock(&attempt.outcomes).push_back(Ok(GenericOutcome::Http(reply)));
    let answer = run_attempt(&adapter, attempt).await.unwrap();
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
    let adapter = generic_fallbacks(Arc::new(two_deployments()));
    let attempt = PlannedAttempt::new();
    let payload = Json::List(vec![text("kept"), Json::Bool(true)]);
    lock(&attempt.outcomes).push_back(Ok(GenericOutcome::Json(payload.clone())));
    let answer = run_attempt(&adapter, attempt).await.unwrap();
    let GenericOutcome::Json(answer_body) = answer else {
        panic!("expected a JSON answer");
    };
    assert_eq!(answer_body, payload);
}
#[tokio::test]
async fn generic_fallback_rejects_malformed_chain() {
    let adapter = generic_fallbacks(Arc::new(two_deployments()));
    let error = GenericFallbacks::run(
        &adapter,
        Box::new(fallback_run(chat_request("chat"), r#"{"chat":"backup"}"#)),
        PlannedAttempt::new(),
    )
    .await
    .err()
    .unwrap();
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
    let update_error = GenericDeployments::update(
        &deployments,
        &deployment,
        &mut update_request,
        "generic_api_call",
    )
    .err()
    .unwrap();
    assert_eq!(update_error.to_string(), NO_ROUTER);
    let fallback_update = GenericFallbacks::update(
        &generic_fallbacks(Arc::new(Absent)),
        "chat",
        &mut update_request,
        "metadata",
    )
    .err()
    .unwrap();
    assert_eq!(fallback_update.to_string(), NO_ROUTER);
}
#[tokio::test]
async fn no_router_fallback_runs() {
    let plain_attempt: Arc<dyn GenericAttempt> = PlannedAttempt::new();
    let generic = generic_fallbacks(Arc::new(Absent));
    let fallback_error = run_attempt(&generic, plain_attempt).await.err().unwrap();
    assert!(class_message(&router_from_generic(fallback_error).class) == NO_ROUTER);
    let sync_attempt: Arc<dyn SyncAttempt> = Arc::new(ScriptedSync {
        seen: Mutex::new(Vec::new()),
    });
    let blocking = BlockingFallbacksAdapter {
        source: Arc::new(Absent),
        config: fallbacks_config(),
    };
    let blocking_error = BlockingFallbacks::run(
        &blocking,
        Box::new(fallback_run(chat_request("chat"), "null")),
        sync_attempt,
    )
    .await
    .err()
    .unwrap();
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
    let run = fallback_run(chat_request("chat"), "null");
    let mut state = FallbackState::new(&two_deployments(), &run, None, &fallbacks_config());
    let frame = state.begin(&run.request, None).unwrap();
    let retry = state.record_failed(frame, upstream_error());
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
struct Down(&'static str, Mutex<Vec<RequestMap>>);
#[async_trait]
impl GenericAttempt for Down {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        let backup = matches!(request.get("model"), Some(Json::Text(model)) if model == "backup");
        lock(&self.1).push(request);
        let message = if backup { "backup down" } else { self.0 };
        Err(GenericError::from(server_error(message)))
    }
}
#[tokio::test]
async fn plain_error_keeps_retry_stamps() {
    let adapter = generic_fallbacks(Arc::new(two_deployments()));
    let attempt: Arc<dyn GenericAttempt> = Arc::new(Down("down", Mutex::default()));
    let error = run_attempt(&adapter, attempt).await.err().unwrap();
    let FailureCause::Class(ErrorClass::InternalServer(details)) = failure_cause(error) else {
        panic!("the internal server error survives the walk");
    };
    assert!(details.max_retries == Some(1_u32) && details.num_retries == Some(1_u32));
}
#[tokio::test]
async fn ordinary_class_failure_keeps_primary_error() {
    let adapter = generic_fallbacks(Arc::new(with_backup()));
    let recorder = Arc::new(Down("primary down", Mutex::default()));
    let attempt: Arc<dyn GenericAttempt> = Arc::<Down>::clone(&recorder);
    let run = fallback_run(chat_request("chat"), r#"[{"chat":["backup"]}]"#);
    let outcome = GenericFallbacks::run(&adapter, Box::new(run), attempt).await;
    let error = outcome.err().unwrap();
    let seen = lock(&recorder.1);
    let backup = text("backup");
    assert!(seen.iter().any(|row| row.get("model") == Some(&backup)));
    let message = class_message(&router_from_generic(error).class);
    assert_eq!(message, "primary down");
}
struct Parameterized(Mutex<Vec<RequestMap>>);
#[async_trait]
impl GenericAttempt for Parameterized {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        let backup = request.get("api_key") == Some(&text("sk-other"));
        lock(&self.0).push(request);
        let mut error = support::bad_request("same failure");
        if let ErrorClass::BadRequest(details) = &mut error {
            let tag = if backup { "backup" } else { "primary" };
            details.body_param = Some(format!("{tag}_param"));
            details.body_code = Some(format!("{tag}_code"));
        }
        Err(GenericError::from(FailureCause::Class(error)))
    }
}
#[tokio::test]
async fn parameterized_fallback_keeps_primary_fields_and_retry_counters() {
    let mut adapter = generic_fallbacks(Arc::new(two_deployments()));
    let policy: RetryPolicy = serde_json::from_str(r#"{"BadRequestErrorRetries":1}"#).unwrap();
    Arc::get_mut(&mut adapter.config).unwrap().policies.global = Some(policy);
    let attempt = Arc::new(Parameterized(Mutex::default()));
    let handed: Arc<dyn GenericAttempt> = Arc::<Parameterized>::clone(&attempt);
    let chain = r#"[{"model":"chat","api_key":"sk-other","num_retries":0}]"#;
    let run = fallback_run(chat_request("chat"), chain);
    let error = GenericFallbacks::run(&adapter, Box::new(run), handed)
        .await
        .err()
        .unwrap();
    let seen = lock(&attempt.0);
    assert_eq!(seen.len(), 3_usize);
    let key = text("sk-other");
    assert!(seen.iter().any(|row| row.get("api_key") == Some(&key)));
    let FailureCause::Class(ErrorClass::BadRequest(details)) = failure_cause(error) else {
        panic!("the bad request error survives the walk");
    };
    assert_eq!(details.message, "same failure");
    assert_eq!(details.body_param.as_deref(), Some("primary_param"));
    assert_eq!(details.body_code.as_deref(), Some("primary_code"));
    assert!(details.max_retries == Some(1_u32) && details.num_retries == Some(1_u32));
}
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
        headers: vec![(String::from("x-detail"), format!("{byte:08192}"))],
        body: bytes::Bytes::from_owner(body),
    })
}
fn distinct_targets(count: usize, switch: Option<&str>) -> Json {
    let extra = switch.map_or_else(String::new, |key| format!(r#","{key}":true"#));
    let entries: Vec<String> = (0_usize..count)
        .map(|index| format!(r#"{{"model":"backup","metadata":{{"index":{index}}}{extra}}}"#))
        .collect();
    json(&format!("[{}]", entries.join(",")))
}
struct TrackedWalk(Arc<Live>, AtomicUsize);
#[async_trait]
impl GenericAttempt for TrackedWalk {
    async fn call(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        let byte = u8::from(request.get("model") != Some(&text("chat")));
        Err(tracked_upstream(byte, &self.0))
    }
}
#[tokio::test]
async fn wide_chain_drops_completed_siblings() {
    let mut adapter = generic_fallbacks(Arc::new(two_deployments()));
    Arc::get_mut(&mut adapter.config).unwrap().num_retries = 0_i64;
    Arc::get_mut(&mut adapter.config).unwrap().max_fallbacks = 10_000_i64;
    let live = Arc::new(Live(AtomicUsize::new(0), AtomicUsize::new(0)));
    let handler = Arc::new(TrackedWalk(Arc::clone(&live), AtomicUsize::new(0)));
    let attempt: Arc<dyn GenericAttempt> = Arc::<TrackedWalk>::clone(&handler);
    let mut run = fallback_run(chat_request("chat"), "null");
    run.fallbacks = distinct_targets(64_usize, None);
    let error = GenericFallbacks::run(&adapter, Box::new(run), attempt)
        .await
        .err()
        .unwrap();
    assert_eq!(handler.1.load(Ordering::SeqCst), 65_usize);
    assert!(live.1.load(Ordering::SeqCst) <= 2_usize);
    assert_eq!(live.0.load(Ordering::SeqCst), 1_usize);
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
#[tokio::test]
async fn successful_primary_skips_large_mock_fallback_list() {
    let adapter = generic_fallbacks(Arc::new(two_deployments()));
    let attempt = PlannedAttempt::new();
    lock(&attempt.outcomes).push_back(Ok(GenericOutcome::Json(text("primary"))));
    let handed: Arc<dyn GenericAttempt> = Arc::<PlannedAttempt>::clone(&attempt);
    let mut run = fallback_run(chat_request("chat"), "null");
    run.fallbacks = distinct_targets(512_usize, Some("mock_testing_fallbacks"));
    let answer = GenericFallbacks::run(&adapter, Box::new(run), handed)
        .await
        .unwrap();
    assert!(matches!(answer, GenericOutcome::Json(body) if body == text("primary")));
    let seen = lock(&attempt.seen);
    assert!(seen.len() == 1_usize && seen[0].get("model") == Some(&text("chat")));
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
type Hop = (i64, i64, Option<usize>);
fn enter(state: &mut FallbackState, model: &str, hop: Hop) -> usize {
    let mut request = chat_request(model);
    request.insert(String::from("fallback_depth"), json(&hop.0.to_string()));
    request.insert(String::from("max_fallbacks"), json(&hop.1.to_string()));
    if let Some(count) = hop.2 {
        let listed = (0..count).map(|_| text("x")).collect();
        request.insert(ATTEMPTED_TARGETS.to_owned(), Json::List(listed));
    }
    state.begin(&request, None).unwrap()
}
fn parent_for(state: &mut FallbackState, parent: Hop, child: Hop) -> usize {
    state.frames.clear();
    let index = enter(state, "chat", parent);
    let _failed = state.record_failed(index, upstream_error());
    enter(state, "backup", child)
}
#[test]
fn frames_require_strict_depth_bounds_and_stamps() {
    let run = fallback_run(chat_request("chat"), "null");
    let mut state = FallbackState::new(&two_deployments(), &run, None, &fallbacks_config());
    enter(&mut state, "chat", (0_i64, i64::MAX, None));
    let child = enter(&mut state, "backup", (1_i64, i64::MAX, None));
    let live = Arc::new(Live(AtomicUsize::new(0), AtomicUsize::new(0)));
    let retry = state.record_failed(child, tracked_upstream(7_u8, &live));
    assert!(live.0.load(Ordering::SeqCst) == 1_usize && class_status(&retry.class).is_none());
    assert!(parent_for(&mut state, (0, i64::MAX, None), (0, i64::MAX, None)) == 0_usize);
    assert!(parent_for(&mut state, (1, i64::MAX, None), (2, i64::MAX, None)) == 1_usize);
    assert!(parent_for(&mut state, (1, 1, None), (2, i64::MAX, None)) == 0_usize);
    assert!(parent_for(&mut state, (1, i64::MAX, Some(1)), (2, i64::MAX, Some(1))) == 0_usize);
    assert!(parent_for(&mut state, (1, i64::MAX, Some(1)), (2, i64::MAX, Some(2))) == 1_usize);
}
