#![cfg(test)]

use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::api::fine_tuning_create::{
    FineTuningCreateDispatch as _, FineTuningCreateTarget, VertexCreateCall,
};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::{Extra, Json};
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use betterlite_vertex::token_cache::state::TokenState;
use betterlite_vertex::vertex_fine_tuning::execution::{TuningExecutionError, TuningTransport};
use http::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;

use super::dispatch::client;
use super::{data, openai_timeout};
use crate::api::fine_tuning_dispatch::error::FineTuningDispatchError;
use crate::api::fine_tuning_dispatch::send::{CreateDispatch, WireDispatch};
use crate::api::fine_tuning_dispatch::vertex::{VertexTuning, adapter_size};

const TUNING_URL: &str =
    "https://us-central1-aiplatform.googleapis.com/v1/projects/p1/locations/us-central1/tuningJobs";
const VERTEX_JOB: &str = r#"{"name":"projects/p1/locations/us-central1/tuningJobs/12345","tunedModelDisplayName":"trial","baseModel":"gemini-1.5-pro","supervisedTuningSpec":{"trainingDatasetUri":"gs://bucket/train.jsonl","hyperParameters":{"epoch_count":2}},"state":"JOB_STATE_PENDING","createTime":"2024-01-01T00:00:00.000000Z"}"#;

struct Epoch;

impl CredentialClock for Epoch {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

// a named token answers every load for the project asked, and no token fails the load
struct Minted {
    token: Option<&'static str>,
}

impl CredentialExecutor for Minted {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow ConfiguredCredentials>,
        project: Option<&'borrow str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<LoadedCredential, CredentialCacheError>> + Send + 'borrow>,
    > {
        let Some(token) = self.token else {
            return Box::pin(ready(Err(CredentialCacheError::MissingCredentials)));
        };
        let snapshot = CredentialSnapshot {
            token: Some(SecretString::from(token)),
            state: Some(TokenState::Fresh),
            expires_at: None,
            expired: None,
            valid: None,
            quota_project_id: None,
            project_id: None,
        };
        Box::pin(ready(Ok(LoadedCredential {
            credential: Some(Arc::new(snapshot)),
            project: project.map(str::to_owned),
        })))
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow CredentialSnapshot,
    ) -> Pin<
        Box<dyn Future<Output = Result<CredentialSnapshot, CredentialCacheError>> + Send + 'borrow>,
    > {
        Box::pin(ready(Err(CredentialCacheError::MissingToken)))
    }
}

pub(super) fn tuning(token: Option<&'static str>) -> VertexTuning {
    VertexTuning {
        cache: Arc::new(CredentialCache::new(
            Arc::new(Epoch),
            Arc::new(Minted { token }),
        )),
        catalog: Arc::new(ModelCatalog::default()),
    }
}

// the regional Vertex host is fixed, so the transport answers in its place and keeps what it was sent
struct Regional {
    status: u16,
    body: &'static str,
    sent: Mutex<Vec<OutboundRequest>>,
}

impl TuningTransport for Regional {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        self.sent.lock().unwrap().push(request);
        ready(Ok(UpstreamResponse {
            status: self.status,
            headers: HeaderMap::new(),
            body: self.body.as_bytes().to_vec(),
        }))
    }
}

fn vertex_call(adapter: Option<Json>) -> VertexCreateCall {
    let mut original = Extra::new();
    if let Some(value) = adapter {
        original.insert("adapter_size".to_owned(), value);
    }
    VertexCreateCall {
        is_async: true,
        data: data(),
        original_hyperparameters: original,
        api_base: "http://127.0.0.1:9".to_owned(),
        vertex_project: Some("p1".to_owned()),
        vertex_location: Some("us-central1".to_owned()),
        vertex_credentials: None,
        timeout: openai_timeout(),
    }
}

fn hyperparameters(request: &OutboundRequest) -> Json {
    let RequestBody::Json(bytes) = &request.body else {
        panic!("the tuning job is posted as JSON");
    };
    let Json::Object(body) = serde_json::from_slice::<Json>(bytes).expect("the body is JSON")
    else {
        panic!("the tuning job is an object");
    };
    let Some(Json::Object(spec)) = body.get("supervisedTuningSpec") else {
        panic!("the job carries its supervised tuning spec");
    };
    spec.get("hyperParameters")
        .cloned()
        .expect("the spec carries its hyperparameters")
}

#[tokio::test]
async fn vertex_create_posts_once_with_the_cached_token() {
    let transport = Regional {
        status: 200,
        body: VERTEX_JOB,
        sent: Mutex::new(Vec::new()),
    };
    let job = tuning(Some("vertex-token"))
        .create(&transport, &vertex_call(Some(Json::Text("4".to_owned()))))
        .await
        .expect("the vertex create answers the job");
    assert_eq!(job.id, "projects/p1/locations/us-central1/tuningJobs/12345");
    assert_eq!(job.model, "gemini-1.5-pro");
    let sent = transport.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].url.as_str(), TUNING_URL);
    assert_eq!(
        sent[0].headers.get(AUTHORIZATION),
        Some(&HeaderValue::from_static("Bearer vertex-token"))
    );
    let Json::Object(fields) = hyperparameters(&sent[0]) else {
        panic!("the hyperparameters are an object");
    };
    assert_eq!(
        fields.get("adapter_size"),
        Some(&Json::Text("4".to_owned()))
    );
}

#[rstest]
#[case::empty_text(Some(Json::Text(String::new())), None)]
#[case::zero(Some(Json::Number(Number::from(0_u8))), None)]
#[case::null(Some(Json::Null), None)]
#[case::absent(None, None)]
#[case::text(Some(Json::Text("4".to_owned())), Some("4"))]
#[case::number(Some(Json::Number(Number::from(8_u8))), Some("8"))]
fn vertex_adapter_size_follows_python_truthiness(
    #[case] value: Option<Json>,
    #[case] expected: Option<&str>,
) {
    let mut original = Extra::new();
    if let Some(found) = value {
        original.insert("adapter_size".to_owned(), found);
    }
    assert_eq!(adapter_size(&original).as_deref(), expected);
}

#[tokio::test]
async fn vertex_a_falsy_adapter_size_is_not_sent() {
    let transport = Regional {
        status: 200,
        body: VERTEX_JOB,
        sent: Mutex::new(Vec::new()),
    };
    tuning(Some("vertex-token"))
        .create(
            &transport,
            &vertex_call(Some(Json::Number(Number::from(0_u8)))),
        )
        .await
        .expect("the vertex create answers the job");
    let sent = transport.sent.lock().unwrap();
    let Json::Object(fields) = hyperparameters(&sent[0]) else {
        panic!("the hyperparameters are an object");
    };
    assert_eq!(fields.get("adapter_size"), None);
}

#[tokio::test]
async fn vertex_a_failed_create_keeps_the_status_in_its_text() {
    let transport = Regional {
        status: 400,
        body: r#"{"error":{"message":"bad dataset"}}"#,
        sent: Mutex::new(Vec::new()),
    };
    let error = tuning(Some("vertex-token"))
        .create(&transport, &vertex_call(None))
        .await
        .expect_err("only a 200 is accepted");
    let FineTuningDispatchError::VertexTuning { source } = error else {
        panic!("the 400 answers the tuning error");
    };
    assert!(matches!(
        *source,
        TuningExecutionError::Http { status: 400, .. }
    ));
    assert_eq!(source.status_code(), 500);
    assert!(source.to_string().contains("bad dataset"));
}

#[tokio::test]
async fn vertex_a_cache_failure_sends_nothing() {
    let transport = Regional {
        status: 200,
        body: VERTEX_JOB,
        sent: Mutex::new(Vec::new()),
    };
    let error = tuning(None)
        .create(&transport, &vertex_call(None))
        .await
        .expect_err("the token cannot load");
    let FineTuningDispatchError::VertexTuning { source } = error else {
        panic!("the cache failure answers the tuning error");
    };
    assert!(matches!(*source, TuningExecutionError::Credentials(_)));
    assert!(transport.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn vertex_the_dispatch_sends_a_vertex_target_to_vertex() {
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let error = dispatch
        .create(FineTuningCreateTarget::Vertex(vertex_call(None)))
        .await
        .expect_err("the token cannot load");
    assert!(matches!(
        error,
        FineTuningDispatchError::VertexTuning { .. }
    ));
}
