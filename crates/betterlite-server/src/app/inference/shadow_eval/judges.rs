use std::sync::{Arc, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::openai_credentials::DEFAULT_API_BASE;
use betterlite_http::user_url::httpx_url::HttpxUrl;
use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::logging_state::updates::{CallUpdate, update_environment_variables};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::Provider;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock as _};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_sdk::completion_call::request::dispatch_model_id;
use betterlite_sdk::completion_call::target_async::AsyncCompletionTarget;
use betterlite_sdk::completion_request::ports::{CompletionLogging, EnvironmentUpdate};
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_server_inference::judge_targets::call::JudgeCall;
use betterlite_server_inference::judge_targets::error::JudgeDispatchError;
use betterlite_server_inference::judge_targets::router::JudgeRouter;
use betterlite_server_inference::judge_targets::sdk::JudgeSdk;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::{Deadline, Runtime};

use super::leg_logging::LegLogging;
use super::router_call::routed_body;
use super::{ShadowRoutersError, build_logging};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::route_ports::router_metadata;
use crate::app::inference::router_completion::RouterPortError;
use crate::app::inference::router_completion::chat_target::{ChatTarget, Leg};
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

const ROUTER_STREAM: &str = "the judge router call answered a stream";
const SDK_STREAM: &str = "the judge SDK call answered a stream";
const ASYNC_CALL: &str = "acompletion";

// the router judge keeps the router it was resolved from, so one judge call never mixes two routers
pub struct RouterJudge {
    pub(crate) router: Arc<ProxyRouter>,
    pub(crate) completion: RouterCompletion,
    pub(crate) logging: Arc<LegLogging>,
}

// litellm.acompletion for a public model name no deployment serves
pub struct SdkJudge {
    target: ChatTarget,
    metadata: AttemptMetadata,
    runtime: Runtime,
    logging: Arc<LegLogging>,
}

enum JudgeArm<'arm> {
    Router(&'arm RouterJudge),
    Sdk(&'arm SdkJudge),
}

pub fn judge_sdk(state: &Arc<ServerState>) -> Result<SdkJudge, ShadowRoutersError> {
    let calls = state.chat_calls().map_err(RouterPortError::Calls)?;
    let rows = RowInputs::new(
        &state.config,
        state.shared.environment.clone(),
        Arc::clone(&calls.executor.model_cost),
        Arc::clone(&state.azure_runtime.composition),
    );
    let target = ChatTarget {
        client: Arc::new(Client::over_calls(state, calls)),
        rows: Arc::new(rows),
        leg: Leg::Async,
    };
    Ok(SdkJudge {
        target,
        metadata: router_metadata(state)
            .map_err(|error| ShadowRoutersError::Metadata(Box::new(error)))?,
        runtime: Runtime {
            start: Instant::now(),
        },
        logging: build_logging(state)?,
    })
}

async fn judge_dispatch(arm: JudgeArm<'_>, call: JudgeCall) -> Result<Json, JudgeDispatchError> {
    let mut arguments = call.arguments().map_err(|error| JudgeDispatchError {
        message: error.to_string(),
    })?;
    let message = match arm {
        JudgeArm::Router(judge) => {
            match routed_body(&judge.completion, &judge.logging, arguments, ROUTER_STREAM).await {
                Ok(body) => return Ok(body),
                Err(error) => error.to_string(),
            }
        }
        JudgeArm::Sdk(judge) => match judge.logging.start_dispatch(&mut arguments) {
            Ok(handle) => return judge.dispatch(&handle, &arguments).await,
            Err(error) => error.to_string(),
        },
    };
    Err(JudgeDispatchError { message })
}

#[async_trait]
impl JudgeRouter for RouterJudge {
    fn resolved_litellm_models(&self, model: &str, team_id: Option<&str>) -> Vec<String> {
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        let queries = self.router.catalog_queries(&snapshot, &indexes);
        match queries.resolved_litellm_models(model, team_id) {
            Ok(models) => models,
            Err(error) => {
                tracing::debug!(%error, model, "the judge model's router lookup failed");
                Vec::new()
            }
        }
    }

    async fn acompletion(&self, call: JudgeCall) -> Result<Json, JudgeDispatchError> {
        judge_dispatch(JudgeArm::Router(self), call).await
    }
}

#[async_trait]
impl JudgeSdk for SdkJudge {
    async fn acompletion(&self, call: JudgeCall) -> Result<Json, JudgeDispatchError> {
        judge_dispatch(JudgeArm::Sdk(self), call).await
    }
}

// main.py marks the logging object asynchronous only when the provider environment is ready.
struct JudgeEnvironment<'call> {
    handle: &'call LoggingHandle,
    base: JudgeBase<'call>,
}

pub(super) enum JudgeBase<'call> {
    OpenAi(&'call [String]),
    Other(String),
}

impl JudgeBase<'_> {
    pub(super) fn logged(&self, prepared: Option<&str>) -> String {
        let defaults = match self {
            Self::OpenAi(defaults) => defaults,
            Self::Other(base) => return mask_api_base(base),
        };
        // HTTPX needs the original spelling. The transport URL has already encoded apostrophes.
        let resolved = prepared
            .into_iter()
            .chain(defaults.iter().map(String::as_str))
            .find(|candidate| !candidate.is_empty())
            .unwrap_or(DEFAULT_API_BASE);
        logged_openai_base(resolved)
    }
}

fn logged_openai_base(resolved: &str) -> String {
    let Ok(mut base) = HttpxUrl::parse(resolved) else {
        return mask_api_base(resolved);
    };
    // OpenAI appends to HTTPX raw_path, which includes the query and uses "/" for an empty path.
    match &mut base.query {
        Some(query) if !query.ends_with('/') => {
            if base.path.is_empty() {
                base.path.push('/');
            }
            query.push('/');
        }
        None if !base.path.is_empty() && !base.path.ends_with('/') => base.path.push('/'),
        Some(_) | None => {}
    }
    mask_api_base(&base.href())
}

impl CompletionLogging for JudgeEnvironment<'_> {
    fn update_environment(&self, update: &EnvironmentUpdate<'_>) {
        let provider = update
            .custom_llm_provider
            .map_or(Json::Null, |name| Json::Text(name.to_owned()));
        let api_base = self.base.logged(update.litellm_params.api_base.as_deref());
        let params = RequestMap::from([
            (ASYNC_CALL.to_owned(), Json::Bool(true)),
            ("api_base".to_owned(), Json::Text(api_base)),
            ("custom_llm_provider".to_owned(), provider.clone()),
            (
                "drop_params".to_owned(),
                update
                    .litellm_params
                    .drop_params
                    .map_or(Json::Null, Json::Bool),
            ),
        ]);
        let details = CallUpdate {
            model: Some(update.model.to_owned()),
            user: update.user.map(str::to_owned),
            optional_params: update.optional_params.clone(),
            additional_params: RequestMap::from([("custom_llm_provider".to_owned(), provider)]),
        };
        let mut state = self
            .handle
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Err(error) = update_environment_variables(&mut state, &params, details) {
            tracing::error!(%error, "could not record the judge environment");
        }
    }
}

impl SdkJudge {
    // ChatTarget's direct path uses a no-op logging port. Bind this leg to the SDK preparation step.
    async fn call(
        &self,
        handle: &LoggingHandle,
        arguments: &RequestMap,
    ) -> Result<CallOutcome, CallError> {
        // Keep function_setup's empty base until preparation can supply the masked client URL.
        let mut deployment = self.target.pick(arguments)?;
        deployment.model_id = dispatch_model_id(arguments, &deployment.model_id);
        let client = &self.target.client;
        let bridge = client.bridge();
        let deadline = Deadline(deployment.timeout);
        // Use the same ordered defaults as the picker when the SDK provides no explicit base.
        let environment = JudgeEnvironment {
            handle,
            base: match &deployment.provider {
                Provider::OpenAi { .. } => JudgeBase::OpenAi(&self.target.rows.defaults.api_bases),
                Provider::Unsupported { .. } => JudgeBase::Other(deployment.api_base.clone()),
            },
        };
        let calls = Arc::clone(&client.calls);
        let mut inner = client.target(deployment, &bridge, &deadline, calls)?;
        inner.ports.logging = &environment;
        let completion = AsyncCompletionTarget {
            inner,
            callbacks: &[],
            fake_stream: &self.runtime,
        };
        completion.call(arguments.clone(), Some(handle)).await
    }

    async fn dispatch(
        &self,
        handle: &LoggingHandle,
        arguments: &RequestMap,
    ) -> Result<Json, JudgeDispatchError> {
        let (start, model) = {
            let state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
            (state.start_time, state.model.clone())
        };
        let outcome = self.call(handle, arguments).await;
        let times = CallTimes {
            start,
            end: self.runtime.now(),
        };
        let error = match outcome {
            Ok(CallOutcome::Response(mut body)) => {
                let update = MetadataUpdate {
                    logging: Some(handle),
                    call_type: ASYNC_CALL,
                    model: Some(&model),
                    request: arguments,
                    times,
                    answer: None,
                };
                update_answer(&self.metadata, &mut body, update).await;
                return Ok(self.logging.served(handle, body, times.end));
            }
            Ok(CallOutcome::ChatStream(_) | CallOutcome::ResponsesStream(_)) => {
                CallError::from(plain_error(SDK_STREAM))
            }
            Err(error) => error,
        };
        self.logging.failed(handle, &error, times).await;
        Err(JudgeDispatchError {
            message: error.to_string(),
        })
    }
}
