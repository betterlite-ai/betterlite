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
use betterlite_core::operation::video_content::VideoContentRequest;
use betterlite_redact::secret::Redactor;
use secrecy::SecretString;
use tokio::sync::OnceCell;

use self::creation::HostedVllm;
use self::deployments::DeploymentCalls;
use self::openai::OpenAi;
use self::sdk::Calls;
use super::with_request_timeout;
use crate::api::vector_file_routes::failure::internal_error;
use crate::api::video_content_remix_routes::{Routes, Startup, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::video_runtime::studio::{Prepared, Providers, Session};
use crate::app::inference::video_runtime::{VideoRuntime, VideoRuntimeError};
use crate::pre_call::step_port::PreCallOutput;
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_openai::videos::VideoOptions;

type Caller = VideoContentCaller<OpenAi, ContentTransportHandler>;

pub(super) fn services(state: &Arc<ServerState>) -> Routes {
    let server = Arc::clone(state);
    let sdk = caller(state);
    Routes {
        server: Arc::clone(state),
        step: pre_call_step(state),
        resolve: Arc::new(|_id| Ok(None)),
        bind: Arc::new(move |output, key| {
            let Some(caller) = sdk.as_ref() else {
                return Err(Box::new(internal_error()));
            };
            Ok(bind(&server, caller, None, output, key))
        }),
    }
}

pub(super) fn startup(
    state: &Arc<ServerState>,
    runtime: Result<Option<VideoRuntime>, VideoRuntimeError>,
) -> Arc<Startup> {
    let build = move |server: &Arc<ServerState>| {
        let mut routes = services(server);
        let Ok(active) = &runtime else {
            routes.bind = Arc::new(|_output, _key| Err(Box::new(internal_error())));
            return routes;
        };
        if let Some(resolver) = active.clone() {
            routes.resolve = Arc::new(move |id| resolver.resolve(id));
        }
        let direct = routes.bind;
        let handle = active.clone();
        routes.bind = Arc::new(move |output, key| {
            let mut request = direct(output, key)?;
            if let Some(runtime_ref) = &handle {
                runtime_ref.bind_jobs(&mut request);
            }
            Ok(request)
        });
        routes
    };
    Arc::new(Startup {
        server: Arc::clone(state),
        build: Box::new(build),
        ready: OnceCell::new(),
    })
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

impl Session for Calls {
    fn prepare_generation(&self, fields: VideoOptions) -> Result<Prepared<'_>, VideoRouterError> {
        let (input, logging) = self.prepare(fields)?;
        Ok(Prepared {
            input,
            logging,
            env: self.env(),
        })
    }
}

fn bind(
    state: &Arc<ServerState>,
    caller: &Arc<Caller>,
    router: Option<Arc<ProxyRouter>>,
    output: PreCallOutput,
    key: &UserAPIKeyAuth,
) -> VideoContentRequest {
    let url_policy = &state.config.sections.user_url_policy;
    let direct = Arc::new(Calls {
        caller: Arc::clone(caller),
        logging: Mutex::new(Some(Box::new(output.logging))),
        now: state.virtual_key_auth.clock.now().fixed_offset(),
        model_cost: Arc::clone(&state.shared.model_cost),
        drop_params: state.config.sections.drop_params.policy.global_drop_params,
        hosted: HostedVllm {
            openai: caller.providers.clone(),
            environment: state.shared.environment.clone(),
            allowed_hosts: url_policy.user_url_allowed_hosts.clone(),
        },
    });
    let team = team_id(key).map(str::to_owned);
    let mut request = VideoContentRequest {
        fields: output.data,
        uploads: Vec::new(),
        admin_without_team: team.is_none() && auth_is_proxy_admin(key),
        team_id: team,
        user_model: None,
        direct: Arc::new(Providers {
            state: Arc::clone(state),
            other: Arc::<Calls>::clone(&direct),
        }),
        view: None,
        router: None,
    };
    if let Some(loaded) = router {
        bind_deployment(&mut request, loaded, direct);
    }
    request
}

fn bind_deployment(
    request: &mut VideoContentRequest,
    router: Arc<ProxyRouter>,
    direct: Arc<Calls>,
) {
    let calls = Arc::new(DeploymentCalls {
        router,
        direct,
        team: request.team_id.clone(),
    });
    let view = Arc::clone(&calls);
    request.view = Some(view);
    request.router = Some(calls);
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let runtime = VideoRuntime::build(state)
        .inspect_err(|error| tracing::error!(%error, "video content and remix unavailable"));
    with_request_timeout(mount(startup(state, runtime)))
}

mod tests;
