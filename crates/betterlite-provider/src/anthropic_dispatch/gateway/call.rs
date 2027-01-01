use std::collections::BTreeMap;
use std::io::Error as IoError;

use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::anthropic_http_stream::error::StreamFailure;
use betterlite_anthropic::chat_call::ChatOutcome;
use betterlite_anthropic::response::wire::ResponseEnvelope;
use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::text_completion_execution::http::headers::{HeaderSecret, Headers};
use betterlite_prompts::anthropic_invokes::file_blocks::RemoteFileBlocks;
use betterlite_tokenizer::engine::Engine;
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::Error as JsonError;
use uuid::Uuid;

use crate::anthropic_dispatch::AnthropicPrepared;
use crate::anthropic_dispatch::base::Surface;
use crate::anthropic_dispatch::completion;
use crate::anthropic_dispatch::completion::{CompletionCall, CompletionSettings};
use crate::anthropic_dispatch::gateway::context;
use crate::anthropic_dispatch::gateway::error;
use crate::anthropic_dispatch::gateway::files;
use crate::anthropic_dispatch::gateway::handler::{Deps, Handler};
use crate::anthropic_dispatch::gateway::live_credentials::{self, CallCredentials};
use crate::anthropic_dispatch::gateway::logging::{self, TracingSink};
use crate::anthropic_dispatch::gateway::parameters::{MappedParameters, Sources, map};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::anthropic_dispatch::gateway::{AnthropicUpstream, provider_headers};
use crate::anthropic_dispatch::native::{ClientHandle, Counter, Reply};
use crate::operation::OperationError;
use crate::prepared::body::{chat_request_fields, headers::supplied_error};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};

// The request's messages and remaining fields, taken apart once so no held borrow ties the walk to them.
pub(crate) struct Request {
    pub(crate) messages: Vec<Json>,
    pub(crate) params: IndexMap<String, JsonValue>,
    pub(crate) stream: bool,
    pub(crate) supplied_headers: Headers,
}

pub(crate) async fn execute(
    client: &ProxiedClient,
    prepared: &PreparedRequest,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    let PreparedRequest::Anthropic(inner) = prepared else {
        return Err(error::unsupported());
    };
    let runtime = deployment
        .anthropic
        .as_deref()
        .ok_or_else(error::unavailable)?;
    let call_id = Uuid::new_v4().to_string();
    let (mut state, env) = logging::state(
        &TracingSink,
        &runtime.redactor,
        &deployment.model,
        &call_id,
        Utc::now().fixed_offset(),
    )
    .map_err(|source| error::internal(source.to_string()))?;
    let mut log = LogContext {
        state: &mut state,
        env: &env,
    };
    execute_logged(client, inner, deployment, runtime, &mut log).await
}

pub(crate) async fn execute_logged(
    client: &ProxiedClient,
    inner: &AnthropicPrepared,
    deployment: &Deployment,
    runtime: &AnthropicRuntime,
    log: &mut LogContext<'_, '_>,
) -> Result<Upstream, OperationError> {
    let fields = chat_request_fields(&inner.chat.request)?;
    let messages = serde_json::to_value(fields.messages)
        .and_then(serde_json::from_value)
        .map_err(|source| OperationError::Encode { source })?;
    let chat_request = &inner.chat.request;
    let entries = chat_request
        .supplied_header_entries()
        .map_err(supplied_error)?;
    let protected = chat_request.text_headers.as_ref().map_or_else(
        || {
            entries
                .into_iter()
                .map(|(key, value)| (key, HeaderSecret(SecretString::from(value))))
                .collect()
        },
        |text| text.merged.clone(),
    );
    let supplied_headers = live_credentials::caller_headers(protected)
        .map_err(|source| supplied_error(JsonError::io(IoError::other(source))))?;
    let request = Request {
        messages,
        params: fields.params,
        stream: inner.stream,
        supplied_headers,
    };
    let outcome = run(runtime, client, deployment, request, log).await?;
    let headers = provider_headers(&outcome);
    Ok(Upstream::Anthropic(Box::new(AnthropicUpstream {
        headers,
        outcome,
    })))
}

async fn run(
    runtime: &AnthropicRuntime,
    client: &ProxiedClient,
    deployment: &Deployment,
    request: Request,
    log: &mut LogContext<'_, '_>,
) -> Result<ChatOutcome<StreamFailure, Counter>, OperationError> {
    let loaded = context::catalogs(runtime, runtime.catalog_store.load());
    let resolution = loaded.resolution();
    let mut keys = ModelCostKeys::default();
    let Mapped {
        capabilities,
        catalogs,
        parameters,
        messages,
        stream,
    } = mapped_request(&loaded, &resolution, &mut keys, deployment, request).await?;
    let credentials =
        live_credentials::environment(runtime, deployment, &parameters.headers).await?;
    let fetched = files::prefetch(&runtime.fetcher, &messages).await;
    let media = files::Files {
        fetcher: &runtime.fetcher,
        fetched: &fetched,
    };
    let blocks = RemoteFileBlocks { fetcher: &media };
    let matrix = runtime.beta.matrix().await;
    let mut native = Handler::from(Deps {
        runtime,
        settings: &credentials.settings,
        deployment,
        client,
        matrix: &matrix,
        capabilities,
        catalogs,
        media: &media,
        blocks: &blocks,
        effort_used: parameters.effort_used,
    });
    let call = completion_call(runtime, deployment, &messages, stream, &parameters);
    send(&mut native, call, runtime, &credentials, log).await
}

// The borrowing handler structs are built from &runtime once per call, after the parameter mapping has released them.
struct Mapped<'call> {
    capabilities: CapabilityEnvironment<'call, NoDynamicMetadata, NoHfConfig>,
    catalogs: CatalogSources<'call>,
    parameters: MappedParameters,
    messages: Vec<Json>,
    stream: bool,
}

async fn mapped_request<'call>(
    loaded: &'call context::Catalogs<'_>,
    resolution: &'call ResolutionContext<'call>,
    keys: &'call mut ModelCostKeys,
    deployment: &'call Deployment,
    request: Request,
) -> Result<Mapped<'call>, OperationError> {
    let Request {
        messages,
        params,
        stream,
        supplied_headers,
    } = request;
    let catalogs = loaded.sources();
    let mut capabilities = loaded.capability_environment(resolution, keys);
    let parameters = {
        let mut sources = Sources {
            runtime: loaded.runtime,
            deployment,
            environment: &mut capabilities,
            catalogs: &catalogs,
            model: &deployment.model,
            supplied_headers: Some(&supplied_headers),
        };
        map(&mut sources, params, stream).await?
    };
    Ok(Mapped {
        capabilities,
        catalogs,
        parameters,
        messages,
        stream,
    })
}

async fn send(
    native: &mut Handler<'_>,
    call: CompletionCall<ClientHandle<ProxiedClient>, Engine>,
    runtime: &AnthropicRuntime,
    credentials: &CallCredentials,
    log: &mut LogContext<'_, '_>,
) -> Result<ChatOutcome<StreamFailure, Counter>, OperationError> {
    // The messages surface is always the provider's own config; selected_config needs it named.
    let settings = CompletionSettings {
        globals: &runtime.bases.globals,
        environment: &credentials.environment,
        custom_prompt_dict: &runtime.custom_prompts,
        disable_suffix: credentials.disable_suffix,
        selection: Some(ChatConfigTag::Anthropic),
    };
    match completion::complete(Surface::Messages, call, &settings, native, log).await {
        Ok(Reply::Messages(outcome)) => Ok(outcome),
        Ok(Reply::Legacy(_)) => Err(error::unsupported()),
        Err(source) => Err(error::dispatch(source)),
    }
}

fn completion_call(
    runtime: &AnthropicRuntime,
    deployment: &Deployment,
    messages: &[Json],
    stream: bool,
    parameters: &MappedParameters,
) -> CompletionCall<ClientHandle<ProxiedClient>, Engine> {
    CompletionCall {
        model: deployment.model.clone(),
        provider: String::from("anthropic"),
        messages: messages.to_vec(),
        model_response: ResponseEnvelope::new(format!("chatcmpl-{}", Uuid::new_v4())),
        optional_params: parameters.optional.clone(),
        litellm_params: IndexMap::new(),
        headers: parameters
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        api_key: deployment.api_key.clone(),
        api_base: Some(deployment.api_base.clone()),
        custom_prompt_dict: BTreeMap::new(),
        stream,
        acompletion: true,
        client: None,
        shared_session: None,
        encoding: runtime.engine.clone(),
        timeout: deployment.timeout,
    }
}
