use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::body::to_bytes;
use axum::http::HeaderMap;
use axum::http::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_guardrails::failure_hook::ports::RequestStatus;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use tower::ServiceExt as _;

use crate::custom_headers::input::{KeyHeaderView, LoggingHeaderView};

use super::super::error::DecisionsRouteError;
use super::super::routes::routes;
use super::super::state::{
    DecisionDispatch, DecisionHooks, DecisionPreparation, DecisionRoute, DecisionsRouteState,
    DispatchAnswer, DispatchInput, ExceptionInput, PreCallInput, PreparationInput,
    PreparedDecision, ResponseHeadersInput, SharedExceptionHandler, SuccessHookInput,
};

pub(crate) const SYSTEMONE: &str = r#"{"model":"judge","state":"heavy traffic","questions":{"urgent":{"type":"noul","instructions":"Urgent?"}}}"#;
pub(crate) const DECISIONS: &str = r#"{"model":"judge","input":"heavy traffic","questions":[{"type":"predicate","name":"spam","instructions":"Spam?"}]}"#;
const LOGGING: &str = r#"{"model":"judge","call_type":"adecisions","start_time":"2026-12-25T00:00:00+00:00","litellm_call_id":"call-1","function_id":""}"#;
const REDACTOR_KEY_LENGTH: usize = 20;

#[derive(Default)]
pub(crate) struct Log {
    pub(crate) prepares: Vec<RequestData>,
    pub(crate) hooks: Vec<(DecisionRoute, RequestData)>,
    pub(crate) dispatches: Vec<(DecisionRoute, RequestData)>,
    pub(crate) failures: Vec<(RequestData, DecisionsRouteError)>,
    // whether each exception handler call got the pre-call logging object
    pub(crate) failure_logging: Vec<bool>,
    pub(crate) statuses: Vec<(String, String)>,
    pub(crate) successes: Vec<(String, RequestData, Json)>,
    pub(crate) header_bodies: Vec<Json>,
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

// the success step's inputs and answers: what preparation and dispatch hand on, and what the post-call fakes answer
#[derive(Default)]
pub(crate) struct AnswerPorts {
    pub(crate) call_id: String,
    pub(crate) key: KeyHeaderView,
    pub(crate) logging: Option<LoggingHeaderView>,
    pub(crate) version: Option<String>,
    pub(crate) hidden_params: JsonMap,
    pub(crate) success_response: Option<Json>,
    pub(crate) success_error: Option<ProxyHookError>,
    pub(crate) success_data: Option<RequestData>,
    pub(crate) response_headers: HeaderMap,
}

// the ports answer from these fields and record each call, so a test reads what the route handed on
#[derive(Default)]
pub(crate) struct Ports {
    pub(crate) log: Arc<Mutex<Log>>,
    pub(crate) prepared: Option<RequestData>,
    pub(crate) hooked: Option<RequestData>,
    pub(crate) response: Option<Json>,
    pub(crate) prepare_error: Option<ProxyHookError>,
    pub(crate) hook_error: Option<ProxyHookError>,
    pub(crate) dispatch_error: Option<ProxyHookError>,
    pub(crate) answer: AnswerPorts,
}

type Reply<T> = Result<T, DecisionsRouteError>;

// the three pre-dispatch stages answer their configured error, else the value they were given
fn answer_or_fail<T>(failure: Option<&ProxyHookError>, answer: T) -> Reply<T> {
    if let Some(error) = failure {
        return Err(DecisionsRouteError::Pipeline(error.clone()));
    }
    Ok(answer)
}

// LiteLLM's get_hidden_params_dict over the post-call hook's response: its _hidden_params object, else none
fn response_hidden_params(response: &Json) -> JsonMap {
    let Json::Object(fields) = response else {
        return JsonMap::new();
    };
    let Some(hidden) = fields.get("_hidden_params") else {
        return JsonMap::new();
    };
    let Ok(JsonValue::Object(params)) = serde_json::to_value(hidden) else {
        return JsonMap::new();
    };
    params
}

impl Ports {
    fn lock(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl DecisionPreparation for Ports {
    async fn prepare(&self, input: PreparationInput<'_>) -> Reply<PreparedDecision> {
        self.lock().record_prepare(input.data);
        let decision = PreparedDecision {
            data: self.prepared.clone().unwrap_or_else(|| input.data.clone()),
            call_id: self.answer.call_id.clone(),
            key: self.answer.key.clone(),
            version: self.answer.version.clone(),
            logging: logging_object(),
        };
        answer_or_fail(self.prepare_error.as_ref(), decision)
    }

    async fn pre_call_hook(&self, input: PreCallInput<'_>) -> Reply<RequestData> {
        self.lock().record_hook(input.route, input.data);
        let data = self.hooked.clone().unwrap_or_else(|| input.data.clone());
        answer_or_fail(self.hook_error.as_ref(), data)
    }
}

// dispatch answers its own failure, so its configured error comes back as the 502 it answers
#[async_trait]
impl DecisionDispatch for Ports {
    async fn dispatch(&self, input: DispatchInput<'_>) -> Result<DispatchAnswer, Box<Response>> {
        self.lock().record_dispatch(input.route, input.data);
        if let Some(error) = &self.dispatch_error {
            let answered = (StatusCode::BAD_GATEWAY, error.to_string()).into_response();
            return Err(Box::new(answered));
        }
        Ok(DispatchAnswer {
            response: self.response.clone().unwrap_or(Json::Null),
            hidden_params: self.answer.hidden_params.clone(),
            logging: self.answer.logging.clone(),
        })
    }
}

#[async_trait]
impl DecisionHooks for Ports {
    fn update_request_status(&self, call_id: &str, status: RequestStatus) {
        self.lock()
            .statuses
            .push((call_id.to_owned(), status.as_str().to_owned()));
    }

    async fn post_call_success_hook(&self, input: SuccessHookInput<'_>) -> Reply<DispatchAnswer> {
        self.lock().successes.push((
            input.call_id.to_owned(),
            input.data.clone(),
            input.answer.response.clone(),
        ));
        if let Some(error) = &self.answer.success_error {
            return Err(DecisionsRouteError::Pipeline(error.clone()));
        }
        if let Some(data) = &self.answer.success_data {
            input.data.clone_from(data);
        }
        let hidden_params = self.answer.success_response.as_ref().map_or_else(
            || input.answer.hidden_params.clone(),
            response_hidden_params,
        );
        Ok(DispatchAnswer {
            response: self
                .answer
                .success_response
                .clone()
                .unwrap_or_else(|| input.answer.response.clone()),
            hidden_params,
            logging: input.answer.logging.clone(),
        })
    }

    async fn post_call_response_headers_hook(&self, input: ResponseHeadersInput<'_>) -> HeaderMap {
        self.lock().header_bodies.push(input.response.clone());
        self.answer.response_headers.clone()
    }
}

// the shared handler's status mapping: an invalid request is the 400, a pipeline failure the 500 B003 renders
#[async_trait]
impl SharedExceptionHandler for Ports {
    async fn answer(&self, input: ExceptionInput<'_>) -> Response {
        let status = match &input.error {
            DecisionsRouteError::InvalidRequest { .. } => StatusCode::BAD_REQUEST,
            DecisionsRouteError::Pipeline(_)
            | DecisionsRouteError::PreCall { .. }
            | DecisionsRouteError::Class(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let message = input.error.to_string();
        let mut log = self.lock();
        log.failure_logging.push(input.logging.is_some());
        log.failures.push((input.data.clone(), input.error));
        drop(log);
        (status, message).into_response()
    }
}

// a pre-call logging object for the fake preparation; the route only hands it on to dispatch and the exception handler
fn logging_object() -> Arc<Mutex<LoggingState>> {
    let init: LoggingInit = serde_json::from_str(LOGGING).expect("a logging init fixture");
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let redactor = Redactor::new(REDACTOR_KEY_LENGTH).expect("a redactor");
    let state = LoggingState::new(
        init,
        setup,
        &redactor,
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .expect("a logging state");
    Arc::new(Mutex::new(state))
}

pub(crate) fn harness(ports: Ports) -> (Router, Arc<Mutex<Log>>) {
    let log = Arc::clone(&ports.log);
    let shared = Arc::new(ports);
    let preparation: Arc<dyn DecisionPreparation> = Arc::<Ports>::clone(&shared);
    let dispatch: Arc<dyn DecisionDispatch> = Arc::<Ports>::clone(&shared);
    let hooks: Arc<dyn DecisionHooks> = Arc::<Ports>::clone(&shared);
    let exception_handler: Arc<dyn SharedExceptionHandler> = Arc::<Ports>::clone(&shared);
    let state = DecisionsRouteState {
        preparation,
        dispatch,
        hooks,
        exception_handler,
        timing: DetailedTiming::default(),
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

pub(crate) fn json_map(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("a JSON object fixture")
}

pub(crate) fn header_value(response: &Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

pub(crate) fn assert_header(response: &Response, name: &str, expected: &str) {
    assert_eq!(
        header_value(response, name).as_deref(),
        Some(expected),
        "{name}"
    );
}
