use std::sync::{Arc, PoisonError};

use betterlite_config::sections::openai_credentials::DEFAULT_API_BASE;
use betterlite_http::user_url::httpx_url::HttpxUrl;
use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::logging_state::updates::{CallUpdate, update_environment_variables};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::Provider;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_sdk::completion_call::request::dispatch_model_id;
use betterlite_sdk::completion_call::target_async::AsyncCompletionTarget;
use betterlite_sdk::completion_request::ports::{CompletionLogging, EnvironmentUpdate};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::{Deadline, Runtime};

use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::router_completion::chat_target::{ChatTarget, Leg};
use crate::routes::chat::streaming::ChatCalls;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

pub(super) const ASYNC_CALL: &str = "acompletion";

// litellm.acompletion without a router: the direct path over the process's one ChatCalls
pub(crate) fn direct_target(state: &ServerState, calls: Arc<ChatCalls>) -> ChatTarget {
    let rows = RowInputs::new(
        &state.config,
        state.shared.environment.clone(),
        Arc::clone(&calls.executor.model_cost),
        Arc::clone(&state.azure_runtime.composition),
    );
    ChatTarget {
        client: Arc::new(Client::over_calls(state, calls)),
        rows: Arc::new(rows),
        leg: Leg::Async,
    }
}

// main.py marks the logging object asynchronous only when the provider environment is ready.
struct SdkEnvironment<'call> {
    handle: &'call LoggingHandle,
    base: LoggedBase<'call>,
}

pub(super) enum LoggedBase<'call> {
    OpenAi(&'call [String]),
    Other(String),
}

impl LoggedBase<'_> {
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

impl CompletionLogging for SdkEnvironment<'_> {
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
            tracing::error!(%error, "could not record the SDK call environment");
        }
    }
}

// ChatTarget's direct path uses a no-op logging port, so this call binds the handle to the SDK preparation step
pub(crate) async fn sdk_acompletion(
    target: &ChatTarget,
    runtime: &Runtime,
    handle: &LoggingHandle,
    arguments: &RequestMap,
) -> Result<CallOutcome, CallError> {
    // Keep function_setup's empty base until preparation can supply the masked client URL.
    let mut deployment = target.pick(arguments)?;
    deployment.model_id = dispatch_model_id(arguments, &deployment.model_id);
    let client = &target.client;
    let bridge = client.bridge();
    let deadline = Deadline(deployment.timeout);
    // Use the same ordered defaults as the picker when the SDK provides no explicit base.
    let environment = SdkEnvironment {
        handle,
        base: match &deployment.provider {
            Provider::OpenAi { .. } => LoggedBase::OpenAi(&target.rows.defaults.api_bases),
            Provider::Unsupported { .. } => LoggedBase::Other(deployment.api_base.clone()),
        },
    };
    let calls = Arc::clone(&client.calls);
    let mut inner = client.target(deployment, &bridge, &deadline, calls)?;
    inner.ports.logging = &environment;
    let completion = AsyncCompletionTarget {
        inner,
        callbacks: &[],
        fake_stream: runtime,
    };
    completion.call(arguments.clone(), Some(handle)).await
}
