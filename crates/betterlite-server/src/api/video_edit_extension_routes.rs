use self::reply::{exception, handle_exception, success};
use self::sdk::Session;
use crate::api::response_tail::logging_view;
use crate::api::vector_file_routes::failure::internal_error;
use crate::api::vector_management_read::caller::CallerView;
use crate::app::inference::video_runtime::deployment::selected;
use crate::app::inference::video_runtime::{VideoRuntime, VideoRuntimeError, VideoSession};
use crate::app::pass_through::llm_pipeline::views::RouteViews;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::messages_call::steps::mock_params_disallowed;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::adapters::rate_limited_exception;
use crate::proxy_logging::state::route_hooks::{during_call_hook, post_call_success_hook};
use crate::state::ServerState;
use async_trait::async_trait;
use axum::{
    Extension, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::request::Parts,
    response::{IntoResponse as _, Response},
    routing::post,
};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, readers::team_id};
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply, VideoUpload};
use betterlite_core::api::video_router_calls::user_config::VideoUserPorts;
use betterlite_core::dispatch::{error::DispatchError, video_edit, video_extension};
use betterlite_core::operation::video_edit::{Job, Routing, VideoEditRequest, invalid};
use betterlite_core::routes::{CallType, hook_call_type::HookCallType};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object;
use futures_util::future::BoxFuture;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use uuid::Uuid;

mod input;
mod openai;
mod reply;
mod sdk;
mod tests;

pub(crate) struct Routes {
    pub(crate) server: Arc<ServerState>,
    pub(crate) step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(crate) router: Option<Result<VideoRuntime, VideoRuntimeError>>,
    // given even when the proxy has no router, since LiteLLM runs the user_config branch either way
    pub(crate) users: Arc<VideoUserPorts>,
}

pub(crate) fn mount(routes: Routes) -> Router {
    let edit = post(handle).layer(Extension(Job::Edit));
    let extend = post(handle).layer(Extension(Job::Extension));
    Router::new()
        .route("/v1/videos/edits", edit.clone())
        .route("/videos/edits", edit)
        .route("/v1/videos/extensions", extend.clone())
        .route("/videos/extensions", extend)
        .layer(Extension(["videos"]))
        .layer(DefaultBodyLimit::max(ApiLimits::default().max_json_bytes))
        .with_state(Arc::new(routes))
}

async fn handle(
    State(routes): State<Arc<Routes>>,
    Extension(job): Extension<Job>,
    parts: Parts,
    body: Bytes,
) -> Response {
    let Some(auth) = parts.extensions.get::<AuthContext>() else {
        return unauthenticated();
    };
    let caller = match CallerView::from_principal(&auth.principal) {
        Ok(view) => view,
        Err(error) => return error.into_response(),
    };
    let source = match &routes.router {
        Some(Ok(runtime)) => Some(runtime),
        Some(Err(error)) => {
            tracing::error!(%error, "video edit calls unavailable");
            return internal_error();
        }
        None => None,
    };
    let call = Call {
        routes: &routes,
        key: &caller.key,
        job,
        source,
        parts: &parts,
    };
    let response: BoxFuture<'_, Response> = match call.prepare(&body) {
        Ok(args) => Box::pin(call.process(args)),
        Err(error) => Box::pin(handle_exception(&call, error.exception(), Object::new())),
    };
    response.await
}

struct Call<'request> {
    routes: &'request Routes,
    key: &'request UserAPIKeyAuth,
    job: Job,
    source: Option<&'request VideoRuntime>,
    parts: &'request Parts,
}

#[async_trait]
pub(crate) trait EditSession: Send + Sync {
    async fn invoke(&self, job: Job, args: VideoCallArgs) -> Result<VideoReply, VideoRouterError>;
}

#[async_trait]
impl EditSession for Session {
    async fn invoke(&self, job: Job, args: VideoCallArgs) -> Result<VideoReply, VideoRouterError> {
        let session = Self {
            server: Arc::clone(&self.server),
            logging: Arc::clone(&self.logging),
            filename: self.filename.clone(),
            deployment: Some(selected(&args.fields, &self.server).map_err(|error| {
                invalid(self.server.redactor.redact_string(&error.to_string()))
            })?),
        };
        job.direct(&session, args).await
    }
}

impl Call<'_> {
    fn prepare(&self, body: &[u8]) -> Result<VideoCallArgs, input::InputError> {
        let Some(view) = self.source else {
            return input::prepare(self.parts, body, self.job, None);
        };
        let resolve = |id: &str| {
            view.resolve(id)
                .inspect_err(|error| tracing::warn!(%error, "video model lookup failed"))
                .ok()
                .flatten()
        };
        input::prepare(self.parts, body, self.job, Some(&resolve))
    }

    async fn process(&self, args: VideoCallArgs) -> Response {
        let (route_type, call_type) = match self.job {
            Job::Edit => (RouteType::VideoEdit, CallType::AvideoEdit),
            Job::Extension => (RouteType::VideoExtension, CallType::AvideoExtension),
        };
        let client_model = args
            .fields
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let input = PreCallInput {
            data: args.fields,
            request: self.parts,
            key: self.key,
            route_type,
            version: Some(env!("CARGO_PKG_VERSION")),
            model: None,
            skip_guardrails: false,
        };
        let mut prepared = match self.routes.step.pre_call(input).await {
            Ok(result) => result,
            Err(error) => {
                let cause = match error.failure {
                    PreCallFailure::Proxy(proxy) => *proxy,
                    PreCallFailure::RateLimited(limited) => rate_limited_exception(&limited),
                    PreCallFailure::Http { status, detail } => {
                        exception(status, detail.to_string())
                    }
                };
                return handle_exception(self, cause, error.data).await;
            }
        };
        let logging = &self.routes.server.shared.proxy_logging;
        let hook = HookCallType::Known(call_type);
        if let Err(error) = during_call_hook(logging, &mut prepared.data, self.key, hook).await {
            return reply::hook_failure(self, error, prepared.data).await;
        }
        self.execute(prepared, args.uploads, client_model.as_deref())
            .await
    }

    async fn execute(
        &self,
        prepared: PreCallOutput,
        uploads: Vec<VideoUpload>,
        client_model: Option<&str>,
    ) -> Response {
        let Ok((log, request)) = logging_view(&prepared) else {
            return handle_exception(
                self,
                exception(500, "video logging failed".to_owned()),
                prepared.data,
            )
            .await;
        };
        let settings = &self.routes.server.config.sections;
        if let Err(error) =
            mock_params_disallowed(&prepared.data, settings.mock_testing_params.allowed)
        {
            return handle_exception(self, exception(400, error.to_string()), prepared.data).await;
        }
        let id = prepared.logging.litellm_call_id.clone();
        let mut data = prepared.data;
        let args = VideoCallArgs {
            fields: data.clone(),
            uploads,
            specific_deployment: false,
        };
        let result = self.dispatch(args, prepared.logging).await;
        let body = match result {
            Ok(VideoReply::Json(value)) => value,
            Ok(VideoReply::Bytes(_)) => {
                let cause = exception(500, "expected a video object".to_owned());
                return handle_exception(self, cause, data).await;
            }
            Err(error) => return handle_exception(self, reply::dispatch_error(error), data).await,
        };
        let logging = &self.routes.server.shared.proxy_logging;
        match post_call_success_hook(logging, &mut data, self.key, body).await {
            Ok(value) => success(self, &data, value, &id, (log, request, client_model)).await,
            Err(error) => reply::hook_failure(self, error, data).await,
        }
    }

    async fn dispatch(
        &self,
        mut args: VideoCallArgs,
        logging: LoggingState,
    ) -> Result<VideoReply, DispatchError> {
        args.fields.insert(
            "litellm_logging_obj".to_owned(),
            JsonValue::String(logging.litellm_call_id.clone()),
        );
        let session = Arc::new(Session {
            server: Arc::clone(&self.routes.server),
            logging: Arc::new(Mutex::new(logging)),
            deployment: None,
            filename: args.uploads.first().map(|file| file.filename.clone()),
        });
        let routing = self.source.map(|runtime| {
            let sdk = VideoSession::Edits(Arc::<Session>::clone(&session));
            Routing {
                view: Arc::<RouteViews>::clone(&runtime.view),
                calls: runtime.bind(sdk, &args.fields, self.key),
            }
        });
        let request = VideoEditRequest {
            args,
            direct: session,
            routing,
            users: Arc::clone(&self.routes.users),
            user_model: None,
            team: team_id(self.key).map(str::to_owned),
            admin: auth_is_proxy_admin(self.key),
        };
        let context = CallContext::start(CallInputs {
            now: SystemTime::now,
            id: Uuid::new_v4,
            deadline: None,
            privacy: false,
        });
        match self.job {
            Job::Edit => video_edit::execute(request, &context).await,
            Job::Extension => video_extension::execute(request, &context).await,
        }
    }
}
