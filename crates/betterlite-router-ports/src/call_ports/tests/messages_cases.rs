use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_config::sections::fallback_plans;
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_config::sections::weighted_failover;
use betterlite_error::error::class_message;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::chat_stream_fallback::ports::Launch;
use betterlite_router::native_stream_fallback::ports::{FallbackLauncher, FallbackResponse};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::class_name;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream};
use betterlite_sdk::router_generic::ports::{GenericAttempt, MessagesAttempt};

use super::support::{
    PlannedAttempt, ScriptedStream, bad_request, chat_request, fallbacks_config, json, lock,
    message, messages_attempt, messages_config, ordered_deployments, server_error, two_deployments,
};
use crate::call_ports::errors::router_from_generic;
use crate::call_ports::messages_attempt::{MessagesAttemptAdapter, MessagesConfig};
use crate::call_ports::messages_stream::MessagesLauncher;

const PING: &[u8] = b"event: ping\ndata: {\"type\": \"ping\"}\n\n";
const CONTROLS_KEY: &str = "_mid_stream_fallback_controls";

fn policy_messages() -> Arc<MessagesConfig> {
    let entries: Vec<FallbackChainEntry> =
        serde_json::from_str(r#"[{"chat":["backup"]}]"#).unwrap();
    Arc::new(MessagesConfig {
        fallbacks: fallbacks_config(),
        plans: fallback_plans::Settings {
            fallbacks: entries,
            context_window_fallbacks: Vec::new(),
            content_policy_fallbacks: Vec::new(),
            max_fallbacks: 5,
            expose_router_debug_in_errors: false,
        },
        weighted_failover: weighted_failover::Settings::default(),
    })
}

fn fallback_primary() -> (ScriptedStream, Arc<AtomicBool>) {
    let mut primary = ScriptedStream::default().named("primary-model");
    primary.hidden = JsonObject::from([(String::from("custom"), json("\"value\""))]);
    primary.buffered = true;
    primary.chunk_list = Some(vec![json("\"chunk\"")]);
    primary.message_list = Some(vec![json("\"message\"")]);
    lock(&primary.frames).push_back(Err(server_error("primary broke")));
    let closed = Arc::clone(&primary.closed);
    (primary, closed)
}

fn fallback_backup() -> (ScriptedStream, Arc<AtomicBool>) {
    let mut backup = ScriptedStream::default().named("backup-model");
    backup.hidden = JsonObject::from([(String::from("fallback"), json("\"hidden\""))]);
    lock(&backup.frames).push_back(Ok(PING.to_vec()));
    let closed = Arc::clone(&backup.closed);
    (backup, closed)
}

fn fallback_plain(primary: ScriptedStream, backup: ScriptedStream) -> Arc<PlannedAttempt> {
    let plain = PlannedAttempt::new();
    lock(&plain.outcomes).push_back(Ok(GenericOutcome::Stream(Box::new(primary))));
    lock(&plain.outcomes).push_back(Ok(GenericOutcome::Stream(Box::new(backup))));
    plain
}

async fn fallback_case() -> (
    Box<dyn GenericStream>,
    Arc<PlannedAttempt>,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
) {
    let adapter = MessagesAttemptAdapter {
        source: Arc::new(two_deployments()),
        config: policy_messages(),
    };
    let (primary, primary_closed) = fallback_primary();
    let (backup, backup_closed) = fallback_backup();
    let plain = fallback_plain(primary, backup);
    let plain_attempt: Arc<dyn GenericAttempt> = Arc::<PlannedAttempt>::clone(&plain);
    let request = RequestMap::from([
        (String::from("model"), json("\"chat\"")),
        (String::from("messages"), Json::List(vec![message("hi")])),
        (String::from("stream"), json("true")),
        (
            String::from(CONTROLS_KEY),
            json(r#"{"trace_marker":"kept"}"#),
        ),
    ]);
    let outcome = MessagesAttempt::attempt(&adapter, request, plain_attempt)
        .await
        .unwrap();
    let GenericOutcome::Stream(stream) = outcome else {
        panic!("expected a wrapped stream");
    };
    (stream, plain, primary_closed, backup_closed)
}

#[tokio::test]
async fn messages_attempt_raw_stream() {
    let adapter = messages_attempt(Arc::new(two_deployments()));
    let plain = PlannedAttempt::new();
    let primary = ScriptedStream::default().named("raw-model");
    lock(&primary.frames).push_back(Err(bad_request("first")));
    lock(&primary.frames).push_back(Ok(b"later".to_vec()));
    lock(&plain.outcomes).push_back(Ok(GenericOutcome::Stream(Box::new(primary))));
    let request = chat_request("chat");
    let outcome = MessagesAttempt::attempt(&adapter, request, plain)
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("expected a stream outcome");
    };
    let error = stream.next_chunk().await.unwrap_err();
    let class = router_from_generic(error).class;
    assert_eq!(class_name(&class), "BadRequestError");
    assert_eq!(class_message(&class), "first");
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"later".to_vec()));
}

#[tokio::test]
async fn messages_strips_controls() {
    let adapter = messages_attempt(Arc::new(two_deployments()));
    let plain = PlannedAttempt::new();
    let primary = ScriptedStream::default().named("plain-model");
    lock(&plain.outcomes).push_back(Ok(GenericOutcome::Stream(Box::new(primary))));
    let request = RequestMap::from([
        (String::from("model"), json("\"chat\"")),
        (String::from("messages"), Json::List(vec![message("hi")])),
        (String::from("stream"), json("true")),
        (
            String::from(CONTROLS_KEY),
            json(r#"{"trace_marker":"kept"}"#),
        ),
    ]);
    let plain_attempt: Arc<dyn GenericAttempt> = Arc::<PlannedAttempt>::clone(&plain);
    MessagesAttempt::attempt(&adapter, request, plain_attempt)
        .await
        .unwrap();
    let seen = lock(&plain.seen);
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].contains_key(CONTROLS_KEY));
    assert_eq!(seen[0].get("stream"), Some(&json("true")));
}

#[tokio::test]
async fn messages_attempt_wraps_stream() {
    let adapter = messages_attempt(Arc::new(two_deployments()));
    let plain = PlannedAttempt::new();
    let mut primary = ScriptedStream::default().named("primary-model");
    primary.hidden = JsonObject::from([(String::from("custom"), json("\"value\""))]);
    primary.buffered = true;
    primary.chunk_list = Some(vec![json("\"chunk\"")]);
    primary.message_list = Some(vec![json("\"message\"")]);
    lock(&primary.frames).push_back(Ok(PING.to_vec()));
    let closed = Arc::clone(&primary.closed);
    lock(&plain.outcomes).push_back(Ok(GenericOutcome::Stream(Box::new(primary))));
    let request = RequestMap::from([
        (String::from("model"), json("\"chat\"")),
        (String::from("messages"), Json::List(vec![message("hi")])),
        (String::from("stream"), json("true")),
        (
            String::from(CONTROLS_KEY),
            json(r#"{"trace_marker":"kept"}"#),
        ),
    ]);
    let plain_attempt: Arc<dyn GenericAttempt> = Arc::<PlannedAttempt>::clone(&plain);
    let outcome = MessagesAttempt::attempt(&adapter, request, plain_attempt)
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("expected a wrapped stream");
    };
    assert_eq!(stream.model(), Some(String::from("primary-model")));
    assert_eq!(
        stream.hidden_params().get("custom"),
        Some(&json("\"value\""))
    );
    assert!(stream.has_buffered_provider_output());
    assert_eq!(stream.chunks(), Some(vec![json("\"chunk\"")]));
    assert_eq!(stream.messages(), Some(vec![json("\"message\"")]));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(PING.to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    stream.close().await;
    assert!(closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn messages_wrapper_defaults() {
    let adapter = messages_attempt(Arc::new(two_deployments()));
    let plain = PlannedAttempt::new();
    let primary = ScriptedStream::default().named("plain-model");
    lock(&plain.outcomes).push_back(Ok(GenericOutcome::Stream(Box::new(primary))));
    let request = RequestMap::from([
        (String::from("model"), json("\"chat\"")),
        (String::from("messages"), Json::List(vec![message("hi")])),
        (String::from("stream"), json("true")),
    ]);
    let outcome = MessagesAttempt::attempt(&adapter, request, plain)
        .await
        .unwrap();
    let GenericOutcome::Stream(stream) = outcome else {
        panic!("expected a wrapped stream");
    };
    assert!(!stream.has_buffered_provider_output());
    assert_eq!(stream.chunks(), None);
    assert_eq!(stream.messages(), None);
    assert_eq!(stream.model(), Some(String::from("plain-model")));
    assert_eq!(
        stream.hidden_params().get("custom"),
        Some(&json("\"value\""))
    );
}

#[tokio::test]
async fn messages_attempt_passes_json() {
    let adapter = messages_attempt(Arc::new(two_deployments()));
    let plain = PlannedAttempt::new();
    let body = json(r#"{"ok":true}"#);
    lock(&plain.outcomes).push_back(Ok(GenericOutcome::Json(body.clone())));
    let outcome = MessagesAttempt::attempt(&adapter, chat_request("chat"), plain)
        .await
        .unwrap();
    let GenericOutcome::Json(answer) = outcome else {
        panic!("expected a json outcome");
    };
    assert_eq!(answer, body);
}

#[tokio::test]
async fn messages_attempt_no_fallback() {
    let adapter = messages_attempt(Arc::new(two_deployments()));
    let plain = PlannedAttempt::new();
    let primary = ScriptedStream::default().named("primary-model");
    lock(&primary.frames).push_back(Err(server_error("boom")));
    lock(&plain.outcomes).push_back(Ok(GenericOutcome::Stream(Box::new(primary))));
    let request = RequestMap::from([
        (String::from("model"), json("\"chat\"")),
        (String::from("messages"), Json::List(vec![message("hi")])),
        (String::from("stream"), json("true")),
    ]);
    let plain_attempt: Arc<dyn GenericAttempt> = Arc::<PlannedAttempt>::clone(&plain);
    let outcome = MessagesAttempt::attempt(&adapter, request, plain_attempt)
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("expected a wrapped stream");
    };
    let error = stream.next_chunk().await.unwrap_err();
    let class = router_from_generic(error).class;
    assert_eq!(class_name(&class), "InternalServerError");
    assert_eq!(class_message(&class), "boom");
    assert_eq!(lock(&plain.seen).len(), 1);
}

#[tokio::test]
async fn messages_attempt_ordered() {
    let adapter = messages_attempt(Arc::new(ordered_deployments()));
    let plain = PlannedAttempt::new();
    let primary = ScriptedStream::default().named("primary-model");
    lock(&primary.frames).push_back(Err(server_error("boom")));
    lock(&plain.outcomes).push_back(Ok(GenericOutcome::Stream(Box::new(primary))));
    let request = RequestMap::from([
        (String::from("model"), json("\"chat\"")),
        (String::from("messages"), Json::List(vec![message("hi")])),
        (String::from("stream"), json("true")),
        (String::from("_target_order"), json("2")),
    ]);
    let plain_attempt: Arc<dyn GenericAttempt> = Arc::<PlannedAttempt>::clone(&plain);
    let outcome = MessagesAttempt::attempt(&adapter, request, plain_attempt)
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("expected a wrapped stream");
    };
    let error = stream.next_chunk().await.unwrap_err();
    let class = router_from_generic(error).class;
    assert_eq!(class_name(&class), "InternalServerError");
    assert_eq!(class_message(&class), "boom");
    assert_eq!(lock(&plain.seen).len(), 1);
}

#[tokio::test]
async fn messages_attempt_falls_back() {
    let (mut stream, _plain, primary_closed, backup_closed) = fallback_case().await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(PING.to_vec()));
    assert_eq!(stream.model(), Some(String::from("backup-model")));
    let hidden = stream.hidden_params();
    assert_eq!(hidden.get("fallback"), Some(&json("\"hidden\"")));
    assert_eq!(hidden.get("custom"), Some(&json("\"value\"")));
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    stream.close().await;
    assert!(primary_closed.load(Ordering::SeqCst));
    assert!(backup_closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn messages_fallback_clears_state() {
    let (mut stream, _plain, _primary, _backup) = fallback_case().await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(PING.to_vec()));
    assert!(!stream.has_buffered_provider_output());
    assert_eq!(stream.chunks(), None);
    assert_eq!(stream.messages(), None);
}

#[tokio::test]
async fn messages_fallback_controls() {
    let (mut stream, plain, _primary, _backup) = fallback_case().await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(PING.to_vec()));
    let seen = lock(&plain.seen);
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].get("model"), Some(&json("\"chat\"")));
    assert!(!seen[0].contains_key(CONTROLS_KEY));
    assert!(!seen[0].contains_key("trace_marker"));
    assert_eq!(seen[1].get("trace_marker"), Some(&json("\"kept\"")));
    assert!(!seen[1].contains_key(CONTROLS_KEY));
}

#[tokio::test]
async fn messages_launcher_disabled() {
    let mut launcher = MessagesLauncher {
        source: Arc::new(two_deployments()),
        config: messages_config(),
        plain: PlannedAttempt::new(),
    };
    let launch = Launch {
        failure: server_error("launch failed"),
        kwargs: chat_request("chat"),
        model_group: String::from("chat"),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        disable_fallbacks: true,
    };
    let failure = FallbackLauncher::launch(&mut launcher, launch)
        .await
        .err()
        .unwrap();
    assert_eq!(class_name(&failure.class), "InternalServerError");
    assert_eq!(class_message(&failure.class), "launch failed");
    assert!(failure.original.is_none());
}

#[tokio::test]
async fn messages_launcher_answers() {
    let plain = PlannedAttempt::new();
    let body = json(r#"{"ok":true}"#);
    lock(&plain.outcomes).push_back(Ok(GenericOutcome::Json(body.clone())));
    let mut launcher = MessagesLauncher {
        source: Arc::new(two_deployments()),
        config: messages_config(),
        plain,
    };
    let launch = Launch {
        failure: server_error("launch failed"),
        kwargs: RequestMap::from([(String::from("model"), json("\"chat\""))]),
        model_group: String::from("chat"),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        disable_fallbacks: false,
    };
    let answer = FallbackLauncher::launch(&mut launcher, launch)
        .await
        .unwrap();
    let FallbackResponse::NonStreaming(answer_body) = answer else {
        panic!("expected a non-streaming answer");
    };
    assert_eq!(
        *answer_body,
        json(
            r#"{"ok":true,"_hidden_params":{"additional_headers":{"x-litellm-attempted-retries":0,"x-litellm-attempted-fallbacks":0}}}"#
        )
    );
}
