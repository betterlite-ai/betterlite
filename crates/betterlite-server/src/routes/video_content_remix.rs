mod creation;
mod deployments;
mod openai;
mod provider_headers;
mod queue;
mod sdk;
mod status;
mod videos;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_core::api::video_content_call::{
    VideoContentCaller, handler::ContentTransportHandler,
};
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::VideoUpload;
use betterlite_core::api::videos_http_transport::video_config::Params;
use betterlite_core::operation::video_content::VideoContentRequest;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::edenai_common::PROVIDER;
use betterlite_redact::secret::Redactor;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;
use tokio::sync::OnceCell;

use self::creation::{Creators, HostedVllm};
use self::deployments::DeploymentCalls;
use self::openai::OpenAi;
use self::queue::Eden;
use super::with_request_timeout;
use crate::api::vector_file_routes::failure::internal_error;
use crate::api::video_content_remix_routes::{Routes, Startup, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::pre_call::step_port::PreCallOutput;
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::standby::config_router;
use crate::state::ServerState;

type Caller = VideoContentCaller<OpenAi, ContentTransportHandler>;

pub(super) fn services(state: &Arc<ServerState>) -> Routes {
    let server = Arc::clone(state);
    let sdk = caller(state);
    let handle = Arc::clone(&state.shared.router);
    // As in the production pre-call, prefer the live router once startup installs it.
    let standby = if handle.get().is_none() {
        config_router(state)
            .inspect_err(|error| tracing::warn!(%error, "video router could not load"))
            .ok()
    } else {
        None
    };
    let current = move || handle.get().or_else(|| standby.clone());
    let for_calls = current.clone();
    Routes {
        server: Arc::clone(state),
        step: pre_call_step(state),
        resolve: Arc::new(move |id| {
            let Some(router) = current() else {
                return Ok(None);
            };
            let snapshot = router.catalog_snapshot();
            router
                .catalog_queries(&snapshot, &router.indexes_snapshot())
                .lookup
                .resolve_model_name(Some(id))
        }),
        bind: Arc::new(move |output, key| {
            let Some(caller) = sdk.as_ref() else {
                return Err(Box::new(internal_error()));
            };
            Ok(bind(&server, caller, for_calls(), output, key))
        }),
    }
}

fn caller(server: &ServerState) -> Option<Arc<Caller>> {
    let key = server
        .config
        .environment_variables
        .get("OPENAI_API_KEY")
        .cloned()
        .unwrap_or_else(|| {
            server
                .shared
                .environment
                .get("OPENAI_API_KEY")
                .cloned()
                .map(SecretString::from)
        });
    let providers = OpenAi {
        client: server.shared.http.clone(),
        key,
        upload: None,
    };
    let request_timeout =
        Duration::try_from_secs_f64(server.config.sections.routing_timeouts.global.seconds)
            .inspect_err(|error| tracing::error!(%error,"invalid video timeout"))
            .ok()?;
    Some(Arc::new(VideoContentCaller {
        providers,
        handler: ContentTransportHandler,
        redactor: Redactor::clone(&server.redactor),
        request_timeout,
    }))
}

struct Calls {
    state: Arc<ServerState>,
    caller: Arc<Caller>,
    logging: Mutex<Option<Box<LoggingState>>>,
    now: DateTime<FixedOffset>,
}

impl Calls {
    fn creators(&self, eden: Eden, params: &Params, upload: Option<VideoUpload>) -> Creators {
        let policy = &self.state.config.sections.user_url_policy;
        let mut openai = self.caller.providers.clone();
        openai.upload = upload;
        let hosted = HostedVllm {
            openai,
            eden,
            environment: self.state.shared.environment.clone(),
            allowed_hosts: policy.user_url_allowed_hosts.clone(),
        };
        Creators::for_call(hosted, self.now.timestamp(), params)
    }
}

fn eden_failure(error: &SecretTextError) -> VideoRouterError {
    let message = error.to_string();
    let context = ErrorContext {
        message: message.clone(),
        model: None,
        provider: Some(PROVIDER.to_owned()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    VideoRouterError::Mapped {
        class: ErrorClass::InternalServer(Box::new(context)),
        message,
    }
}

fn bind(
    state: &Arc<ServerState>,
    caller: &Arc<Caller>,
    router: Option<Arc<ProxyRouter>>,
    output: PreCallOutput,
    key: &UserAPIKeyAuth,
) -> VideoContentRequest {
    let direct = Arc::new(Calls {
        caller: Arc::clone(caller),
        logging: Mutex::new(Some(Box::new(output.logging))),
        now: state.virtual_key_auth.clock.now().fixed_offset(),
        state: Arc::clone(state),
    });
    let sdk_calls = Arc::clone(&direct);
    let team = team_id(key).map(str::to_owned);
    let mut request = VideoContentRequest {
        fields: output.data,
        uploads: Vec::new(),
        admin_without_team: team.is_none() && auth_is_proxy_admin(key),
        team_id: team.clone(),
        user_model: None,
        direct: sdk_calls,
        view: None,
        router: None,
    };
    if let Some(loaded) = router {
        let calls = Arc::new(DeploymentCalls {
            router: loaded,
            direct,
            team,
        });
        let view = Arc::clone(&calls);
        request.view = Some(view);
        request.router = Some(calls);
    }
    request
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    with_request_timeout(mount(Arc::new(Startup {
        server: Arc::clone(state),
        build: Box::new(services),
        ready: OnceCell::new(),
    })))
}

mod tests;
