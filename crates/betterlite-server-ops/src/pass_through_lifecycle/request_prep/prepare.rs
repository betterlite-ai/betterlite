use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use betterlite_auth::auth_request_models::sources::DispatchContext;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::passthrough_request_policies::Settings;
use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_core::api::request_setup_options::{
    CallbackVarsDecryption, RequestSetupOptions, RequestSetupSettings,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::pool::PoolError;
use betterlite_logging::private_json::safe_json::{DEFAULT_MAX_RECURSE_DEPTH, safe_dumps};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use url::Url;
use uuid::Uuid;

use super::errors::{LoggingFailure, PassThroughError, PrepareFailure};
use super::flow::{
    InitRequest, Inputs, Logged, Progress, Started, close_call, open, record_details,
};
use super::logging::{
    LoggingObjectFactory, LoggingObjectSpec, PASS_THROUGH_FUNCTION_ID, PassThroughLoggingObject,
};
use super::steps::{logging_payload, strip_litellm_keys, to_request_data, upstream_client};
use super::types::{IncomingRequest, PassThroughArgs, PreCallInput, PreparedRequest, ProxyHooks};
use crate::config_overlay_port::runtime_overrides::url_policy::LiveProviderHosts;
use betterlite_server_guardrails::failure_hook::lift::PASS_THROUGH_CALL_TYPE;
use betterlite_server_passthrough::passthrough::callbacks::resolve_team_callback_wiring;
use betterlite_server_passthrough::passthrough::request_context::{
    PassThroughInit, PassThroughKwargs, PassThroughRequest, PassthroughLoggingObj,
    init_pass_through_kwargs,
};

pub struct PassThroughDeps {
    pub hooks: Arc<dyn ProxyHooks>,
    pub client_pool: Arc<dyn PassThroughClientPool>,
    pub config: Settings,
    pub logs: Arc<dyn LoggingObjectFactory>,
    pub redactor: Arc<Redactor>,
    pub destinations: LiveProviderHosts,
}

pub trait PassThroughClientPool: Send + Sync {
    fn client(&self, timeout: Duration) -> Result<ProxiedClient, PoolError>;
}

pub struct RequestPrep {
    deps: PassThroughDeps,
    callbacks: RwLock<RequestSetupOptions<(), PlaintextDecryption, BTreeMap<String, String>>>,
    paths: BTreeSet<String>,
}

impl RequestPrep {
    #[must_use]
    pub const fn new(deps: PassThroughDeps) -> Self {
        let callbacks = RequestSetupOptions {
            settings: RequestSetupSettings {
                callback_disabling: false,
                missing_session_id: None,
                otel_v2_enabled: false,
                default_team_settings: Vec::new(),
                allowed_hosts: Vec::new(),
            },
            session_ids: (),
            decryption: PlaintextDecryption,
            environment: BTreeMap::<String, String>::new(),
        };
        Self {
            deps,
            callbacks: RwLock::new(callbacks),
            paths: BTreeSet::new(),
        }
    }

    pub fn prepare(
        &self,
        args: &PassThroughArgs,
        req: &IncomingRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<PreparedRequest, PrepareFailure> {
        let mut progress = Progress::new(Uuid::new_v4().to_string());
        let url = Url::parse(&args.target)
            .map_err(|source| progress.fail(PassThroughError::Url { source }))?;
        progress.url = Some(url.clone());
        let inputs = open(args, req, auth, url, &mut progress)?;
        let logging = self.create_logging(args, &inputs, &mut progress)?;
        let body = self.pre_call_body(auth, &inputs, &logging, &mut progress)?;
        let logged = Logged {
            inputs,
            logging,
            body,
        };
        let started = self.start_call(args, req, logged, &mut progress)?;
        close_call(args, started, &mut progress, &self.deps.redactor)
    }

    fn create_logging(
        &self,
        args: &PassThroughArgs,
        inputs: &Inputs,
        progress: &mut Progress,
    ) -> Result<Arc<PassThroughLoggingObject>, PrepareFailure> {
        let team_callbacks = resolve_team_callback_wiring(
            &self.deps.destinations.refresh(&self.callbacks),
            &inputs.key.principal,
            PASS_THROUGH_CALL_TYPE,
        );
        let message =
            safe_dumps(&inputs.body, DEFAULT_MAX_RECURSE_DEPTH, None).map_err(|source| {
                progress.fail(PassThroughError::Logging {
                    source: LoggingFailure::Dump { source },
                })
            })?;
        let spec = LoggingObjectSpec {
            model: &inputs.model,
            message: &message,
            stream: false,
            call_type: PASS_THROUGH_CALL_TYPE,
            start_time: inputs.start_time,
            call_id: &inputs.call_id,
            function_id: PASS_THROUGH_FUNCTION_ID,
            team_callbacks: &team_callbacks,
        };
        let logging = self
            .deps
            .logs
            .create(&spec)
            .map_err(|error| progress.fail(error))?;
        logging
            .passthrough_guardrails_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&args.guardrails_config);
        progress.logging_obj = Some(Arc::clone(&logging));
        Ok(logging)
    }

    fn pre_call_body(
        &self,
        auth: &UserAPIKeyAuth,
        inputs: &Inputs,
        logging: &Arc<PassThroughLoggingObject>,
        progress: &mut Progress,
    ) -> Result<JsonMap, PrepareFailure> {
        let input = PreCallInput {
            auth,
            body: &inputs.body,
            logging_obj: logging,
            call_type: PASS_THROUGH_CALL_TYPE,
            endpoint_type: inputs.endpoint_type,
        };
        let body = self
            .deps
            .hooks
            .pre_call_hook(input)
            .map_err(|error| progress.fail(error))?;
        progress.body = Some(body.clone());
        Ok(body)
    }

    fn start_call(
        &self,
        args: &PassThroughArgs,
        req: &IncomingRequest,
        logged: Logged,
        progress: &mut Progress,
    ) -> Result<Started, PrepareFailure> {
        let Logged {
            inputs,
            logging,
            body: hooked,
        } = logged;
        let (timeout, client) =
            upstream_client(&self.deps, args).map_err(|error| progress.fail(error))?;
        let mut body = hooked.clone();
        strip_litellm_keys(&mut body);
        let payload =
            logging_payload(args, req, &inputs.url, &body).map_err(|error| progress.fail(error))?;
        let init = InitRequest {
            args,
            req,
            inputs: &inputs,
            body: &hooked,
            payload: &payload,
            logging: &logging,
        };
        let kwargs = self.build_kwargs(&init, progress)?;
        Ok(Started {
            inputs,
            body,
            logging,
            timeout,
            client,
            payload,
            kwargs,
            signed_raw_body: req.signed_raw_body.clone(),
            custom_llm_provider: args.custom_llm_provider.clone(),
        })
    }

    fn build_kwargs(
        &self,
        request: &InitRequest<'_>,
        progress: &mut Progress,
    ) -> Result<PassThroughKwargs, PrepareFailure> {
        let parsed_body = to_request_data(request.body).map_err(|error| progress.fail(error))?;
        let mut scratch = PassthroughLoggingObj::default();
        let dispatch = DispatchContext {
            endpoint_marker: Some(true),
            path_params: &self.paths,
        };
        let init = PassThroughInit {
            request: PassThroughRequest {
                url: request.inputs.url.as_str(),
                method: request.req.method.as_str(),
                headers: &request.req.headers,
                deployment_model_info: None,
            },
            user_api_key_dict: &request.inputs.key,
            passthrough_logging_payload: request.payload.clone(),
            logging_obj: &mut scratch,
            parsed_body: Some(parsed_body),
            litellm_call_id: Some(request.inputs.call_id.clone()),
            dispatch: &dispatch,
        };
        let kwargs = init_pass_through_kwargs(init).map_err(|source| progress.context(source))?;
        progress.kwargs = Some(kwargs.clone());
        record_details(
            request.args,
            request.logging,
            &scratch.model_call_details,
            &kwargs,
            request.inputs,
        )
        .map_err(|error| progress.fail(error))?;
        Ok(kwargs)
    }
}

struct PlaintextDecryption;

impl CallbackVarsDecryption for PlaintextDecryption {
    fn decrypt(&self, metadata: &Metadata) -> Metadata {
        metadata.clone()
    }
}
