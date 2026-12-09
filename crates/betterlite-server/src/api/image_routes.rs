use std::sync::Arc;

use axum::Router;
use axum::extract::{Extension, Request, State};
use axum::http::StatusCode;
use axum::http::header::{ALLOW, HeaderValue};
use axum::response::Response;
use axum::routing::post;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::chat::execution::ChatExecutor;
use tokio_util::task::TaskTracker;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_routes::processing::Admission;
use crate::api::vector_file_routes::failure::detail_response;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call::rewrites::CliOverrides;
use crate::pre_call_step::{PreCall, PreCallSettings, PreCallStep};
use crate::state::ServerState;

use self::success::{ImageHooks, PassthroughHooks};

mod edit;
mod edit_form;
mod error;
mod generation;
mod incoming;
mod success;
mod tests;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    mount(Arc::new(build_state(state)))
}

struct ImageState {
    calls: Arc<ImageCalls>,
    dispatch: Arc<Dispatch>,
    pre_call_generation: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pre_call_edit: Arc<dyn PreCall<UserAPIKeyAuth>>,
    model_defaults: ModelDefaults,
    hooks: Arc<dyn ImageHooks>,
    include_call_id: bool,
    detailed_timing: DetailedTiming,
    limits: ApiLimits,
}

struct ImageCalls {
    executor: Arc<ChatExecutor>,
}

// the model the provider receives: the deployment's resolved name, stripped of the litellm provider prefix
fn provider_model(deployment: &ChatDeployment) -> String {
    match &deployment.provider {
        Provider::OpenAi { model } | Provider::Unsupported { model } => model.clone(),
    }
}

#[cfg_attr(test, mutants::skip)]
fn build_state(state: &Arc<ServerState>) -> ImageState {
    let config = &state.config;
    let moderation = &config.sections.moderation_model;
    let model_defaults = ModelDefaults {
        completion_model: moderation.completion_model.clone(),
        image_generation_model: moderation.image_generation_model.clone(),
        ..ModelDefaults::default()
    };
    let include_call_id = config
        .sections
        .error_body_call_id
        .include_call_id_in_error_body;
    ImageState {
        calls: Arc::new(ImageCalls {
            executor: Arc::clone(&state.executor),
        }),
        dispatch: Arc::new(Dispatch::new(
            state.executor.deployments.clone(),
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        )),
        // generation resolves with B1102's image_generation kind before the step, so the step must not rewrite it again
        pre_call_generation: standalone_step(config, ModelDefaults::default()),
        pre_call_edit: standalone_step(config, model_defaults.clone()),
        model_defaults,
        hooks: Arc::new(PassthroughHooks),
        include_call_id,
        detailed_timing: config.sections.detailed_timing,
        limits: ApiLimits::default(),
    }
}

fn mount(state: Arc<ImageState>) -> Router {
    let mut router = Router::new();
    for path in ["/v1/images/generations", "/images/generations"] {
        router = router.route(path, post(generation_alias).fallback(method_not_allowed));
    }
    for path in ["/v1/images/edits", "/images/edits"] {
        router = router.route(path, post(edit_alias).fallback(method_not_allowed));
    }
    // {model:path} is greedy up to the literal suffix, so the catch-all carries the model's slashes too
    router
        .route(
            "/openai/deployments/{model}/{*rest}",
            post(deployment).fallback(method_not_allowed),
        )
        .with_state(state)
}

async fn generation_alias(
    State(state): State<Arc<ImageState>>,
    caller: Option<Extension<AuthContext>>,
    tasks: Extension<TaskTracker>,
    request: Request,
) -> Response {
    generation::handle(&state, caller, tasks, request, None).await
}

async fn edit_alias(
    State(state): State<Arc<ImageState>>,
    caller: Option<Extension<AuthContext>>,
    tasks: Extension<TaskTracker>,
    request: Request,
) -> Response {
    edit::handle(&state, caller, tasks, request, None).await
}

async fn deployment(
    State(state): State<Arc<ImageState>>,
    caller: Option<Extension<AuthContext>>,
    tasks: Extension<TaskTracker>,
    request: Request,
) -> Response {
    let path = request.uri().path();
    let Some(rest) = path.strip_prefix("/openai/deployments/") else {
        return detail_response(StatusCode::NOT_FOUND.as_u16(), "Not Found");
    };
    let target = deployment_model(rest, "/images/generations")
        .map(DeploymentCall::Generation)
        .or_else(|| deployment_model(rest, "/images/edits").map(DeploymentCall::Edit));
    match target {
        Some(DeploymentCall::Generation(model)) => {
            generation::handle(&state, caller, tasks, request, Some(model)).await
        }
        Some(DeploymentCall::Edit(model)) => {
            edit::handle(&state, caller, tasks, request, Some(model)).await
        }
        None => detail_response(StatusCode::NOT_FOUND.as_u16(), "Not Found"),
    }
}

enum DeploymentCall {
    Generation(String),
    Edit(String),
}

fn deployment_model(rest: &str, suffix: &str) -> Option<String> {
    match rest.strip_suffix(suffix) {
        Some(model) if !model.is_empty() => Some(model.to_owned()),
        _other => None,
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

fn auth_key(caller: &Option<Extension<AuthContext>>) -> Option<UserAPIKeyAuth> {
    caller
        .as_ref()
        .and_then(|Extension(context)| context.principal.source_key.0.as_ref())
        .cloned()
}

// B8804 swaps this standalone step for the production ports; the route holds it as the trait object
fn standalone_step(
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
