mod creation;
mod openai;
mod provider_headers;
mod queue;
mod sdk;
mod status;
mod videos;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::video_content_call::{
    VideoContentCaller, handler::ContentTransportHandler,
};
use betterlite_core::api::video_remix_call::shared::VideoCallDeps;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::VideoUpload;
use betterlite_core::api::videos_http_transport::params as video_params;
use betterlite_core::api::videos_http_transport::video_config::Params;
use betterlite_core::operation::video_content::VideoContentRequest;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_http::proxy::pool::ClientPool;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::edenai_common::{EdenAiEnv, PROVIDER};
use betterlite_openai::videos::VideoOptions;
use betterlite_provider::gateway_provider_dispatch::context::EdenLookup;
use betterlite_redact::secret::Redactor;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use tokio::sync::OnceCell;

use self::creation::{Creators, HostedVllm};
use self::openai::OpenAi;
use self::queue::Eden;
use self::sdk::rejected;
use super::with_request_timeout;
use crate::api::vector_file_routes::failure::internal_error;
use crate::api::video_content_remix_routes::{Routes, Startup, mount};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::user_router::video::video_ports;
use crate::app::inference::video_runtime::log::AttemptLog;
use crate::app::inference::video_runtime::studio::{Prepared, Providers, Session};
use crate::app::inference::video_runtime::{VideoRuntime, VideoRuntimeError};
use crate::pre_call::step_port::PreCallOutput;
use crate::state::ServerState;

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
                .map_or(Ok(None), |active| active.resolve_model_name(id))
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

    async fn eden(
        &self,
        selected: bool,
        params: &Params,
        key: Option<&SecretString>,
        mock: Option<&Json>,
    ) -> Result<Eden, VideoRouterError> {
        let env = if selected && matches!(mock, None | Some(Json::Null)) {
            let passed =
                video_params::api_key(key, params).map_err(|error| rejected(error.to_string()))?;
            let base =
                video_params::api_base(params).map_err(|error| rejected(error.to_string()))?;
            let settings = &self.state.config.sections.gateway_provider_keys;
            EdenLookup::Authenticated
                .environment(
                    &self.state.shared.live_secrets,
                    passed.as_ref(),
                    settings.api_key.as_ref(),
                    base,
                )
                .await
                .map_err(|error| eden_failure(&error))?
        } else {
            EdenAiEnv::default()
        };
        Ok(Eden {
            openai: self.caller.providers.clone(),
            env,
        })
    }

    fn prepare<Input>(
        &self,
        fields: VideoOptions,
    ) -> Result<(Input, AttemptLog<'_>), VideoRouterError>
    where
        Input: DeserializeOwned,
    {
        let input = serde_path_to_error::deserialize(JsonValue::Object(fields))
            .map_err(|error| rejected(error.to_string()))?;
        let slot = &self.logging;
        let held = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
        Ok((input, AttemptLog { slot, held }))
    }

    fn env(&self) -> PrePostEnv<'_> {
        PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &self.caller.redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: self.now,
        }
    }

    // Remix and list read the same configs, redactor and timeout
    fn deps<'deps, 'env>(
        &'deps self,
        configs: &'deps Eden,
        logging: &'deps mut LoggingState,
        env: &'deps PrePostEnv<'env>,
    ) -> VideoCallDeps<'deps, 'env> {
        VideoCallDeps {
            configs,
            logging,
            env,
            redactor: &self.caller.redactor,
            request_timeout_seconds: self.caller.request_timeout.as_secs_f64(),
        }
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
    let direct = Arc::new(Calls {
        caller: Arc::clone(caller),
        logging: Mutex::new(Some(Box::new(output.logging))),
        now: state.virtual_key_auth.clock.now().fixed_offset(),
        state: Arc::clone(state),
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
        router: None,
        users: video_ports(state, key),
    }
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let runtime = VideoRuntime::build(state)
        .inspect_err(|error| tracing::error!(%error, "video content and remix unavailable"));
    with_request_timeout(mount(startup(state, runtime)))
}

mod tests;
