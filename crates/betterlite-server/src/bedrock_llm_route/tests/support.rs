use std::collections::BTreeMap;
use std::fmt::Debug;
use std::mem;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::JsonObject;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject as ParamObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::error::LookupError;
use indexmap::IndexMap;
use tracing::field::{Field, Visit};
use tracing::subscriber::set_default;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry;

use crate::api::proxy_endpoint_support::ModelNameCatalog;
use crate::bedrock_llm_route::{
    BedrockRouteDeps, BedrockRouter, CountTokensBackend, CountTokensFailure,
};
use crate::passthrough_processor::{PassthroughCall, PassthroughProcessor};
use crate::passthrough_route_helpers::models::RouterModels;

pub(super) fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

pub(super) fn json_object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

pub(super) fn auth(source: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(source).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn request(method: &str, uri: &str, body: &str) -> Request {
    Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

pub(super) fn caller_response() -> Response {
    Response::builder()
        .header("x-caller", "yes")
        .body(Body::empty())
        .unwrap()
}

pub(super) async fn body_json(response: Response) -> JsonValue {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

pub(super) fn deployment(group: &str, params: &str) -> DeploymentSpec {
    DeploymentSpec {
        model_name: group.to_owned(),
        litellm_params: serde_json::from_str::<ParamObject>(params).unwrap(),
        model_info: ParamObject::new(),
        extra: ParamObject::new(),
    }
}

pub(super) struct FakeRouter {
    names: Vec<String>,
    deployments: Vec<DeploymentSpec>,
    lookup_fails: bool,
}

impl FakeRouter {
    pub(super) fn new(names: &[&str], deployments: Vec<DeploymentSpec>) -> Self {
        Self {
            names: names.iter().map(|name| (*name).to_owned()).collect(),
            deployments,
            lookup_fails: false,
        }
    }

    pub(super) fn failing_lookup() -> Self {
        Self {
            names: Vec::new(),
            deployments: Vec::new(),
            lookup_fails: true,
        }
    }
}

impl ModelNameCatalog for FakeRouter {
    fn model_names(&self) -> Result<Vec<String>, LookupError> {
        Ok(self.names.clone())
    }
}

impl RouterModels for FakeRouter {
    fn group_deployments(&self, group: &str) -> Result<Vec<DeploymentSpec>, LookupError> {
        if self.lookup_fails {
            return Err(LookupError::InvalidRow { index: 0 });
        }
        Ok(self
            .deployments
            .iter()
            .filter(|deployment| deployment.model_name == group)
            .cloned()
            .collect())
    }
}

#[derive(Clone)]
pub(super) struct CountCall {
    pub(super) request_data: JsonObject,
    pub(super) litellm_params: IndexMap<String, JsonValue>,
    pub(super) resolved_model: String,
}

pub(super) enum CountReply {
    Value(JsonValue),
    Failure(CountTokensFailure),
}

pub(super) struct FakeTokens {
    calls: Mutex<Vec<CountCall>>,
    reply: CountReply,
}

impl FakeTokens {
    pub(super) fn answering(value: JsonValue) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            reply: CountReply::Value(value),
        }
    }

    pub(super) fn failing(failure: CountTokensFailure) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            reply: CountReply::Failure(failure),
        }
    }

    pub(super) fn calls(&self) -> Vec<CountCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl CountTokensBackend for FakeTokens {
    async fn handle_count_tokens_request(
        &self,
        request_data: &JsonObject,
        litellm_params: &IndexMap<String, JsonValue>,
        resolved_model: &str,
    ) -> Result<JsonValue, CountTokensFailure> {
        self.calls.lock().unwrap().push(CountCall {
            request_data: request_data.clone(),
            litellm_params: litellm_params.clone(),
            resolved_model: resolved_model.to_owned(),
        });
        match &self.reply {
            CountReply::Value(value) => Ok(value.clone()),
            CountReply::Failure(failure) => Err(failure.clone()),
        }
    }
}

pub(super) struct FakeProcessor {
    calls: Mutex<Vec<PassthroughCall<UserAPIKeyAuth, Arc<dyn BedrockRouter>>>>,
    failing: bool,
}

impl FakeProcessor {
    pub(super) fn done() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            failing: false,
        }
    }

    pub(super) fn failed() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            failing: true,
        }
    }

    pub(super) fn take_calls(
        &self,
    ) -> Vec<PassthroughCall<UserAPIKeyAuth, Arc<dyn BedrockRouter>>> {
        mem::take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait]
impl PassthroughProcessor<UserAPIKeyAuth, Arc<dyn BedrockRouter>> for FakeProcessor {
    type Error = String;

    async fn process_passthrough(
        &self,
        call: PassthroughCall<UserAPIKeyAuth, Arc<dyn BedrockRouter>>,
    ) -> Result<Response, String> {
        self.calls.lock().unwrap().push(call);
        if self.failing {
            return Err(String::from("processor failure"));
        }
        Ok(Response::builder()
            .status(StatusCode::ACCEPTED)
            .header("x-processor", "yes")
            .body(Body::from("processed"))
            .unwrap())
    }
}

pub(super) fn deps<'deps>(
    processor: &'deps FakeProcessor,
    tokens: &'deps FakeTokens,
    router: Option<Arc<dyn BedrockRouter>>,
) -> BedrockRouteDeps<'deps, Arc<dyn BedrockRouter>, String> {
    BedrockRouteDeps {
        processor,
        router,
        tokens,
    }
}

#[derive(Clone)]
pub(super) struct LogLine {
    pub(super) level: Level,
    pub(super) message: String,
}

struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

struct LogCapture(Arc<Mutex<Vec<LogLine>>>);

impl<S: Subscriber> Layer<S> for LogCapture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.0.lock().unwrap().push(LogLine {
            level: *event.metadata().level(),
            message: visitor.0,
        });
    }
}

pub(super) async fn capture_async_logs<F, T>(run: F) -> (T, Vec<LogLine>)
where
    F: Future<Output = T>,
{
    let lines = Arc::new(Mutex::new(Vec::new()));
    let subscriber = registry().with(LogCapture(Arc::clone(&lines)));
    let guard = set_default(subscriber);
    let outcome = run.await;
    drop(guard);
    let captured = lines.lock().unwrap().clone();
    (outcome, captured)
}

pub(super) fn captured(lines: &[LogLine], level: Level) -> Vec<&str> {
    lines
        .iter()
        .filter(|line| line.level == level)
        .map(|line| line.message.as_str())
        .collect()
}
