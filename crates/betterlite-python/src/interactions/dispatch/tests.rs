#![cfg(test)]
use super::{Host, logging};
use crate::interactions::session;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_interactions::polling::context::{InteractionPollContext, SettlementFlag};
use betterlite_logging::logging_interactions::reservation::ReservationRelease as _;
use betterlite_models::call_helpers::metadata::MetadataMap;
use betterlite_models::decisions::Json;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use chrono::Utc;
use secrecy::SecretString;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn session_services() {
    let session = session::build(
        r#"{"api_base":"http://127.0.0.1:1","vertex_project":"p","vertex_location":"global",
        "vertex_credentials":"credentials.json"}"#,
    )
    .unwrap();
    let resources = &session.resources;
    let creds = resources.shared.vertex.credentials.as_ref().unwrap();
    assert_eq!(creds.as_text(), Some("credentials.json"));
    assert_eq!(resources.shared.vertex.project.as_deref(), Some("p"));
    assert_eq!(resources.shared.vertex.location.as_deref(), Some("global"));
    assert_eq!(resources.shared.studio.api_base, "http://127.0.0.1:1");
    let state = logging::state(None, "aget_interaction", &resources.redactor).unwrap();
    assert_eq!(state.logging.call_type, "aget_interaction");
    let now = Utc::now().fixed_offset();
    assert!(
        resources
            .callbacks
            .payload_builder
            .build(&state.logging, &Json::Null, now, now)
            .is_none()
    );
    let (handles, configs) = resources.configs(Some(state));
    assert!(Arc::ptr_eq(&handles.state, &configs.studio.stream.state));
    assert!(Arc::ptr_eq(&handles.state, &configs.vertex.stream.state));
    assert!(Arc::ptr_eq(&handles.callbacks, &resources.callbacks));
    assert!(handles.state.lock().unwrap().is_some());
    logging::Local.release(&MetadataMap::new()).await.unwrap();
    let credentials = ConfiguredCredentials::Text(SecretString::from("invalid-json"));
    let failure = resources
        .shared
        .mint
        .mint(Some(&credentials), None)
        .await
        .unwrap_err();
    assert!(matches!(failure, CredentialCacheError::Load(_)));
}

#[tokio::test]
async fn poll_through_get() {
    let body = r#"{"id":"i1","status":"completed"}"#;
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let session = session::build("{}").unwrap();
    let resources = &session.resources;
    let (handles, _configs) = resources.configs(None);
    let context = InteractionPollContext {
        interaction_id: "i1".to_owned(),
        custom_llm_provider: "gemini".to_owned(),
        api_base: Some(format!("http://{}", server.address)),
        api_key: Some(SecretString::from("test-key")),
        host: Host {
            state: handles.state,
            callbacks: handles.callbacks,
            release: logging::Local,
        },
        initial_interval: Duration::ZERO,
        max_interval: Duration::ZERO,
        timeout: Duration::ZERO,
        settlement: SettlementFlag::default(),
    };
    let fetch = resources.fetch();
    let response = fetch(context).await.unwrap();
    assert_eq!(response.id.as_deref(), Some("i1"));
    assert_eq!(response.status.as_deref(), Some("completed"));
    let request = server.finish().unwrap();
    assert_eq!(request.line, "GET /v1beta/interactions/i1 HTTP/1.1");
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("x-goog-api-key: test-key")
    );
}
