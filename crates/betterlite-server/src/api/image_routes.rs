use std::sync::Arc;

use axum::Router;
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
use tokio_util::task::TaskTracker;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_routes::processing::Admission;
use crate::api::vector_file_routes::failure::detail_response;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call::rewrites::CliOverrides;
use crate::pre_call_step::{PreCall, PreCallSettings, PreCallStep};

use self::success::ImageHooks;

mod edit;
mod edit_form;
mod edit_outbound;
mod error;
mod generation;
mod incoming;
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

// the caller facts both handlers thread through their steps; every field is a borrow, so the bundle copies freely
#[derive(Clone, Copy)]
pub(super) struct Caller<'call> {
    pub(super) parts: &'call Parts,
    pub(super) auth: &'call UserAPIKeyAuth,
    pub(super) call_id: &'call str,
    pub(super) tasks: &'call TaskTracker,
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
    for path in ["/v1/images/generations", "/images/generations"] {
        router = router.route(path, post(dispatch).fallback(method_not_allowed));
    }
    for path in ["/v1/images/edits", "/images/edits"] {
        router = router.route(path, post(dispatch).fallback(method_not_allowed));
    }
    // {model:path} is greedy up to the literal suffix, so the catch-all carries the model's slashes too
    router
        .route(
            "/openai/deployments/{model}/{*rest}",
            post(dispatch).fallback(method_not_allowed),
        )
        .with_state(state)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ImageOperation {
    Generation(Option<String>),
    Edit(Option<String>),
}

// one handler serves all six paths: the trailing suffix names the operation, and only the deployment paths carry a model
async fn dispatch(
    State(state): State<Arc<ImageState>>,
    caller: Option<Extension<AuthContext>>,
    tasks: Extension<TaskTracker>,
    request: Request,
) -> Response {
    match operation(request.uri().path()) {
        Some(ImageOperation::Generation(model)) => {
            generation::handle(&state, caller, tasks, request, model).await
        }
        Some(ImageOperation::Edit(model)) => {
            edit::handle(&state, caller, tasks, request, model).await
        }
        None => detail_response(StatusCode::NOT_FOUND.as_u16(), "Not Found"),
    }
}

#[derive(Clone, Copy)]
enum ImageKind {
    Generation,
    Edit,
}

impl ImageKind {
    const fn suffix(self) -> &'static str {
        match self {
            Self::Generation => "/images/generations",
            Self::Edit => "/images/edits",
        }
    }

    const fn alias(self) -> ImageOperation {
        match self {
            Self::Generation => ImageOperation::Generation(None),
            Self::Edit => ImageOperation::Edit(None),
        }
    }

    // the deployment path names its model, and an empty one is no route at all
    fn deployment(self, rest: &str) -> Option<ImageOperation> {
        let model = rest.strip_suffix(self.suffix())?;
        if model.is_empty() {
            return None;
        }
        Some(self.named(model))
    }

    fn named(self, model: &str) -> ImageOperation {
        match self {
            Self::Generation => ImageOperation::Generation(Some(model.to_owned())),
            Self::Edit => ImageOperation::Edit(Some(model.to_owned())),
        }
    }
}

fn operation(path: &str) -> Option<ImageOperation> {
    let kind = image_kind(path)?;
    match path.strip_prefix("/openai/deployments/") {
        Some(rest) => kind.deployment(rest),
        None => Some(kind.alias()),
    }
}

fn image_kind(path: &str) -> Option<ImageKind> {
    if path.ends_with("/images/generations") {
        Some(ImageKind::Generation)
    } else if path.ends_with("/images/edits") {
        Some(ImageKind::Edit)
    } else {
        None
    }
}

async fn method_not_allowed() -> Response {
    let status = StatusCode::METHOD_NOT_ALLOWED.as_u16();
    let mut response = detail_response(status, "Method Not Allowed");
    response
        .headers_mut()
        .insert(ALLOW, HeaderValue::from_static("POST"));
    response
}

// B8804 swaps this standalone step for the production ports; the route holds it as the trait object
pub(crate) fn standalone_step(
    config: &Config,
    model_defaults: ModelDefaults,
) -> Arc<dyn PreCall<UserAPIKeyAuth>> {
    let step = PreCallStep::<MessagesKey>::standalone(PreCallSettings {
        fallback_errors: config.sections.fallback_errors.clone(),
        pre_call: config.sections.pre_call.clone(),
        overrides: CliOverrides::default(),
        user_model: None,
        model_defaults,
    });
    Arc::new(Admission(Arc::new(step)))
}
