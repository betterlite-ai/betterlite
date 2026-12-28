use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use betterlite_core::api::responses_session_history::ColdStorageReader as _;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::payload_reader::RequestPayloadReader;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_logging::spend_bodies::support::Fields;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use tower::ServiceExt as _;

use super::support::{Events, admin, fields, json, object, record, seen};
use crate::auth::auth_identity::AuthContext;
use crate::routes::tests::empty_config;
use crate::spend::log_payload::cold_storage::ColdStorageHandler;
use crate::spend::log_payload::dates::DetailDates;
use crate::spend::log_payload::ports::{ActiveLoggers as _, ColdStorageReader, PayloadLogger};
use crate::spend::log_payload::registry_loggers::RegistryLoggers;
use crate::spend::log_payload::{LogPayloadState, routes};
use crate::state::proxy_diagnostics::Slot;

const STORED: &str =
    r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"response_cost":0.25}"#;
const COLD_KEY: &str = "2025-01-02/time-03-04-05-000000_req-1.json";

// a payload reader the way the GCS bucket and Datadog loggers are one, recording each id and window
struct PayloadFake {
    name: &'static str,
    payload: Option<&'static str>,
    events: Events,
}

#[async_trait]
impl CallbackLogger for PayloadFake {
    fn callback_name(&self) -> &str {
        self.name
    }

    fn payload_reader(&self) -> Option<&dyn RequestPayloadReader> {
        Some(self)
    }
}

#[async_trait]
impl RequestPayloadReader for PayloadFake {
    async fn request_response_payload(
        &self,
        request_id: &str,
        start_time_utc: Option<DateTime<Utc>>,
        end_time_utc: Option<DateTime<Utc>>,
    ) -> Result<Option<Fields>, LoggerError> {
        let start = start_time_utc.map(|time| time.to_rfc3339());
        let end = end_time_utc.map(|time| time.to_rfc3339());
        record(
            &self.events,
            format!("payload {} {request_id} {start:?} {end:?}", self.name),
        );
        Ok(self.payload.map(fields))
    }
}

// a logger without a payload reader that reads cold storage back the way S3Logger does
struct ColdFake {
    name: &'static str,
    object: &'static str,
    events: Events,
}

#[async_trait]
impl CallbackLogger for ColdFake {
    fn callback_name(&self) -> &str {
        self.name
    }

    async fn cold_storage_request(&self, object_key: &str) -> Result<Option<Fields>, LoggerError> {
        record(&self.events, format!("cold {} {object_key}", self.name));
        Ok(Some(fields(self.object)))
    }
}

fn payload_fake(
    name: &'static str,
    payload: Option<&'static str>,
    events: &Events,
) -> Arc<dyn CallbackLogger> {
    Arc::new(PayloadFake {
        name,
        payload,
        events: Arc::clone(events),
    })
}

fn cold_fake(name: &'static str, object: &'static str, events: &Events) -> Arc<dyn CallbackLogger> {
    Arc::new(ColdFake {
        name,
        object,
        events: Arc::clone(events),
    })
}

fn shared_registry() -> Arc<RwLock<CallbackRegistry>> {
    Arc::new(RwLock::new(CallbackRegistry::new(10)))
}

fn register(
    registry: &RwLock<CallbackRegistry>,
    class_name: &str,
    logger: Arc<dyn CallbackLogger>,
    list: CallbackList,
) {
    let identity = CallbackIdentity {
        class_name: class_name.to_owned(),
        attributes: IndexMap::new(),
    };
    let registered = registry
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .register(identity, CallbackSink::Logger(logger), list);
    assert_eq!(registered, Registration::Registered);
}

fn utc(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

#[tokio::test]
async fn registry_loggers_list_payload_readers_in_registry_order() {
    let events = Events::default();
    let registry = shared_registry();
    let datadog = payload_fake("datadog", None, &events);
    register(&registry, "datadog", datadog, CallbackList::Failure);
    let s3 = cold_fake("s3_v2", STORED, &events);
    register(&registry, "s3_v2", s3, CallbackList::Callbacks);
    let gcs = payload_fake("gcs_bucket", Some(STORED), &events);
    register(&registry, "gcs_bucket", gcs, CallbackList::Success);
    let readers: Vec<Arc<dyn PayloadLogger>> = RegistryLoggers { registry }.payload_loggers();
    assert_eq!(readers.len(), 2);
    let window = DetailDates {
        start_time_utc: Some(utc("2025-01-02T03:04:05Z")),
        end_time_utc: Some(utc("2025-01-03T00:00:00Z")),
    };
    let first = readers[0].request_response_payload("req-1", &window).await;
    let second = readers[1].request_response_payload("req-1", &window).await;
    assert_eq!(first.unwrap(), None);
    assert_eq!(second.unwrap(), Some(object(STORED)));
    let bounds = r#"Some("2025-01-02T03:04:05+00:00") Some("2025-01-03T00:00:00+00:00")"#;
    assert_eq!(
        seen(&events),
        [
            format!("payload datadog req-1 {bounds}"),
            format!("payload gcs_bucket req-1 {bounds}"),
        ]
    );
}

#[test]
fn registry_loggers_ignore_input_and_service_lists() {
    let events = Events::default();
    let registry = shared_registry();
    let gcs = payload_fake("gcs_bucket", Some(STORED), &events);
    register(&registry, "gcs_bucket", gcs, CallbackList::Input);
    let datadog = payload_fake("datadog", None, &events);
    register(&registry, "datadog", datadog, CallbackList::Service);
    let s3 = cold_fake("s3_v2", STORED, &events);
    register(&registry, "s3_v2", s3, CallbackList::Input);
    let loggers = RegistryLoggers { registry };
    assert!(loggers.payload_loggers().is_empty());
    assert!(loggers.cold_storage_logger("s3_v2").is_none());
    assert!(loggers.cold_storage_logger("gcs_bucket").is_none());
    assert!(seen(&events).is_empty());
}

#[tokio::test]
async fn registry_loggers_find_the_cold_storage_logger_by_name() {
    let events = Events::default();
    let registry = shared_registry();
    let gcs = payload_fake("gcs_bucket", Some(STORED), &events);
    register(&registry, "gcs_bucket", gcs, CallbackList::Callbacks);
    let first = cold_fake("s3_v2", STORED, &events);
    register(&registry, "s3_v2", first, CallbackList::Success);
    let second = cold_fake("s3_v2", r#"{"model":"second"}"#, &events);
    register(&registry, "S3Logger", second, CallbackList::Failure);
    let loggers = RegistryLoggers { registry };
    let reader: Arc<dyn ColdStorageReader> = loggers
        .cold_storage_logger("s3_v2")
        .expect("the s3_v2 logger is active");
    let stored = reader.proxy_server_request(COLD_KEY).await.unwrap();
    assert_eq!(stored, Some(fields(STORED)));
    assert_eq!(seen(&events), [format!("cold s3_v2 {COLD_KEY}")]);
    assert!(loggers.cold_storage_logger("S3Logger").is_none());
    assert!(loggers.cold_storage_logger("langfuse").is_none());
}

#[test]
fn registry_loggers_follow_a_registry_write() {
    let events = Events::default();
    let registry = shared_registry();
    let loggers = RegistryLoggers {
        registry: Arc::clone(&registry),
    };
    assert!(loggers.payload_loggers().is_empty());
    assert!(loggers.cold_storage_logger("s3_v2").is_none());
    let gcs = payload_fake("gcs_bucket", Some(STORED), &events);
    register(&registry, "gcs_bucket", gcs, CallbackList::Success);
    let s3 = cold_fake("s3_v2", STORED, &events);
    register(&registry, "s3_v2", s3, CallbackList::Callbacks);
    assert_eq!(loggers.payload_loggers().len(), 1);
    assert!(loggers.cold_storage_logger("s3_v2").is_some());
}

#[tokio::test]
async fn registry_loggers_feed_the_cold_storage_handler() {
    let events = Events::default();
    let registry = shared_registry();
    let s3 = cold_fake("s3_v2", STORED, &events);
    register(&registry, "s3_v2", s3, CallbackList::Callbacks);
    let handler = ColdStorageHandler {
        injected: None,
        selected: Some("s3_v2".to_owned()),
        loggers: Arc::new(RegistryLoggers { registry }),
    };
    let stored = handler.proxy_server_request(COLD_KEY).await.unwrap();
    assert_eq!(stored, Some(fields(STORED)));
    assert_eq!(seen(&events), [format!("cold s3_v2 {COLD_KEY}")]);
}

#[tokio::test]
async fn registry_loggers_serve_the_detail_route() {
    let events = Events::default();
    let registry = shared_registry();
    let s3 = cold_fake("s3_v2", STORED, &events);
    register(&registry, "s3_v2", s3, CallbackList::Callbacks);
    let gcs = payload_fake("gcs_bucket", Some(STORED), &events);
    register(&registry, "gcs_bucket", gcs, CallbackList::Success);
    let loggers = Arc::new(RegistryLoggers { registry });
    let state = LogPayloadState {
        notices: Slot::new(&empty_config()).notices,
        visibility: None,
        loggers: Arc::<RegistryLoggers>::clone(&loggers),
        cold_storage: Arc::new(ColdStorageHandler {
            injected: None,
            selected: Some("s3_v2".to_owned()),
            loggers,
        }),
    };
    let mut request = Request::builder()
        .method(Method::GET)
        .uri("/spend/logs/ui/req-1?start_date=2025-01-02%2003:04:05")
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(AuthContext { principal: admin() });
    let response = routes(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<JsonData>(&body).unwrap(),
        json(STORED)
    );
    assert_eq!(
        seen(&events),
        [r#"payload gcs_bucket req-1 Some("2025-01-02T03:04:05+00:00") None"#]
    );
}
