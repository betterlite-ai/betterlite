use crate::state::shared::Shared;
use betterlite_config::types::Config;
use betterlite_core::dispatch::{Dispatch, NoRules, log::TracingCallLog};
use betterlite_models::decisions::Json;
use betterlite_provider::provider::embedding::{Adapter, Workers};
use betterlite_reporting::safe_proxy_config::ConfigValue as Value;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_secret_managers::secret_lookup::text_to_bool;
use std::sync::Arc;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_http::error::HttpError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest, EmbeddingResponse};
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::azure_dispatch::call_environment::PrepareWithSecrets as _;
use betterlite_provider::operation::{
    EmbeddingOperation, OperationError, OperationRequest, OperationResult,
};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;

use super::{CallError, Runtimes};
use crate::server::chat_setup::legacy_providers::handler;

pub(crate) fn embedding_error(error: OperationError) -> CallError<EmbeddingError> {
    let route = match error {
        OperationError::Provider { response } => EmbeddingError::Provider { response },
        OperationError::MissingApiKey => EmbeddingError::MissingApiKey,
        OperationError::Encode { source } => EmbeddingError::Encode { source },
        OperationError::Decode { source, .. } => EmbeddingError::Decode { source },
        OperationError::UnavailableAdapter { provider }
        | OperationError::UnsupportedOperation { provider, .. } => {
            EmbeddingError::UnsupportedProvider { model: provider }
        }
        OperationError::UnknownProvider { provider } => {
            EmbeddingError::UnknownProvider { provider }
        }
        OperationError::Timeout => EmbeddingError::Http {
            source: HttpError::Timeout,
        },
        OperationError::TooLarge { limit } => EmbeddingError::Http {
            source: HttpError::TooLarge { limit },
        },
        kept @ (OperationError::Http { .. }
        | OperationError::InvalidHeader { .. }
        | OperationError::TransformRetry(_)
        | OperationError::Parameters { .. }
        | OperationError::RejectedFields { .. }
        | OperationError::Anthropic { .. }) => {
            return CallError::Operation { source: kept };
        }
    };
    CallError::Route(route)
}

// The signature routes/embeddings/provider_route.rs still calls, with no self-hosted runtime in reach.
pub(crate) async fn provider_embedding(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
    azure: &Arc<Composition>,
    regional: Option<&Arc<RegionalRuntime>>,
) -> Result<(EmbeddingResponse, HeaderMap, Duration), CallError<EmbeddingError>> {
    provider_embedding_with(
        executor,
        deployment,
        request,
        Runtimes {
            anthropic: None,
            regional,
            self_hosted: None,
            subscription: None,
            azure,
            logging: None,
            legacy: None,
            system_messages_first: false,
        },
    )
    .await
}

pub(crate) async fn provider_embedding_with(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
    runtimes: Runtimes<'_>,
) -> Result<(EmbeddingResponse, HeaderMap, Duration), CallError<EmbeddingError>> {
    let provider = match Provider::from_deployment(deployment, runtimes.azure) {
        Ok(provider) => provider,
        Err(missing) => return handler::embed(runtimes.legacy, missing, deployment, request).await,
    };
    let mut inputs = runtimes.inputs(deployment);
    if matches!(&provider, Provider::Gemini(_)) {
        studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    }
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: inputs.model.clone(),
        request: request.clone(),
    }));
    let prepared = provider
        .prepare_with_secrets(&operation, &mut inputs, &executor.catalog)
        .await
        .map_err(embedding_error)?;
    let started = Instant::now();
    let client = executor
        .client
        .deployments
        .get(&deployment.model_id)
        .unwrap_or(&executor.client);
    let upstream = provider
        .execute(client, &prepared, &inputs)
        .await
        .map_err(embedding_error)?;
    let upstream_time = started.elapsed();
    let upstream_headers = upstream.headers().clone();
    let result = provider
        .decode(&prepared, upstream)
        .map_err(embedding_error)?;
    let OperationResult::Embedding(response) = result else {
        return Err(CallError::Mismatched);
    };
    Ok((*response, upstream_headers, upstream_time))
}

// main.py L6814-L6816: the explicit key, then GOOGLE_API_KEY or GEMINI_API_KEY, then litellm_settings.api_key, without PALM_API_KEY
fn studio_embedding_settings(inputs: &mut Deployment, settings: &VertexDispatchSettings) {
    if inputs.api_key.is_none() {
        inputs.api_key = settings
            .environment_key
            .clone()
            .or_else(|| settings.generic_api_key.clone());
    }
    if inputs.api_base.is_empty()
        && let Some(base) = settings
            .generic_api_base
            .as_deref()
            .or(settings.gemini_api_base.as_deref())
    {
        base.clone_into(&mut inputs.api_base);
    }
}

pub(crate) struct Bindings {
    pub executor: Arc<ChatExecutor>,
    pub dispatch: Arc<Dispatch>,
    pub workers: Workers,
}
impl Bindings {
    pub(crate) fn new(config: &Config, chat: &ChatExecutor, shared: &Shared) -> Self {
        let mut deployments = chat.deployments.clone();
        let catalog = &chat.model_cost.load().catalog;
        let models = deployments.iter_mut().zip(&config.model_list);
        for (pos, (row, model)) in models.enumerate() {
            if model.model_info.id.is_none()
                && Adapter::select(row, catalog).is_some()
                && let Some(Value::List(rows)) = config.document.values.get("model_list")
                && let Some(Value::Object(entry)) = rows.get(pos)
                && let Some(params) = entry.get("litellm_params")
                && let Json::Object(fields) = resolved(params, Some(shared))
            {
                row.model_id = generate_model_id(&row.model_group, &fields);
            }
        }
        let log = Arc::new(TracingCallLog);
        let dispatch = Dispatch::new(deployments.clone(), Arc::new(NoRules), log);
        let rng = chat.random.lock().unwrap_or_else(PoisonError::into_inner);
        let executor = Arc::new(ChatExecutor {
            deployments,
            client: chat.client.clone(),
            vertex_dispatch_settings: chat.vertex_dispatch_settings.clone(),
            vertex_chat: None,
            model_cost: Arc::clone(&chat.model_cost),
            catalog: chat.catalog.clone(),
            random: Mutex::new(rng.clone()),
            clock: chat.clock,
            next_id: chat.next_id,
            mock: chat.mock.clone(),
            mock_chat: chat.mock_chat,
            mock_embedding: chat.mock_embedding,
            redactor: chat.redactor.clone(),
        });
        Self {
            executor,
            dispatch: Arc::new(dispatch),
            workers: Workers::default(),
        }
    }
}
fn resolved(value: &Value, env: Option<&Shared>) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(flag) => Json::Bool(*flag),
        Value::Number(number) => Json::Number(number.clone()),
        Value::Text(text) => {
            if let (Some(key), Some(state)) = (text.strip_prefix("os.environ/"), env) {
                return state.environment.get(key).map_or(Json::Null, |v| {
                    text_to_bool(v).map_or_else(|| Json::Text(v.clone()), Json::Bool)
                });
            }
            Json::Text(text.clone())
        }
        Value::List(items) => {
            let entries = items
                .iter()
                .map(|v| resolved(v, env.filter(|_| matches!(v, Value::Object(_)))));
            Json::List(entries.collect())
        }
        Value::Object(map) => {
            let items = map.iter().map(|(k, v)| (k.clone(), resolved(v, env)));
            Json::Object(items.collect())
        }
    }
}
mod tests;
