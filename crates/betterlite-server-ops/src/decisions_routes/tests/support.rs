use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::body::to_bytes;
use axum::http::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::request_destination::RequestData;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use tower::ServiceExt as _;

use super::super::error::DecisionsRouteError;
use super::super::routes::routes;
use super::super::state::{
    DecisionDispatch, DecisionPreparation, DecisionRoute, DecisionsRouteState, DispatchInput,
    ExceptionInput, PreCallInput, PreparationInput, SharedExceptionHandler,
};

pub(crate) const SYSTEMONE: &str = r#"{"model":"judge","state":"heavy traffic","questions":{"urgent":{"type":"noul","instructions":"Urgent?"}}}"#;
pub(crate) const DECISIONS: &str = r#"{"model":"judge","input":"heavy traffic","questions":[{"type":"predicate","name":"spam","instructions":"Spam?"}]}"#;

#[derive(Default)]
pub(crate) struct Log {
    pub(crate) prepares: Vec<RequestData>,
    pub(crate) hooks: Vec<(DecisionRoute, RequestData)>,
    pub(crate) dispatches: Vec<(DecisionRoute, RequestData)>,
    pub(crate) failures: Vec<(RequestData, DecisionsRouteError)>,
}

impl Log {
    fn record_prepare(&mut self, data: &RequestData) {
        self.prepares.push(data.clone());
    }

    fn record_hook(&mut self, route: DecisionRoute, data: &RequestData) {
        self.hooks.push((route, data.clone()));
    }

    fn record_dispatch(&mut self, route: DecisionRoute, data: &RequestData) {
        self.dispatches.push((route, data.clone()));
    }
}

// the three ports answer from these fields and record each call, so a test reads what the route handed on
#[derive(Default)]
pub(crate) struct Ports {
    pub(crate) log: Arc<Mutex<Log>>,
    pub(crate) prepared: Option<RequestData>,
    pub(crate) hooked: Option<RequestData>,
    pub(crate) response: Option<Json>,
    pub(crate) prepare_error: Option<ProxyHookError>,
    pub(crate) hook_error: Option<ProxyHookError>,
    pub(crate) dispatch_error: Option<ProxyHookError>,
}

type Reply<T> = Result<T, DecisionsRouteError>;

impl Ports {
    fn lock(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl DecisionPreparation for Ports {
    async fn prepare(&self, input: PreparationInput<'_>) -> Reply<RequestData> {
        self.lock().record_prepare(input.data);
        if let Some(error) = &self.prepare_error {
            return Err(DecisionsRouteError::Pipeline(error.clone()));
        }
        Ok(self.prepared.clone().unwrap_or_else(|| input.data.clone()))
    }

    async fn pre_call_hook(&self, input: PreCallInput<'_>) -> Reply<RequestData> {
        self.lock().record_hook(input.route, input.data);
        if let Some(error) = &self.hook_error {
            return Err(DecisionsRouteError::Pipeline(error.clone()));
        }
        Ok(self.hooked.clone().unwrap_or_else(|| input.data.clone()))
    }
}

#[async_trait]
impl DecisionDispatch for Ports {
    async fn dispatch(&self, input: DispatchInput<'_>) -> Reply<Json> {
        self.lock().record_dispatch(input.route, input.data);
        if let Some(error) = &self.dispatch_error {
            return Err(DecisionsRouteError::Pipeline(error.clone()));
        }
        Ok(self.response.clone().unwrap_or(Json::Null))
    }
}

// the shared handler's status mapping: an invalid request is the 400, a pipeline failure the 500 B003 renders
#[async_trait]
impl SharedExceptionHandler for Ports {
    async fn answer(&self, input: ExceptionInput<'_>) -> Response {
        let status = match &input.error {
            DecisionsRouteError::InvalidRequest { .. } => StatusCode::BAD_REQUEST,
            DecisionsRouteError::Pipeline(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let message = input.error.to_string();
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failures
            .push((input.data.clone(), input.error));
        (status, message).into_response()
    }
}

pub(crate) fn harness(ports: Ports) -> (Router, Arc<Mutex<Log>>) {
    let log = Arc::clone(&ports.log);
    let shared = Arc::new(ports);
    let preparation: Arc<dyn DecisionPreparation> = Arc::<Ports>::clone(&shared);
    let dispatch: Arc<dyn DecisionDispatch> = Arc::<Ports>::clone(&shared);
    let exception_handler: Arc<dyn SharedExceptionHandler> = Arc::<Ports>::clone(&shared);
    let state = DecisionsRouteState {
        preparation,
        dispatch,
        exception_handler,
    };
    (routes(state), log)
}

pub(crate) async fn post(
    application: &Router,
    caller: Option<AuthContext>,
    path: &str,
    body: &str,
) -> Response {
    let mut request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("a route request");
    if let Some(context) = caller {
        request.extensions_mut().insert(context);
    }
    application
        .clone()
        .oneshot(request)
        .await
        .expect("the route answers")
}

pub(crate) async fn get(application: &Router, path: &str) -> Response {
    let request = Request::get(path)
        .body(Body::empty())
        .expect("a route request");
    application
        .clone()
        .oneshot(request)
        .await
        .expect("the route answers")
}

pub(crate) async fn body_text(response: Response) -> String {
    String::from_utf8(body_bytes(response).await).expect("the body is UTF-8")
}

pub(crate) async fn body_json(response: Response) -> Json {
    serde_json::from_slice(&body_bytes(response).await).expect("the body is JSON")
}

async fn body_bytes(response: Response) -> Vec<u8> {
    to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body is readable")
        .to_vec()
}

pub(crate) fn data(text: &str) -> RequestData {
    serde_json::from_str(text).expect("a JSON object fixture")
}

pub(crate) fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("a JSON fixture")
}
