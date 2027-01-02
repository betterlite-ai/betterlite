#![cfg(test)]

mod arguments;
mod envelopes;
mod family;
mod handler_hooks;
mod headers;
mod hooks;
mod hosted;
mod live_identity;
pub(super) mod live_secrets;
mod model_cost;
mod own_log;
mod user_config;
mod watsonx_reads;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::post;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_core::routes::CallType;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::{RerankResponse, RerankResponseResult};
use betterlite_openai::api::vector_store_records::records::score::Score;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::auth_context::testing::master_caller;
use tower::ServiceExt as _;

use crate::api::request_intake::{IntakeCaller, IntakeFailure};
use crate::api::request_setup::RoutePreparation;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};

use super::failure::RerankFailure;
use super::{RerankHooks, RerankRouteState, RerankRouter, decode, handler};

pub(super) const BODY: &str =
    r#"{"model":"cohere/rerank-english-v3.0","query":"q","documents":["a","b"]}"#;
pub(super) const PATH: &str = "/v1/rerank";

type Answer = Result<RerankResponse, RerankException>;

#[derive(Default)]
pub(super) struct Recorder {
    events: Mutex<Vec<String>>,
}

impl Recorder {
    pub(super) fn record(&self, event: String) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }

    pub(super) fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

struct SpyPreparation {
    recorder: Arc<Recorder>,
}

impl RoutePreparation for SpyPreparation {
    fn prepare(&self, _caller: &IntakeCaller, body: &[u8]) -> Result<RequestData, IntakeFailure> {
        self.recorder.record(String::from("prepare"));
        serde_json::from_slice(body).map_err(|error| IntakeFailure {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error_type: "internal_server_error",
            param: None,
            message: error.to_string(),
        })
    }
}

pub(super) enum Reject {
    Http(u16, String),
    Other(String),
    Proxy {
        error_type: String,
        param: Option<String>,
        code: i64,
    },
}

struct SpyHooks {
    recorder: Arc<Recorder>,
    reject: Option<Reject>,
}

#[async_trait]
impl RerankHooks for SpyHooks {
    async fn pre_call_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: RequestData,
        call_type: CallType,
    ) -> Result<RequestData, ProxyHookError> {
        let user = key_user(key);
        self.recorder
            .record(format!("pre_call:{call_type:?}:{user}"));
        match &self.reject {
            None => Ok(data),
            Some(Reject::Http(status, detail)) => Err(ProxyHookError::Http {
                status: *status,
                detail: detail.clone(),
            }),
            Some(Reject::Other(message)) => Err(ProxyHookError::Other(message.clone())),
            Some(Reject::Proxy {
                error_type,
                param,
                code,
            }) => Err(ProxyHookError::Proxy(Box::new(ProxyException::new(
                ProxyExceptionInit {
                    message: String::from("sentinel"),
                    error_type: error_type.clone(),
                    param: param.clone(),
                    code: ExceptionCode::Status(*code),
                    headers: BTreeMap::new(),
                    openai_code: None,
                    provider_specific_fields: BTreeMap::new(),
                },
            )))),
        }
    }

    async fn post_call_failure_hook(
        &self,
        _key: &UserAPIKeyAuth,
        data: &RequestData,
        failure: &RerankFailure,
    ) -> Option<HttpException> {
        self.recorder.record(format!("failure:{}", failure.message));
        self.recorder.record(format!(
            "failure-call-id:{}",
            text_of(data, "litellm_call_id").unwrap_or_default()
        ));
        None
    }

    async fn update_request_status(&self, call_id: &str, status: RequestStatus) {
        self.recorder
            .record(format!("status:{}:{call_id}", status.as_str()));
    }
}

struct RecordingSdk {
    recorder: Arc<Recorder>,
    answer: Mutex<Answer>,
}

#[async_trait]
impl RerankRouter for RecordingSdk {
    async fn arerank(&self, args: AsyncRerankArgs) -> Result<RerankResponse, RerankException> {
        self.recorder.record(String::from("arerank"));
        self.recorder
            .record(format!("arerank-model:{}", args.model));
        self.recorder
            .record(format!("arerank-top-n:{:?}", args.top_n));
        self.recorder.record(format!(
            "arerank-call-id:{}",
            args.kwargs
                .get("litellm_call_id")
                .and_then(|value| match value {
                    Json::Text(text) => Some(text.clone()),
                    Json::Null
                    | Json::Bool(_)
                    | Json::Number(_)
                    | Json::List(_)
                    | Json::Object(_) => None,
                })
                .unwrap_or_default()
        ));
        self.recorder.record(format!(
            "arerank-metadata:{}",
            args.kwargs.contains_key("metadata")
        ));
        self.answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub(super) struct Harness {
    pub(super) recorder: Arc<Recorder>,
    pub(super) state: RerankRouteState,
}

pub(super) fn harness(answer: Answer, reject: Option<Reject>) -> Harness {
    let recorder = Arc::new(Recorder::default());
    let sdk = Arc::new(RecordingSdk {
        recorder: Arc::clone(&recorder),
        answer: Mutex::new(answer),
    });
    let state = RerankRouteState {
        preparation: Arc::new(SpyPreparation {
            recorder: Arc::clone(&recorder),
        }),
        hooks: Arc::new(SpyHooks {
            recorder: Arc::clone(&recorder),
            reject,
        }),
        sdk,
        user_router: Arc::new(user_config::Users::default()),
        mock_allowed: false,
        router: None,
        detailed_timing: DetailedTiming::default(),
        limits: ApiLimits::default(),
        cache: None,
    };
    Harness { recorder, state }
}

fn app(state: RerankRouteState) -> Router {
    Router::new()
        .route("/v2/rerank", post(handler::rerank))
        .route("/v1/rerank", post(handler::rerank))
        .route("/rerank", post(handler::rerank))
        .with_state(state)
}

pub(super) fn request(path: &str, body: &str, call_id: Option<&str>) -> Request<Body> {
    let mut request = Request::post(path)
        .header("host", "proxy.local")
        .header("content-type", "application/json");
    if let Some(id) = call_id {
        request = request.header("x-litellm-call-id", id);
    }
    request
        .body(Body::from(body.to_owned()))
        .expect("the request builds")
}

pub(super) async fn exchange(
    state: RerankRouteState,
    request: Request<Body>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    exchange_as(state, request, master_caller()).await
}

pub(super) async fn exchange_as(
    state: RerankRouteState,
    request: Request<Body>,
    auth: AuthContext,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app(state)
        .layer(Extension(auth))
        .oneshot(request)
        .await
        .expect("the route answers");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 0x0010_0000)
        .await
        .expect("the body reads");
    (status, headers, bytes.to_vec())
}

pub(super) fn response(hidden: BTreeMap<String, Json>) -> RerankResponse {
    RerankResponse {
        id: Some(String::from("resp-1")),
        results: Some(vec![
            RerankResponseResult {
                index: 1,
                relevance_score: Score::try_from(0.2_f64).expect("a score"),
                document: None,
            },
            RerankResponseResult {
                index: 0,
                relevance_score: Score::try_from(0.9_f64).expect("a score"),
                document: None,
            },
        ]),
        meta: None,
        hidden_params: hidden,
    }
}

pub(super) fn indices(bytes: &[u8]) -> Vec<i64> {
    let body: RequestData = serde_json::from_slice(bytes).expect("the success body is JSON");
    let Some(Json::List(results)) = body.get("results") else {
        panic!("the body carries results");
    };
    results
        .iter()
        .map(|result| match result {
            Json::Object(fields) => match fields.get("index") {
                Some(Json::Number(number)) => number.as_i64().expect("an index"),
                _ => panic!("a result carries an index"),
            },
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                panic!("a result is an object")
            }
        })
        .collect()
}

pub(super) fn error_body(bytes: &[u8]) -> RequestData {
    serde_json::from_slice(bytes).expect("the error body is JSON")
}

pub(super) fn error_field<'body>(body: &'body RequestData, name: &str) -> &'body Json {
    match body.get("error") {
        Some(Json::Object(fields)) => fields.get(name).expect("the error field exists"),
        _ => panic!("the body carries an error object"),
    }
}

pub(super) fn error_text(body: &RequestData, name: &str) -> String {
    match error_field(body, name) {
        Json::Text(text) => text.clone(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            panic!("the error field is not text")
        }
    }
}

pub(super) fn error_param_is_null(body: &RequestData) -> bool {
    matches!(error_field(body, "param"), Json::Null)
}

pub(super) fn text_of(data: &RequestData, name: &str) -> Option<String> {
    match data.get(name) {
        Some(Json::Text(text)) => Some(text.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn key_user(key: &UserAPIKeyAuth) -> String {
    let value = serde_json::to_value(key).unwrap_or_default();
    value
        .get("user_id")
        .and_then(|field| field.as_str())
        .unwrap_or_default()
        .to_owned()
}

pub(super) fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

#[tokio::test]
async fn replays_corpus() {
    let seeds = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/rerank_route");
    let replayed = fs::read_dir(seeds)
        .expect("the corpus directory exists")
        .map(|entry| {
            let seed = fs::read(entry.expect("an entry is readable").path()).expect("a seed reads");
            let _decoded = decode::decode_rerank_route(&seed, ApiLimits::default());
        })
        .count();
    assert!(replayed >= 6);
}
