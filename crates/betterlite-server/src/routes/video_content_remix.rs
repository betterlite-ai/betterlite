mod creation;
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
use betterlite_core::operation::video_content::{VideoContentRequest, VideoPorts};
use betterlite_http::proxy::pool::ClientPool;
use betterlite_redact::secret::Redactor;
use secrecy::SecretString;
use tokio::sync::OnceCell;

use self::creation::HostedVllm;
use self::openai::OpenAi;
use self::queue::Eden;
use self::sdk::Calls;
use super::with_request_timeout;
use crate::api::vector_file_routes::failure::internal_error;
use crate::api::video_content_remix_routes::{Routes, Startup, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::user_router::UserRouterSource;
use crate::app::inference::video_runtime::studio::{Prepared, Providers, Session};
use crate::app::inference::video_runtime::{VideoRuntime, VideoRuntimeError};
use crate::pre_call::step_port::PreCallOutput;
use crate::state::ServerState;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_openai::videos::VideoOptions;

type Caller = VideoContentCaller<OpenAi, ContentTransportHandler>;

fn services(
    state: &Arc<ServerState>,
    runtime: &Result<Option<VideoRuntime>, VideoRuntimeError>,
) -> Routes {
    let server = Arc::clone(state);
    let sdk = runtime.is_ok().then(|| caller(state)).flatten();
    let handle = runtime.as_ref().ok().and_then(Option::as_ref).cloned();
    let resolver = handle.clone();
    // The global client already exists. The two explicit verification policies share this pool.
    let pool = Arc::new(ClientPool::new(2, state.shared.http.limits));
    Routes {
        server: Arc::clone(state),
        step: pre_call_step(state),
        resolve: Arc::new(move |id| {
            resolver
                .as_ref()
                .map_or(Ok(None), |active| active.resolve(id))
        }),
        bind: Arc::new(move |output, key| {
            let Some(caller) = sdk.as_ref() else {
                return Err(Box::new(internal_error()));
            };
            let mut request = bind(&server, caller, output, key, Arc::clone(&pool));
            if let Some(active) = &handle {
                active.bind_jobs(&mut request, key);
            }
            Ok(request)
        }),
    }
}

pub(super) fn startup(
    state: &Arc<ServerState>,
    runtime: Result<Option<VideoRuntime>, VideoRuntimeError>,
) -> Arc<Startup> {
    Arc::new(Startup {
        server: Arc::clone(state),
        build: Box::new(move |server| services(server, &runtime)),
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
    output: PreCallOutput,
    key: &UserAPIKeyAuth,
    pool: Arc<ClientPool>,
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
            eden: Eden::configured(&caller.providers, &state.config),
            environment: state.shared.environment.clone(),
            allowed_hosts: url_policy.user_url_allowed_hosts.clone(),
        },
    });
    let team = team_id(key).map(str::to_owned);
    VideoContentRequest {
        fields: output.data,
        uploads: Vec::new(),
        admin_without_team: team.is_none() && auth_is_proxy_admin(key),
        team_id: team,
        user_model: None,
        direct: Arc::new(Providers {
            state: Arc::clone(state),
            other: direct,
            pool,
        }),
        view: None,
        // LiteLLM runs the user_config branch with or without a router; bind_jobs adds the proxy's
        router: Some(VideoPorts {
            proxy: None,
            users: Arc::new(UserRouterSource {
                state: Arc::clone(state),
            }),
        }),
    }
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let runtime = VideoRuntime::build(state)
        .inspect_err(|error| tracing::error!(%error, "video content and remix unavailable"));
    with_request_timeout(mount(startup(state, runtime)))
}

mod tests;
