use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Request, State};
use axum::http::StatusCode;
use axum::http::header::{ALLOW, HeaderValue};
use axum::http::request::Parts;
use axum::response::Response;
use axum::routing::post;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::dispatch::Dispatch;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_redact::secret::Redactor;
use tokio_util::task::TaskTracker;

use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_routes::processing::Admission;
use crate::api::vector_file_routes::failure::detail_response;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::pre_call::rewrites::{CliOverrides, resolve_call_id};
use crate::pre_call::step_port::PreCall;
use crate::pre_call_step::{PreCallSettings, PreCallStep};

use self::success::ImageHooks;

mod edit;
mod edit_outbound;
mod error;
mod generation;
pub(crate) mod success;
mod tests;

pub(crate) struct ImageState {
    pub(crate) calls: Arc<ImageCalls>,
    pub(crate) dispatch: Arc<Dispatch>,
    pub(crate) pre_call_generation: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(crate) pre_call_edit: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(crate) model_defaults: ModelDefaults,
    pub(crate) hooks: Arc<dyn ImageHooks>,
    pub(crate) include_call_id: bool,
    pub(crate) detailed_timing: DetailedTiming,
    pub(crate) limits: ApiLimits,
}

pub(crate) struct ImageCalls {
    pub(crate) executor: Arc<ChatExecutor>,
}

pub(super) struct Incoming {
    pub(super) parts: Parts,
    pub(super) bytes: Bytes,
    pub(super) call_id: String,
    pub(super) auth: UserAPIKeyAuth,
    pub(super) tasks: TaskTracker,
}

async fn read(
    caller: Option<Extension<AuthContext>>,
    tasks: Extension<TaskTracker>,
    request: Request,
    limit: usize,
) -> Result<Incoming, Box<Response>> {
    let source_key = caller.and_then(|Extension(context)| context.principal.source_key.0);
    let Some(auth) = source_key else {
        return Err(Box::new(missing_key_response()));
    };
    let (parts, body) = request.into_parts();
    let call_id = resolve_call_id(
        parts
            .headers
            .get("x-litellm-call-id")
            .and_then(|value| value.to_str().ok()),
    );
    let bytes = read_body(body, limit).await.map_err(|error| {
        Box::new(match error {
            BufferError::TooLarge { observed } => body_too_large_response(observed, limit),
            BufferError::Unreadable(_reason) => unreadable_body_response(),
        })
    })?;
    Ok(Incoming {
        parts,
        bytes,
        call_id,
        auth,
        tasks: tasks.0,
    })
}

// the model the provider receives: the deployment's resolved name, stripped of the litellm provider prefix
fn provider_model(deployment: &ChatDeployment) -> String {
    match &deployment.provider {
        Provider::OpenAi { model } | Provider::Unsupported { model } => model.clone(),
    }
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn mount(state: Arc<ImageState>) -> Router {
    let mut router = Router::new();
    // {model:path} is greedy up to the literal suffix, so the catch-all carries the model's slashes too
    for path in [
        "/v1/images/generations",
        "/images/generations",
        "/v1/images/edits",
        "/images/edits",
        "/openai/deployments/{model}/{*rest}",
    ] {
        router = router.route(path, post(dispatch).fallback(method_not_allowed));
    }
    router.with_state(state)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ImageOperation {
    Generation(Option<String>),
    Edit(Option<String>),
}

async fn dispatch(
    State(state): State<Arc<ImageState>>,
    caller: Option<Extension<AuthContext>>,
    tasks: Extension<TaskTracker>,
    request: Request,
) -> Response {
    match operation(request.uri().path()) {
        Some(ImageOperation::Generation(model)) => {
            Box::pin(generation::handle(&state, caller, tasks, request, model)).await
        }
        Some(ImageOperation::Edit(model)) => {
            Box::pin(edit::handle(&state, caller, tasks, request, model)).await
        }
        None => detail_response(StatusCode::NOT_FOUND.as_u16(), "Not Found"),
    }
}

fn operation(path: &str) -> Option<ImageOperation> {
    let stripped = path.strip_prefix("/openai/deployments/");
    let rest = stripped.unwrap_or(path);
    if let Some(model) = rest.strip_suffix("/images/generations") {
        if stripped.is_none() {
            return Some(ImageOperation::Generation(None));
        }
        // an empty deployment model is no route at all
        return (!model.is_empty()).then(|| ImageOperation::Generation(Some(model.to_owned())));
    }
    let model = rest.strip_suffix("/images/edits")?;
    if stripped.is_none() {
        return Some(ImageOperation::Edit(None));
    }
    (!model.is_empty()).then(|| ImageOperation::Edit(Some(model.to_owned())))
}

async fn method_not_allowed() -> Response {
    let status = StatusCode::METHOD_NOT_ALLOWED.as_u16();
    let allow = HeaderValue::from_static("POST");
    let mut response = detail_response(status, "Method Not Allowed");
    response.headers_mut().insert(ALLOW, allow);
    response
}

// B8804 swaps this standalone step for the production ports; the route holds it as the trait object
pub(crate) fn standalone_step(
    config: &Config,
    model_defaults: ModelDefaults,
    redactor: &Arc<Redactor>,
) -> Arc<dyn PreCall<UserAPIKeyAuth>> {
    let settings = PreCallSettings {
        fallback_errors: config.sections.fallback_errors.clone(),
        pre_call: config.sections.pre_call.clone(),
        overrides: CliOverrides::default(),
        user_model: None,
        model_defaults,
    };
    let step = PreCallStep::<MessagesKey>::standalone(settings, Arc::clone(redactor));
    Arc::new(Admission(Arc::new(step)))
}
