#![cfg(test)]

mod adapter_cases;
mod applied;
mod messages_cases;
mod pure_cases;
mod support;

use std::sync::{Arc, Mutex};

use betterlite_config::sections::fallback_plans;
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::passthrough_call::{
    PassthroughBody, PassthroughCallError, PassthroughReply,
};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_router::static_eligibility::optional::DeploymentPreCallCheck;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{
    AttemptScope, PromptCalls, SyncAnswer, SyncAttempt,
};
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

use self::support::{
    Absent, FakeDispatcher, NO_ROUTER, OverLimit, PlannedAttempt, Refusing, ScriptedSync,
    StaticMessagesSource, chat_request, deployments_config, fallback_run, fallbacks_config,
    first_deployment, forward_call, generic_fallbacks, json, lock, messages_attempt, mock_result,
    native_input, stream_result, two_deployments, with_backup,
};
use crate::call_ports::MessagesDispatcher;
use crate::call_ports::controls::FallbackControlsAdapter;
use crate::call_ports::deployments::GenericDeploymentsAdapter;
use crate::call_ports::endpoints::EndpointModelsAdapter;
use crate::call_ports::errors::{router_from_generic, router_from_generic_ref, same_failure};
use crate::call_ports::fallbacks::BlockingFallbacksAdapter;
use crate::call_ports::fallbacks::GenericFallbacksAdapter;
use crate::call_ports::messages_call::MessagesCallAdapter;
use crate::call_ports::messages_entry::MessagesEntryAdapter;
use crate::call_ports::pre_call::{PreCallChecksAdapter, PreCallConfig};
use crate::call_ports::providers::GenericProvidersAdapter;
use crate::call_ports::refusal::{RefusalChecksAdapter, RefusalConfig};
use crate::completion_ports::prompts::UnmanagedPrompts;
use crate::completion_ports::tests::support::{Target, Walks, completion};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

fn messages_generic(
    router: Arc<ProxyRouter>,
    source: Arc<dyn RouterSource>,
    dispatcher: Arc<dyn MessagesDispatcher>,
) -> RouterGeneric {
    let completion = messages_completion(router);
    RouterGeneric::new(
        RouterGenericParts {
            completion,
            fallbacks: Arc::new(GenericFallbacksAdapter {
                source: Arc::clone(&source),
                config: fallbacks_config(),
            }),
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
            refusal: Arc::new(RefusalChecksAdapter {
                source: Arc::clone(&source),
                config: Arc::new(RefusalConfig::default()),
            }),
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
fn chain(source: &str) -> Vec<FallbackChainEntry> {
    match serde_json::from_str(source) {
        Ok(entries) => entries,
        Err(error) => panic!("invalid fallback chain: {error}"),
    }
}
fn policy_settings(source: &str) -> fallback_plans::Settings {
    fallback_plans::Settings {
        fallbacks: Vec::new(),
        context_window_fallbacks: Vec::new(),
        content_policy_fallbacks: chain(source),
        max_fallbacks: 5,
        expose_router_debug_in_errors: false,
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
const REFUSAL: &str = r#"{"stop_reason":"refusal","stop_details":{"category":"hate"}}"#;

#[test]
fn refusal_needs_policy_fallback() {
    let configured = RefusalChecksAdapter {
        source: Arc::new(with_backup()),
        config: Arc::new(RefusalConfig {
            settings: policy_settings(r#"[{"chat":["backup"]}]"#),
        }),
    };
    let answer = json(REFUSAL);
    assert!(configured.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
    let empty = RefusalChecksAdapter {
        source: Arc::new(with_backup()),
        config: Arc::new(RefusalConfig::default()),
    };
    assert!(!empty.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
    assert!(!configured.raises("chat_completion", "chat", &answer, &RequestMap::new()));
    let ordinary = json(r#"{"stop_reason":"end_turn"}"#);
    assert!(!configured.raises("anthropic_messages", "chat", &ordinary, &RequestMap::new()));
    let disabled = RequestMap::from([(String::from("disable_fallbacks"), Json::Bool(true))]);
    assert!(!configured.raises("anthropic_messages", "chat", &answer, &disabled));
    let absent = RefusalChecksAdapter {
        source: Arc::new(Absent),
        config: Arc::new(RefusalConfig {
            settings: policy_settings(r#"[{"chat":["backup"]}]"#),
        }),
    };
    assert!(!absent.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
}
#[test]
fn refusal_reads_request_chains() {
    let adapter = RefusalChecksAdapter {
        source: Arc::new(with_backup()),
        config: Arc::new(RefusalConfig::default()),
    };
    let answer = json(REFUSAL);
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
        Json::List(vec![
            Json::Text(String::from("chat")),
            Json::Text(String::from("backup")),
        ]),
    )]);
    assert!(!adapter.raises("anthropic_messages", "chat", &answer, &attempted));
    let ordinary = RefusalChecksAdapter {
        source: Arc::new(with_backup()),
        config: Arc::new(RefusalConfig {
            settings: fallback_settings(r#"[{"chat":["backup"]}]"#, &[]),
        }),
    };
    assert!(ordinary.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
    let wildcard = RefusalChecksAdapter {
        source: Arc::new(with_backup()),
        config: Arc::new(RefusalConfig {
            settings: fallback_settings(r#"[{"*":["backup"]}]"#, &[]),
        }),
    };
    assert!(wildcard.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
}
#[test]
fn refusal_wildcard_default() {
    let adapter = RefusalChecksAdapter {
        source: Arc::new(with_backup()),
        config: Arc::new(RefusalConfig {
            settings: fallback_settings(r#"[{"*":[]}]"#, &[]),
        }),
    };
    let answer = json(REFUSAL);
    assert!(adapter.raises("anthropic_messages", "chat", &answer, &RequestMap::new()));
}
#[test]
fn endpoint_rewrites_model() {
    let adapter = EndpointModelsAdapter {
        source: Arc::new(two_deployments()),
    };
    assert_eq!(
        adapter.rewrite(
            "/v1/chat/completions",
            "chat",
            "cohere/command-r",
            &RequestMap::new()
        ),
        "/v1/command-r/completions"
    );
    assert_eq!(
        adapter.rewrite(
            "/v1/model/chat/invoke",
            "chat",
            "cohere/command-r",
            &RequestMap::new()
        ),
        "/v1/model/command-r/invoke"
    );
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
    assert_eq!(
        adapter.rewrite("", "chat", "cohere/command-r", &RequestMap::new()),
        ""
    );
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
    assert_eq!(
        seen.first().and_then(|item| item.get("model")),
        Some(&Json::Text(String::from("chat")))
    );
    let target = Json::Text(String::from("openai/gpt-4o-mini"));
    assert_eq!(
        seen.last().and_then(|item| item.get("model")),
        Some(&target)
    );
    let SyncAnswer::Response(body) = answer else {
        panic!("expected a response answer");
    };
    let Json::Object(fields) = *body else {
        panic!("expected an object answer");
    };
    assert_eq!(fields.get("model"), Some(&target));
}
#[tokio::test]
async fn generic_fallback_preserves_bytes() {
    let adapter = GenericFallbacksAdapter {
        source: Arc::new(two_deployments()),
        config: fallbacks_config(),
    };
    let attempt = PlannedAttempt::new();
    let payload = vec![0_u8, 1_u8, 255_u8];
    lock(&attempt.outcomes).push_back(Ok(GenericOutcome::Bytes(payload.clone())));
    let answer = GenericFallbacks::run(
        &adapter,
        Box::new(fallback_run(chat_request("chat"), "null")),
        attempt,
    )
    .await
    .unwrap();
    let GenericOutcome::Bytes(bytes) = answer else {
        panic!("expected a byte answer");
    };
    assert_eq!(bytes, payload);
}
#[tokio::test]
async fn generic_fallback_preserves_http() {
    let adapter = GenericFallbacksAdapter {
        source: Arc::new(two_deployments()),
        config: fallbacks_config(),
    };
    let attempt = PlannedAttempt::new();
    let reply = PassthroughReply {
        status: 201,
        headers: vec![(String::from("x-test"), String::from("kept"))],
        body: PassthroughBody::Full(Box::new(bytes::Bytes::from_static(b"raw"))),
    };
    lock(&attempt.outcomes).push_back(Ok(GenericOutcome::Http(reply)));
    let answer = GenericFallbacks::run(
        &adapter,
        Box::new(fallback_run(chat_request("chat"), "null")),
        attempt,
    )
    .await
    .unwrap();
    let GenericOutcome::Http(received) = answer else {
        panic!("expected an HTTP answer");
    };
    assert_eq!(received.status, 201);
    assert_eq!(
        received.headers,
        vec![(String::from("x-test"), String::from("kept"))]
    );
    let PassthroughBody::Full(body) = received.body else {
        panic!("expected a full HTTP body");
    };
    assert_eq!(*body, bytes::Bytes::from_static(b"raw"));
}
#[tokio::test]
async fn generic_fallback_preserves_json_list() {
    let adapter = GenericFallbacksAdapter {
        source: Arc::new(two_deployments()),
        config: fallbacks_config(),
    };
    let attempt = PlannedAttempt::new();
    let payload = Json::List(vec![Json::Text(String::from("kept")), Json::Bool(true)]);
    lock(&attempt.outcomes).push_back(Ok(GenericOutcome::Json(payload.clone())));
    let answer = GenericFallbacks::run(
        &adapter,
        Box::new(fallback_run(chat_request("chat"), "null")),
        attempt,
    )
    .await
    .unwrap();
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
    let adapter = PreCallChecksAdapter {
        source: Arc::new(two_deployments()),
        config: Arc::new(PreCallConfig {
            checks: vec![check],
        }),
    };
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
    let refused = PreCallChecksAdapter {
        source: Arc::new(two_deployments()),
        config: Arc::new(PreCallConfig {
            checks: vec![refusing],
        }),
    };
    let failure = PreCallChecksPort::check(&refused, &deployment, &RequestMap::new()).unwrap_err();
    assert_eq!(failure.to_string(), "the deployment refused the request");
    assert_eq!(class_name(&failure.class), "Exception");
    let clear = PreCallChecksAdapter {
        source: Arc::new(two_deployments()),
        config: Arc::new(PreCallConfig::default()),
    };
    PreCallChecksPort::check(&clear, &deployment, &RequestMap::new()).unwrap();
}

#[tokio::test]
async fn messages_adapter_fixed_answer() {
    let fake = FakeDispatcher::new();
    let body = json(r#"{"id":"msg_fixed","type":"message"}"#);
    let result =
        MessagesNativeCallResult::Native(Box::new(MessagesEntryResult::Response(body.clone())));
    *lock(&fake.outcome) = Some(Ok(result));
    let dispatcher: Arc<dyn MessagesDispatcher> = Arc::<FakeDispatcher>::clone(&fake);
    let adapter = MessagesCallAdapter {
        source: Arc::new(two_deployments()),
        dispatcher,
    };
    let forwarded = IndexMap::from([
        (String::from("is_async"), Json::Bool(true)),
        (String::from("keep"), Json::Text(String::from("ok"))),
    ]);
    let called = MessagesCall::call(&adapter, native_input(forwarded))
        .await
        .unwrap();
    let MessagesEntryResult::Response(answer) = called.answer else {
        panic!("expected a native response");
    };
    assert_eq!(answer, body);
    assert_eq!(called.source.hidden_params(), HiddenParams::new());
    assert!(!called.source.has_buffered_provider_output());
    assert_eq!(called.source.chunks(), None);
    assert_eq!(called.source.messages(), None);
    assert_eq!(called.source.model(), None);
    let seen = lock(&fake.seen).take().unwrap();
    assert!(!seen.forwarded.contains_key("is_async"));
    assert_eq!(
        seen.forwarded.get("keep"),
        Some(&Json::Text(String::from("ok")))
    );
    let request = seen.request.unwrap();
    assert_eq!(request.model, "claude");
}

#[tokio::test]
async fn messages_entry_wraps_midstream_fallback() {
    let router = with_backup();
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let fake = FakeDispatcher::new();
    lock(&fake.outcomes).push_back(Ok(support::failing_stream_result()));
    lock(&fake.outcomes).push_back(Ok(stream_result(b"event: backup\n\n".to_vec())));
    let dispatcher: Arc<dyn MessagesDispatcher> = Arc::<FakeDispatcher>::clone(&fake);
    let generic = messages_generic(Arc::clone(&router), source, dispatcher);
    let request = RequestMap::from([
        (String::from("model"), Json::Text(String::from("chat"))),
        (
            String::from("messages"),
            Json::List(vec![support::message("hi")]),
        ),
        (String::from("stream"), Json::Bool(true)),
        (String::from("fallbacks"), json(r#"[{"chat":["backup"]}]"#)),
    ]);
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
    assert_eq!(
        stream.next_chunk().await.unwrap(),
        Some(b"event: backup\n\n".to_vec())
    );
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
    let fallback_error = GenericFallbacks::run(
        &generic_fallbacks(Arc::new(Absent)),
        Box::new(fallback_run(chat_request("chat"), "null")),
        plain_attempt,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(
        class_message(&router_from_generic(fallback_error).class),
        NO_ROUTER
    );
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
    let pre_call = PreCallChecksAdapter {
        source: Arc::new(Absent),
        config: Arc::new(PreCallConfig::default()),
    };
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
    assert_eq!(
        class_message(&router_from_generic(attempt_error).class),
        NO_ROUTER
    );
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
    let params = JsonObject::from([(
        String::from("model"),
        Json::Text(String::from("openai/gpt-4o")),
    )]);
    assert_eq!(
        GenericProviders::provider(
            &GenericProvidersAdapter {
                source: Arc::new(Absent),
            },
            &params
        ),
        None
    );
    let refusal = RefusalChecksAdapter {
        source: Arc::new(Absent),
        config: Arc::new(RefusalConfig::default()),
    };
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
    let dispatcher: Arc<dyn MessagesDispatcher> = Arc::<FakeDispatcher>::clone(&fake);
    let adapter = MessagesCallAdapter {
        source: Arc::new(two_deployments()),
        dispatcher,
    };
    let called = MessagesCall::call(&adapter, native_input(IndexMap::new()))
        .await
        .unwrap();
    let MessagesEntryResult::Response(body) = called.answer else {
        panic!("expected a mock response");
    };
    let Json::Object(fields) = body else {
        panic!("expected a mock message object");
    };
    assert_eq!(
        fields.get("id"),
        Some(&Json::Text(String::from("msg_013Zva2CMHLNnXjNJJKqJ2EF")))
    );
    let Some(Json::List(content)) = fields.get("content") else {
        panic!("expected mock content");
    };
    let Json::Object(block) = &content[0] else {
        panic!("expected a content block");
    };
    assert_eq!(block.get("text"), Some(&Json::Text(String::from("fixed"))));
    assert!(called.source.hidden_params().is_empty());
    assert!(!called.source.has_buffered_provider_output());
    assert!(called.source.chunks().is_none());
    assert!(called.source.messages().is_none());
    assert!(called.source.model().is_none());
}

#[tokio::test]
async fn messages_call_stream_answer() {
    let hidden = JsonObject::from([(
        String::from("llm_provider-test"),
        Json::Text(String::from("seen")),
    )]);
    let source = Arc::new(StaticMessagesSource {
        hidden: hidden.clone(),
        buffered: true,
        chunk_list: Some(vec![json(r#"{"chunk":true}"#)]),
        message_list: Some(vec![json(r#"{"message":true}"#)]),
        model_name: Some(String::from("provider-model")),
    });
    let fake = FakeDispatcher::with_source(source);
    *lock(&fake.outcome) = Some(Ok(stream_result(b"frame".to_vec())));
    let dispatcher: Arc<dyn MessagesDispatcher> = Arc::<FakeDispatcher>::clone(&fake);
    let adapter = MessagesCallAdapter {
        source: Arc::new(two_deployments()),
        dispatcher: Arc::clone(&dispatcher),
    };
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
    assert_eq!(
        called.source.chunks(),
        Some(vec![json(r#"{"chunk":true}"#)])
    );
    assert_eq!(
        called.source.messages(),
        Some(vec![json(r#"{"message":true}"#)])
    );
    assert_eq!(called.source.model().as_deref(), Some("provider-model"));
}

#[tokio::test]
async fn messages_call_missing_native_answer() {
    let fake = FakeDispatcher::new();
    *lock(&fake.outcome) = Some(Ok(MessagesNativeCallResult::Native(Box::new(
        MessagesEntryResult::None,
    ))));
    let dispatcher: Arc<dyn MessagesDispatcher> = Arc::<FakeDispatcher>::clone(&fake);
    let adapter = MessagesCallAdapter {
        source: Arc::new(two_deployments()),
        dispatcher,
    };
    let absent_answer = MessagesCall::call(&adapter, native_input(IndexMap::new()))
        .await
        .err()
        .unwrap()
        .class();
    assert_eq!(
        class_message(&absent_answer),
        "the anthropic messages call answered with no response"
    );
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
    let dispatcher: Arc<dyn MessagesDispatcher> = Arc::<FakeDispatcher>::clone(&fake);
    let adapter = MessagesCallAdapter {
        source: Arc::new(two_deployments()),
        dispatcher,
    };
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
    let dispatcher: Arc<dyn MessagesDispatcher> = Arc::<FakeDispatcher>::clone(&fake);
    let adapter = MessagesCallAdapter {
        source: Arc::new(two_deployments()),
        dispatcher,
    };
    let error = MessagesCall::call(&adapter, native_input(IndexMap::new()))
        .await
        .err()
        .unwrap()
        .class();
    assert_eq!(class_name(&error), "NotFoundError");
    assert_eq!(class_status(&error), Some(404));
    assert_eq!(class_message(&error), "REDACTED failed");
    let metadata = error.metadata();
    assert_eq!(metadata.model.as_deref(), Some("claude"));
    assert_eq!(metadata.provider.as_deref(), Some("anthropic"));
}

#[rstest]
#[case::authentication(
    "AuthenticationError",
    Some(418_u16),
    "AuthenticationError",
    Some(418_u16)
)]
#[case::not_found("NotFoundError", None, "NotFoundError", Some(404_u16))]
#[case::permission("PermissionDeniedError", None, "PermissionDeniedError", Some(403_u16))]
#[case::bad_request("BadRequestError", None, "BadRequestError", Some(400_u16))]
#[case::unprocessable(
    "UnprocessableEntityError",
    None,
    "UnprocessableEntityError",
    Some(422_u16)
)]
#[case::context_window(
    "ContextWindowExceededError",
    None,
    "ContextWindowExceededError",
    Some(400_u16)
)]
#[case::content_policy(
    "ContentPolicyViolationError",
    None,
    "ContentPolicyViolationError",
    Some(400_u16)
)]
#[case::unavailable(
    "ServiceUnavailableError",
    None,
    "ServiceUnavailableError",
    Some(503_u16)
)]
#[case::bad_gateway("BadGatewayError", None, "BadGatewayError", Some(502_u16))]
#[case::internal("InternalServerError", None, "InternalServerError", Some(500_u16))]
#[case::connection("APIConnectionError", None, "APIConnectionError", Some(500_u16))]
#[case::response_validation(
    "APIResponseValidationError",
    None,
    "APIResponseValidationError",
    Some(500_u16)
)]
#[case::unsupported_params(
    "UnsupportedParamsError",
    None,
    "UnsupportedParamsError",
    Some(400_u16)
)]
#[case::timeout_default("Timeout", None, "Timeout", Some(408_u16))]
#[case::timeout_status("Timeout", Some(504_u16), "Timeout", Some(504_u16))]
#[case::rate_limit("RateLimitError", None, "RateLimitError", Some(429_u16))]
#[case::api_default("APIError", None, "APIError", Some(500_u16))]
#[case::api_status("APIError", Some(418_u16), "APIError", Some(418_u16))]
#[case::budget("BudgetExceededError", None, "BudgetExceededError", Some(422_u16))]
#[case::schema(
    "JSONSchemaValidationError",
    None,
    "JSONSchemaValidationError",
    Some(500_u16)
)]
#[case::guardrail_default(
    "GuardrailRaisedException",
    None,
    "GuardrailRaisedException",
    Some(400_u16)
)]
#[case::guardrail_status(
    "GuardrailRaisedException",
    Some(451_u16),
    "GuardrailRaisedException",
    Some(451_u16)
)]
#[case::midstream(
    "MidStreamFallbackError",
    None,
    "MidStreamFallbackError",
    Some(503_u16)
)]
#[case::context_refused(
    "AnthropicContextManagementError",
    Some(400_u16),
    "BadRequestError",
    Some(400_u16)
)]
#[case::context_failed(
    "AnthropicContextManagementError",
    Some(500_u16),
    "InternalServerError",
    Some(500_u16)
)]
#[case::unknown("MysteryError", None, "Exception", None)]
#[tokio::test]
async fn messages_call_failure_classes(
    #[case] class: &str,
    #[case] status: Option<u16>,
    #[case] expected_name: &str,
    #[case] expected_status: Option<u16>,
) {
    let fake = FakeDispatcher::new();
    let failure = MessagesFailure {
        class: class.to_owned(),
        message: String::from("failed"),
        status,
        model: Some(String::from("claude")),
        provider: Some(String::from("anthropic")),
    };
    *lock(&fake.outcome) = Some(Err(failure));
    let dispatcher: Arc<dyn MessagesDispatcher> = Arc::<FakeDispatcher>::clone(&fake);
    let adapter = MessagesCallAdapter {
        source: Arc::new(two_deployments()),
        dispatcher,
    };
    let error = MessagesCall::call(&adapter, native_input(IndexMap::new()))
        .await
        .err()
        .unwrap()
        .class();
    assert_eq!(class_name(&error), expected_name);
    assert_eq!(class_status(&error), expected_status);
}

#[tokio::test]
async fn prompt_rejects_non_boolean_deployment_selector() {
    let gateway = completion(
        two_deployments(),
        Arc::new(Target::default()),
        Arc::new(Walks::default()),
        Arc::new(UnmanagedPrompts),
    );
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
    assert_eq!(
        class_message(&error.class),
        "specific_deployment must be a boolean"
    );
}

fn upstream_error() -> GenericError {
    GenericError::from(PassthroughCallError::UpstreamStatus {
        status: 429,
        headers: vec![(String::from("retry-after"), String::from("3"))],
        body: bytes::Bytes::from_static(b"slow"),
    })
}

#[tokio::test]
async fn fallback_keeps_upstream_status() {
    let mapped = router_from_generic_ref(&upstream_error());
    assert_eq!(class_status(&mapped.class), Some(429));
    assert_eq!(
        mapped
            .response_headers
            .as_deref()
            .unwrap()
            .get("retry-after"),
        Some("3")
    );
    assert!(same_failure(&mapped, &mapped));
    let mut changed_status = mapped.clone();
    if let ErrorClass::Api(api) = &mut changed_status.class {
        api.status = 400;
    }
    assert!(!same_failure(&mapped, &changed_status));
    let mut changed_message = mapped.clone();
    if let ErrorClass::Api(api) = &mut changed_message.class {
        api.context.message.push('!');
    }
    assert!(!same_failure(&mapped, &changed_message));
    let mut changed_id = mapped.clone();
    changed_id.failed_deployment_id = Some(String::from("dep-a"));
    assert!(!same_failure(&mapped, &changed_id));
    let adapter = GenericFallbacksAdapter {
        source: Arc::new(two_deployments()),
        config: support::fallbacks_with_retries(0),
    };
    let attempt = PlannedAttempt::new();
    lock(&attempt.outcomes).push_back(Err(upstream_error()));
    let result = GenericFallbacks::run(
        &adapter,
        Box::new(fallback_run(chat_request("chat"), "null")),
        attempt,
    )
    .await
    .err()
    .unwrap();
    let GenericError::Failed(failed) = result else {
        panic!("the walk keeps the generic failure");
    };
    let FailureCause::Passthrough(PassthroughCallError::UpstreamStatus { status, body, .. }) =
        failed.cause
    else {
        panic!("the upstream status survives the walk");
    };
    assert_eq!(status, 429);
    assert_eq!(&*body, b"slow".as_slice());
}
