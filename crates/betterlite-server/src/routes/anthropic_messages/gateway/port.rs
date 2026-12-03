use std::str::from_utf8;
use std::sync::Arc;

use super::host::GatewayHost;
use super::{GatewayMessagesConfig, GatewaySetupError};
use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::{
    NativeMessagesCall, NativeMessagesPort, NativeMessagesTarget,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_transform::capabilities::AnthropicCapabilities;
use betterlite_core::api::vertex_messages::VertexMessagesOverrides;
use betterlite_core::api::vertex_partner_bindings::NativeMessagesBinding;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::messages_host_binding::error::MessagesHostError;
use betterlite_core::messages_host_binding::{
    MessagesHostCall, MessagesHostConfig, MessagesHostReply, MessagesHostSources,
};
use betterlite_core::vertex_embedding_dispatch::{Defaults, SelectionRequest, select};
use betterlite_http::proxy::StreamResponse;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::NoHfConfig;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::ANTHROPIC;
use betterlite_provider::api::messages_native_prepare::anthropic_send::request::{
    deadline, forwarded_headers, outbound,
};
use betterlite_vertex::credential_sources::aws::AwsCredentialsSource;
use betterlite_vertex::credential_sources::files::StdFiles;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::credential_sources::handles::{LoadDeps, load_auth};
use betterlite_vertex::credential_sources::sdk::{
    CredentialClock, GoogleAuth, HttpPolicy, SystemClock,
};
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::probe::AccessToken;
use betterlite_vertex::vertex_messages::PROVIDER as VERTEX_PROVIDER;
use betterlite_vertex::vertex_messages::body::{
    BodyError, ClaudeSanitizer, apply as apply_vertex_body,
};
use betterlite_vertex::vertex_messages::environment::{EnvironmentRequest, validate_environment};

use super::optional_params::drop_host_params;

mod stream;
use self::stream::HostSseStream;

type PortResult<T> = Result<T, Box<NativeMessagesFailure>>;

pub(crate) struct GatewayNativePort {
    pub(super) host: Result<Arc<GatewayHost>, Arc<GatewaySetupError>>,
}
#[async_trait]
impl NativeMessagesPort<GatewayMessagesConfig> for GatewayNativePort {
    #[cfg_attr(test, mutants::skip)]
    async fn execute(
        &self,
        call: NativeMessagesCall<GatewayMessagesConfig>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        let config = match &call.target {
            NativeMessagesTarget::Provider(config) => config.clone(),
            NativeMessagesTarget::OpenAiLike { .. } => {
                return Err(not_built("anthropic_messages"));
            }
        };
        match config {
            GatewayMessagesConfig::Unbuilt(entry) => Err(not_built(entry)),
            GatewayMessagesConfig::VertexAi => {
                let host = self
                    .host
                    .as_ref()
                    .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
                vertex_messages(host, call).await
            }
            GatewayMessagesConfig::Anthropic => {
                let host = self
                    .host
                    .as_ref()
                    .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
                host.anthropic
                    .send(call)
                    .await
                    .map_err(MessagesFailure::into_native)
            }
            GatewayMessagesConfig::Host(host_config) => {
                let host = self
                    .host
                    .as_ref()
                    .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
                host_execute(host, &host_config, call)
                    .await
                    .map_err(|failure| *failure)
            }
        }
    }
}

async fn host_execute(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: NativeMessagesCall<GatewayMessagesConfig>,
) -> PortResult<MessagesEntryResult> {
    let context = FailureContext {
        model: &call.model,
        provider: Some(&call.custom_llm_provider),
        redactor: &host.anthropic.redactor,
    };
    let response = send(host, config, &call).await?;
    let limits = &host.anthropic.client.limits;
    if call.stream {
        return answer_stream(config, response, limits, &context).await;
    }
    let upstream = response
        .buffered(limits.body_bytes)
        .await
        .map_err(|error| Box::new(context.transport(&error).into_native()))?;
    if upstream.status >= 400_u16 {
        return Err(Box::new(host_status(
            config,
            upstream.status,
            from_utf8(&upstream.body).unwrap_or(""),
        )));
    }
    answered(host, config, &upstream)
}

async fn vertex_messages(
    host: &GatewayHost,
    call: NativeMessagesCall<GatewayMessagesConfig>,
) -> Result<MessagesEntryResult, NativeMessagesFailure> {
    let (messages, request_params) = prompt_request(&call)?;
    let mut extra: Extra = call.kwargs.clone();
    extra.extend(request_params.clone());
    extra.insert("stream".to_owned(), Json::Bool(call.stream));
    let model = host.vertex_models.get(&call.model).map_or_else(
        || {
            call.model
                .split_once('/')
                .map_or(call.model.as_str(), |(_provider, model)| model)
        },
        String::as_str,
    );
    let selection = select(
        SelectionRequest {
            model,
            api_base: call.resolved_api_base(false),
            optional_params: &extra,
            pinned: host
                .vertex_pinned
                .get(&call.model)
                .or_else(|| host.vertex_pinned.get(model)),
        },
        Defaults {
            vertex: &host.vertex,
            embedding: &host.vertex_embedding,
        },
        &host.anthropic.catalog,
    )
    .map_err(|error| {
        MessagesFailure::with_status(400_u16, "BadRequestError", error.to_string()).into_native()
    })?;
    let vertex_params = VertexParams {
        project: selection.project.as_deref(),
        location: selection.location.as_deref(),
        credentials: selection.credentials.as_ref(),
        ..VertexParams::default()
    };
    let messages_for_environment = messages.clone();
    let params_for_environment = selection.optional_params.clone();
    let mut parent_keys = ModelCostKeys::default();
    let resolution = super::host::resolution(&host.anthropic);
    let catalogs = CatalogSources {
        patterns: &host.anthropic.patterns,
        runtime: &host.anthropic.source,
        packaged: &host.anthropic.source,
    };
    let mut parent_environment =
        super::host::capabilities(&host.anthropic, &mut parent_keys, &resolution);
    let mut capabilities = AnthropicCapabilities {
        environment: &mut parent_environment,
        catalogs: &catalogs,
        budgets: &host.anthropic.budgets,
        llm_provider: VERTEX_PROVIDER,
    };
    let mut override_keys = ModelCostKeys::default();
    let mut override_environment =
        super::host::capabilities(&host.anthropic, &mut override_keys, &resolution);
    let mut overrides = VertexBodyOverrides {
        environment: &mut override_environment,
        catalogs: &catalogs,
    };
    let body = NativeMessagesBinding {
        model,
        messages,
        optional_params: selection.optional_params,
    }
    .adapt(&mut capabilities, &mut overrides)
    .await
    .map_err(|error| {
        let status = error.status_code();
        let class = if status == 400_u16 {
            "BadRequestError"
        } else {
            "InternalServerError"
        };
        MessagesFailure::with_status(status, class, error.to_string()).into_native()
    })?;
    let headers = forwarded_headers(&call.kwargs, VERTEX_PROVIDER)
        .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
    let headers = AnthropicHeaders { values: headers };
    let environment_request = EnvironmentRequest {
        headers: &headers,
        model,
        messages: &messages_for_environment,
        optional_params: &params_for_environment,
        params: vertex_params,
        settings: &host.vertex,
        catalog: &host.anthropic.catalog,
        api_base: selection.api_base.as_deref(),
    };
    let files = StdFiles;
    let google = GoogleAuth {
        client: host.anthropic.client.clone(),
        policy: HttpPolicy::default(),
    };
    let aws: Arc<dyn AwsCredentialsSource> = host.aws.clone();
    let clock: Arc<dyn CredentialClock> = Arc::new(SystemClock);
    let dependencies = LoadDeps {
        environment: &host.vertex.adc,
        files: &files,
        http: &google,
        aws,
        clock,
    };
    let prepared = validate_environment(&environment_request, |credentials, project| async move {
        let loaded = load_auth(credentials, project, &dependencies)
            .await
            .map_err(CredentialCacheError::Load)?;
        let token = loaded
            .handle
            .access_token()
            .await
            .map_err(CredentialCacheError::Load)?;
        Ok(AccessToken {
            token,
            project: loaded.project,
        })
    })
    .await
    .map_err(|error| {
        MessagesFailure::with_status(
            error.status_code().unwrap_or(500_u16),
            "VertexAIError",
            error.to_string(),
        )
        .into_native()
    })?;
    let body = serde_json::to_value(body)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            MessagesFailure::plain(format!("the Vertex Messages request is not JSON: {error}"))
                .into_native()
        })?;
    let mut request = outbound(&prepared.api_base, &prepared.headers.values, &body)
        .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
    request.deadline = deadline(&call.kwargs, call.stream)
        .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
    let context = FailureContext {
        model: &call.model,
        provider: Some(VERTEX_PROVIDER),
        redactor: &host.anthropic.redactor,
    };
    let response = host
        .anthropic
        .client
        .send_following(request)
        .await
        .map_err(|error| context.transport(&error).into_native())?;
    let limits = &host.anthropic.client.limits;
    if call.stream {
        return answer_vertex_stream(response, limits, &context).await;
    }
    let upstream = response
        .buffered(limits.body_bytes)
        .await
        .map_err(|error| context.transport(&error).into_native())?;
    if upstream.status >= 400_u16 {
        return Err(context
            .status(upstream.status, from_utf8(&upstream.body).unwrap_or(""))
            .into_native());
    }
    serde_json::from_slice(&upstream.body)
        .map(MessagesEntryResult::Response)
        .map_err(|error| {
            MessagesFailure::plain(format!("the Vertex Messages response is not JSON: {error}"))
                .into_native()
        })
}

struct VertexBodyOverrides<'environment, 'resources> {
    environment: &'environment mut CapabilityEnvironment<'resources, NoDynamicMetadata, NoHfConfig>,
    catalogs: &'environment CatalogSources<'resources>,
}

impl VertexMessagesOverrides for VertexBodyOverrides<'_, '_> {
    type Error = BodyError;

    fn apply<'body>(
        &'body mut self,
        body: &'body mut PromptObject,
        model: &'body str,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'body {
        async move {
            let mut sanitizer = ClaudeSanitizer {
                environment: self.environment,
                catalogs: self.catalogs,
            };
            apply_vertex_body(body, model, &mut sanitizer).await
        }
    }
}

async fn answer_vertex_stream(
    response: StreamResponse,
    limits: &TransportLimits,
    context: &FailureContext<'_>,
) -> Result<MessagesEntryResult, NativeMessagesFailure> {
    let status = response.response.status().as_u16();
    if status >= 400_u16 {
        let upstream = response
            .buffered(limits.body_bytes)
            .await
            .map_err(|error| context.transport(&error).into_native())?;
        return Err(context
            .status(status, from_utf8(&upstream.body).unwrap_or(""))
            .into_native());
    }
    Ok(MessagesEntryResult::Stream(Box::new(HostSseStream {
        inner: response.body_stream(),
    })))
}

async fn send(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: &NativeMessagesCall<GatewayMessagesConfig>,
) -> PortResult<StreamResponse> {
    let (messages, optional_params) = prompt_request(call)?;
    let cleaned_params = drop_host_params(optional_params, &call.kwargs)?;
    let headers = forwarded_headers(&call.kwargs, &call.custom_llm_provider)
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))?;
    let host_call = MessagesHostCall {
        model: &call.model,
        messages: &messages,
        optional_params: &cleaned_params,
        api_base: call.resolved_api_base(false),
        api_key: call.api_key.as_ref(),
        sources: MessagesHostSources {
            hosts: &host.hosts,
            anthropic: &host.anthropic.settings,
            eden: &host.eden,
            lookup: &host.anthropic.environment,
        },
    };
    let prepared = config
        .validate_environment(&host_call, headers)
        .map_err(|error| Box::new(host_failure(&error)))?;
    let url = config
        .complete_url(&host_call, prepared.api_base.as_deref())
        .map_err(|error| Box::new(host_failure(&error)))?;
    let body = transformed(host, config, &host_call).await?;
    let mut request = outbound(&url, &prepared.headers, &body)
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))?;
    request.deadline = deadline(&call.kwargs, call.stream)
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))?;
    let context = FailureContext {
        model: &call.model,
        provider: Some(&call.custom_llm_provider),
        redactor: &host.anthropic.redactor,
    };
    host.anthropic
        .client
        .send_following(request)
        .await
        .map_err(|error| Box::new(context.transport(&error).into_native()))
}

fn answered(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    upstream: &UpstreamResponse,
) -> PortResult<MessagesEntryResult> {
    let mut logging = super::host::logging_state(&host.anthropic.redactor, (host.clock)())
        .map_err(|error| Box::new(MessagesFailure::plain(error.to_string()).into_native()))?;
    let record = config
        .transform_response(MessagesHostReply {
            body: &upstream.body,
            status: upstream.status,
            limits: &ApiLimits::default(),
            state: &mut logging,
        })
        .map_err(|error| host_failure(&error))?;
    let answer = serde_json::to_value(&record)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            Box::new(
                MessagesFailure::plain(format!("the messages response is not JSON: {error}"))
                    .into_native(),
            )
        })?;
    Ok(MessagesEntryResult::Response(answer))
}
async fn answer_stream(
    config: &MessagesHostConfig,
    response: StreamResponse,
    limits: &TransportLimits,
    context: &FailureContext<'_>,
) -> PortResult<MessagesEntryResult> {
    let status = response.response.status().as_u16();
    if status >= 400_u16 {
        let upstream = response
            .buffered(limits.body_bytes)
            .await
            .map_err(|error| Box::new(context.transport(&error).into_native()))?;
        return Err(Box::new(host_status(
            config,
            status,
            from_utf8(&upstream.body).unwrap_or(""),
        )));
    }
    Ok(MessagesEntryResult::Stream(Box::new(HostSseStream {
        inner: response.body_stream(),
    })))
}

fn prompt_request(
    call: &NativeMessagesCall<GatewayMessagesConfig>,
) -> PortResult<(Vec<PromptJson>, PromptObject)> {
    serde_json::to_value((&call.messages, &call.optional_request_params))
        .and_then(serde_json::from_value)
        .map_err(|error| {
            Box::new(
                MessagesFailure::plain(format!("the messages request is not JSON: {error}"))
                    .into_native(),
            )
        })
}
async fn transformed(
    host: &GatewayHost,
    config: &MessagesHostConfig,
    call: &MessagesHostCall<'_>,
) -> PortResult<Json> {
    let mut keys = ModelCostKeys::default();
    let resolution = super::host::resolution(&host.anthropic);
    let catalogs = CatalogSources {
        patterns: &host.anthropic.patterns,
        runtime: &host.anthropic.source,
        packaged: &host.anthropic.source,
    };
    let mut environment = super::host::capabilities(&host.anthropic, &mut keys, &resolution);
    let mut capabilities = AnthropicCapabilities {
        environment: &mut environment,
        catalogs: &catalogs,
        budgets: &host.anthropic.budgets,
        llm_provider: ANTHROPIC,
    };
    let body = config
        .transform_request(&mut capabilities, call)
        .await
        .map_err(|error| host_failure(&error))?;
    serde_json::to_value(&body)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            Box::new(
                MessagesFailure::plain(format!("the messages request is not JSON: {error}"))
                    .into_native(),
            )
        })
}

fn not_built(entry: &'static str) -> NativeMessagesFailure {
    MessagesFailure::with_status(
        500_u16,
        "InternalServerError",
        DispatchError::NotBuilt { entry }.to_string(),
    )
    .into_native()
}
fn host_failure(error: &MessagesHostError) -> NativeMessagesFailure {
    NativeMessagesFailure {
        class: error.class_name().to_owned(),
        message: error.to_string(),
        status: Some(error.status_code().unwrap_or(500_u16)),
        kind: None,
        param: None,
        code: None,
    }
}

fn host_status(config: &MessagesHostConfig, status: u16, text: &str) -> NativeMessagesFailure {
    let exception = config.error_class(text, status);
    NativeMessagesFailure {
        class: exception.class_name.to_owned(),
        message: exception.message,
        status: Some(exception.status_code),
        kind: None,
        param: None,
        code: None,
    }
}
