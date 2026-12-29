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
use betterlite_openai::edenai_common::EdenAiEnv;
use betterlite_provider::gateway_provider_dispatch::context::DispatchSettings;
use betterlite_redact::secret::Redactor;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::OnceCell;

use self::creation::HostedVllm;
use self::deployments::DeploymentCalls;
use self::openai::OpenAi;
use self::queue::Eden;
use self::sdk::Calls;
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

fn bind(
    state: &ServerState,
    caller: &Arc<Caller>,
    router: Option<Arc<ProxyRouter>>,
    output: PreCallOutput,
    key: &UserAPIKeyAuth,
) -> VideoContentRequest {
    let url_policy = &state.config.sections.user_url_policy;
    let settings = &state.config.sections.gateway_provider_keys;
    let mut eden = EdenAiEnv::from(DispatchSettings::from(settings));
    let configured = &state.config.environment_variables;
    if let Some(key) = configured.get("EDENAI_API_KEY") {
        eden.api_key.clone_from(key);
    }
    if let Some(base) = configured.get("EDENAI_API_BASE") {
        eden.api_base = base.as_ref().map(|value| value.expose_secret().to_owned());
    }
    let direct = Arc::new(Calls {
        caller: Arc::clone(caller),
        logging: Mutex::new(Some(Box::new(output.logging))),
        now: state.virtual_key_auth.clock.now().fixed_offset(),
        model_cost: Arc::clone(&state.shared.model_cost),
        drop_params: state.config.sections.drop_params.policy.global_drop_params,
        eden: Eden {
            openai: caller.providers.clone(),
            env: eden,
        },
        hosted: HostedVllm {
            openai: caller.providers.clone(),
            environment: state.shared.environment.clone(),
            allowed_hosts: url_policy.user_url_allowed_hosts.clone(),
        },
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
