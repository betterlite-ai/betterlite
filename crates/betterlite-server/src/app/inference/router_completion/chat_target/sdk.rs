use std::sync::{Arc, PoisonError};
use std::time::Instant;

use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::logging_state::updates::{CallUpdate, update_environment_variables};
use betterlite_models::decisions::Json;
use betterlite_models::params::{ParameterError, ParameterMapping};
use betterlite_models::resolution::{ResolutionError, ResolutionRequest, ResolvedModel, resolve};
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_call::target_async::AsyncCompletionTarget;
use betterlite_sdk::completion_request::ports::{
    ChatPolicy, CompletionLogging, EnvironmentUpdate, ModelMetadata, ParameterMappingRequest,
    ProviderLookup,
};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::{Deadline, Runtime};

use super::{ChatTarget, Leg};
use crate::app::inference::completion_target::targets::Attempt;
use crate::routes::chat::streaming::ChatCalls;

struct Prepared<'call>(Option<&'call LoggingHandle>);

impl CompletionLogging for Prepared<'_> {
    fn update_environment(&self, prepared: &EnvironmentUpdate<'_>) {
        let Some(handle) = self.0 else {
            return;
        };
        let mut params = RequestMap::new();
        let call = prepared.litellm_params;
        if let Some(base) = &call.api_base {
            params.insert("api_base".to_owned(), Json::Text(mask_api_base(base)));
        }
        // The logging handle merges updates, so an absent ID must clear the previous attempt's value.
        for (key, value) in [
            ("litellm_session_id", &call.litellm_session_id),
            ("litellm_trace_id", &call.litellm_trace_id),
        ] {
            params.insert(key.to_owned(), value.clone().map_or(Json::Null, Json::Text));
        }
        if let Some(flag) = call.no_log {
            params.insert("no-log".to_owned(), Json::Bool(flag));
        }
        let mut additional_params = RequestMap::new();
        if let Some(provider) = prepared.custom_llm_provider {
            let value = Json::Text(provider.to_owned());
            params.insert("custom_llm_provider".to_owned(), value.clone());
            additional_params.insert("custom_llm_provider".to_owned(), value);
        }
        let update = CallUpdate {
            model: Some(prepared.model.to_owned()),
            user: prepared.user.map(str::to_owned),
            optional_params: prepared.optional_params.clone(),
            additional_params,
        };
        let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(error) = update_environment_variables(&mut state, &params, update) {
            tracing::error!(%error, "could not record the prepared completion");
        }
    }
}

impl ModelMetadata for ChatTarget {
    fn resolve_provider(
        &self,
        lookup: &ProviderLookup<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        let tables = &self.rows.tables;
        let snapshot = tables.model_cost.load();
        let mut context = tables.context(&snapshot);
        context.globals.clone_from(&self.rows.globals);
        resolve(
            &ResolutionRequest {
                model: lookup.model,
                custom_llm_provider: lookup.custom_llm_provider,
                api_base: lookup.api_base,
                api_key: lookup.api_key,
            },
            &context,
        )
    }

    fn chat_policy<'config>(
        &'config self,
        model: &str,
        provider: &str,
        base: Option<&str>,
    ) -> ChatPolicy<'config> {
        self.client.metadata.chat_policy(model, provider, base)
    }

    fn parameter_mapping(
        &self,
        request: &ParameterMappingRequest<'_>,
    ) -> Result<ParameterMapping, ParameterError> {
        self.client.metadata.parameter_mapping(request)
    }
}

// A direct call or a router alias can have a different dispatch key from the identity already logged on the request.
fn set_dispatch_key(request: &mut RequestMap, id: &str) {
    if model_info_id(request) == Some(id) {
        return;
    }
    let mut info = match request.shift_remove("model_info") {
        Some(Json::Object(fields)) => fields,
        Some(Json::Null | Json::Text(_) | Json::Bool(_) | Json::List(_) | Json::Number(_))
        | None => RequestMap::new(),
    };
    info.insert("id".to_owned(), Json::Text(id.to_owned()));
    request.insert("model_info".to_owned(), Json::Object(info));
}

impl ChatTarget {
    pub(super) async fn dispatch(
        &self,
        mut request: RequestMap,
        logging: Option<&LoggingHandle>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let deployment = self.pick(&request)?;
        set_dispatch_key(&mut request, &deployment.model_id);
        let bridge = self.client.bridge();
        let deadline = Deadline(deployment.timeout);
        let prepared = Prepared(logging);
        let calls = Arc::<ChatCalls>::clone(&self.client.calls);
        let mut inner = self.client.target(deployment, &bridge, &deadline, calls)?;
        inner.ports.logging = &prepared;
        inner.ports.model_metadata = self;
        let fake = Runtime {
            start: Instant::now(),
        };
        let asynchronous;
        let target: &dyn CallTarget = match self.leg {
            Leg::Async => {
                asynchronous = AsyncCompletionTarget {
                    inner,
                    callbacks: &[],
                    fake_stream: &fake,
                };
                &asynchronous
            }
            Leg::Blocking => &inner,
        };
        match attempt {
            Attempt::Call => target.call(request, logging).await,
            Attempt::Retry => target.retry(request, logging).await,
        }
    }
}
