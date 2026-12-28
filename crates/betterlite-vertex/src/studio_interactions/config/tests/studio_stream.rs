use betterlite_core::api::interactions::contract::records::InteractionsLogging;
use betterlite_core::api::interactions::streaming::base::{ChunkTransform, InteractionsStreamBase};
use betterlite_core::api::interactions::streaming::error::InteractionStreamError;
use betterlite_http::interactions::base::{Logging, Params};
use betterlite_http::interactions::create::CreateOutcome;
use betterlite_http::interactions::create::asynchronous::async_create_interaction;
use betterlite_http::interactions::create::synchronous::create_interaction;
use betterlite_http_fixture::server::Serving;
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_interactions::types::response::InteractionsStreamChunk;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use futures_util::StreamExt as _;
use indexmap::IndexMap;
use serde_json::Number;

use super::super::GoogleInteractionsConfig;
use super::super::error::GoogleInteractionError;
use super::support::{
    StreamHarness, assert_header, assert_provider_failure, clients, create_provider,
    create_request, params_for, secret, serving, studio_config,
};
use crate::studio_interactions::error::StudioInteractionError;

const CREATED: &str = r#"data: {"id":"int-1","event_type":"interaction.created","index":0}"#;
const COMPLETED: &str = r#"data: {"id":"int-1","event_type":"interaction.completed","status":"completed","extra_number":123456789012345678901234567890}"#;

struct StreamSetup {
    server: Serving,
    params: Params,
    base: String,
    harness: StreamHarness,
    config: GoogleInteractionsConfig,
}

fn stream_setup(body: &str) -> StreamSetup {
    let headers = [
        ("content-type", "text/event-stream"),
        ("x-stream-reply", "seen"),
    ];
    let server = serving("200 OK", &headers, body);
    let params = params_for(&server);
    let base = format!("http://{}", server.address);
    let params_json = IndexMap::from([("api_base".to_owned(), Json::Text(base.clone()))]);
    let harness = StreamHarness::new(params_json);
    let config = studio_config(&harness.handles);
    StreamSetup {
        server,
        params,
        base,
        harness,
        config,
    }
}

fn assert_stream_hidden_params<StreamConfig, StreamLogging>(
    base: &InteractionsStreamBase<StreamConfig, StreamLogging>,
    expected_base: &str,
) {
    assert_eq!(base.hidden_params.api_base.as_deref(), Some(expected_base));
    let projected = base
        .hidden_params
        .additional_headers
        .get("llm_provider-x-stream-reply");
    assert_eq!(projected, Some(&Json::Text("seen".to_owned())));
}

fn assert_completed_events(events: &[InteractionsStreamChunk]) {
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].event_type.as_deref(), Some("interaction.created"));
    assert_eq!(events[0].id.as_deref(), Some("int-1"));
    assert_eq!(
        events[1].event_type.as_deref(),
        Some("interaction.completed")
    );
    assert_eq!(
        serde_json::to_string(&events[1].extra).unwrap(),
        r#"{"extra_number":123456789012345678901234567890}"#
    );
}

#[tokio::test]
async fn studio_create_stream_posts_alt_sse_and_emits_events() {
    let body = format!("{CREATED}\n\n{COMPLETED}\n\ndata: [DONE]\n\n");
    let setup = stream_setup(&body);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("typed-key");
    let mut request = create_request(
        Some("gemini-2.5-flash"),
        Some(&input),
        &optional,
        &setup.params,
    );
    request.api_key = Some(&key);
    request.stream = true;
    let mut clients = clients();
    let mut logging = Logging::default();
    let outcome =
        async_create_interaction(&setup.config, &mut clients, &mut logging, None, &request)
            .await
            .unwrap();
    let CreateOutcome::Stream(stream) = outcome else {
        panic!("a stream create answers an iterator");
    };
    let sent = setup.server.finish().expect("the fixture saw the request");
    assert_eq!(sent.line, "POST /v1beta/interactions?alt=sse HTTP/1.1");
    assert_header(&sent.head, "x-goog-api-key", "typed-key");
    assert_stream_hidden_params(&stream.base, &setup.base);
    let events: Vec<InteractionsStreamChunk> = stream
        .into_stream()
        .map(|item| item.expect("the chunk decodes"))
        .collect()
        .await;
    assert_completed_events(&events);
    setup.harness.settle().await;
    assert_eq!(setup.harness.dispatches(), 1);
    assert!(setup.harness.marker());
}

#[test]
fn studio_stream_sync_transport_emits_events_and_dispatches_both_handlers() {
    let body = format!("{CREATED}\n\n{COMPLETED}\n\n");
    let setup = stream_setup(&body);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("typed-key");
    let mut request = create_request(
        Some("gemini-2.5-flash"),
        Some(&input),
        &optional,
        &setup.params,
    );
    request.api_key = Some(&key);
    request.stream = true;
    let mut clients = clients();
    let mut logging = Logging::default();
    let outcome = create_interaction(&setup.config, &mut clients, &mut logging, None, &request)
        .expect("the blocking stream starts");
    let CreateOutcome::Stream(mut stream) = outcome else {
        panic!("a stream create answers an iterator");
    };
    let sent = setup.server.finish().expect("the fixture saw the request");
    assert_eq!(sent.line, "POST /v1beta/interactions?alt=sse HTTP/1.1");
    assert_stream_hidden_params(&stream.base, &setup.base);
    let mut events = Vec::new();
    while let Some(item) = stream.next_chunk() {
        events.push(item.expect("the chunk decodes"));
    }
    assert_completed_events(&events);
    assert_eq!(setup.harness.dispatches(), 2);
}

#[tokio::test]
async fn studio_stream_setup_reports_wrong_litellm_param() {
    let body = format!("{COMPLETED}\n\n");
    let server = serving("200 OK", &[("content-type", "text/event-stream")], &body);
    let params = params_for(&server);
    let bad = IndexMap::from([("api_base".to_owned(), Json::Number(Number::from(1_i64)))]);
    let harness = StreamHarness::new(bad);
    let config = studio_config(&harness.handles);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("typed-key");
    let mut request = create_request(Some("gemini-2.5-flash"), Some(&input), &optional, &params);
    request.api_key = Some(&key);
    request.stream = true;
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) =
        async_create_interaction(&config, &mut clients, &mut logging, None, &request).await
    else {
        panic!("the stream setup fails");
    };
    let error = create_provider(failure);
    assert_provider_failure(&error, 0);
    assert!(matches!(
        &error,
        GoogleInteractionError::Stream(inner)
            if matches!(inner.as_ref(), InteractionStreamError::FieldType(field) if field.field == "litellm_params.api_base")
    ));
    server.finish().expect("the request reached the fixture");
}

#[test]
fn studio_stream_sync_setup_reports_wrong_litellm_param() {
    let body = format!("{COMPLETED}\n\n");
    let server = serving("200 OK", &[("content-type", "text/event-stream")], &body);
    let params = params_for(&server);
    let bad = IndexMap::from([("api_base".to_owned(), Json::Number(Number::from(1_i64)))]);
    let harness = StreamHarness::new(bad);
    let config = studio_config(&harness.handles);
    let optional = Params::new();
    let input = InteractionInput::Text("hello".to_owned());
    let key = secret("typed-key");
    let mut request = create_request(Some("gemini-2.5-flash"), Some(&input), &optional, &params);
    request.api_key = Some(&key);
    request.stream = true;
    let mut clients = clients();
    let mut logging = Logging::default();
    let Err(failure) = create_interaction(&config, &mut clients, &mut logging, None, &request)
    else {
        panic!("the stream setup fails");
    };
    let error = create_provider(failure);
    assert_provider_failure(&error, 0);
    assert!(matches!(
        &error,
        GoogleInteractionError::Stream(inner)
            if matches!(inner.as_ref(), InteractionStreamError::FieldType(field) if field.field == "litellm_params.api_base")
    ));
    server.finish().expect("the request reached the fixture");
}

#[test]
fn studio_stream_transforms_chunks_and_reports_bad_shapes() {
    let harness = StreamHarness::new(IndexMap::new());
    let config = studio_config(&harness.handles);
    let mut logging = InteractionsLogging::default();
    let value = JsonValue::Object(IndexMap::from([
        ("id".to_owned(), JsonValue::Text("int-1".to_owned())),
        (
            "event_type".to_owned(),
            JsonValue::Text("interaction.completed".to_owned()),
        ),
    ]));
    let chunk = <GoogleInteractionsConfig as ChunkTransform>::transform_streaming_response(
        &config,
        Some("gemini-2.5-flash"),
        &value,
        &mut logging,
    )
    .unwrap();
    assert_eq!(chunk.id.as_deref(), Some("int-1"));
    assert_eq!(chunk.event_type.as_deref(), Some("interaction.completed"));
    let bad = JsonValue::Object(IndexMap::from([(
        "outputs".to_owned(),
        JsonValue::Text("not-a-list".to_owned()),
    )]));
    let Err(error) = <GoogleInteractionsConfig as ChunkTransform>::transform_streaming_response(
        &config,
        None,
        &bad,
        &mut logging,
    ) else {
        panic!("the wrong shape fails");
    };
    assert!(matches!(
        error,
        GoogleInteractionError::Studio(StudioInteractionError::Record(_))
    ));
}
