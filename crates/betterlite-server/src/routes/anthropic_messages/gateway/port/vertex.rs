use betterlite_http::proxy::{StreamResponse, limits::TransportLimits};
use std::str::from_utf8;
use std::sync::Arc;

use super::super::host::GatewayHost;
use super::GatewayMessagesConfig;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::NativeMessagesCall;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_transform::capabilities::AnthropicCapabilities;
use betterlite_core::api::vertex_messages::VertexMessagesOverrides;
use betterlite_core::api::vertex_partner_bindings::NativeMessagesBinding;
use betterlite_core::vertex_embedding_dispatch::{Defaults, Resolution, SelectionRequest, select};
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::NoHfConfig;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::request::{
    deadline, forwarded_headers, outbound,
};
use betterlite_vertex::credential_sources::aws::AwsCredentialsSource;
use betterlite_vertex::credential_sources::files::StdFiles;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::credential_sources::handles::{LoadDeps, load_auth};
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::probe::AccessToken;
use betterlite_vertex::vertex_messages::PROVIDER as VERTEX_PROVIDER;
use betterlite_vertex::vertex_messages::body::{
    BodyError, ClaudeSanitizer, apply as apply_vertex_body,
};
use betterlite_vertex::vertex_messages::environment::{
    Environment, EnvironmentRequest, validate_environment,
};

pub(super) async fn execute(
    host: &GatewayHost,
    call: NativeMessagesCall<GatewayMessagesConfig>,
) -> Result<MessagesEntryResult, NativeMessagesFailure> {
    let model = host.vertex_models.get(&call.model).map_or_else(
        || {
            call.model
                .split_once('/')
                .map_or(call.model.as_str(), |(_provider, model)| model)
        },
        String::as_str,
    );
    let (messages, selection) = selection(host, &call, model)?;
    let params_for_environment: PromptObject = convert(&selection.optional_params)?;
    let body = body(host, model, &messages, &params_for_environment).await?;
    let prepared = environment(host, &call, model, &messages, &selection).await?;
    let encoded = serde_json::to_value(body)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            MessagesFailure::plain(format!("the Vertex Messages request is not JSON: {error}"))
                .into_native()
        })?;
    let mut request = outbound(&prepared.api_base, &prepared.headers.values, &encoded)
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
    answer(
        response,
        &host.anthropic.client.limits,
        &context,
        call.stream,
    )
    .await
}

async fn answer(
    response: StreamResponse,
    limits: &TransportLimits,
    context: &FailureContext<'_>,
    stream: bool,
) -> Result<MessagesEntryResult, NativeMessagesFailure> {
    if stream {
        return super::stream::answer(response, limits, context, |status, text| {
            context.status(status, text).into_native()
        })
        .await;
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

fn convert<Source, Target>(source: &Source) -> Result<Target, NativeMessagesFailure>
where
    Source: serde::Serialize + ?Sized,
    Target: serde::de::DeserializeOwned,
{
    let encoded = serde_json::to_string(source)
        .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
    serde_json::from_str(&encoded)
        .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())
}

async fn body(
    host: &GatewayHost,
    model: &str,
    messages: &[PromptJson],
    params: &PromptObject,
) -> Result<PromptObject, NativeMessagesFailure> {
    let mut parent_keys = ModelCostKeys::default();
    let resolution = super::super::host::resolution(&host.anthropic);
    let catalogs = CatalogSources {
        patterns: &host.anthropic.patterns,
        runtime: &host.anthropic.source,
        packaged: &host.anthropic.source,
    };
    let mut parent_environment =
        super::super::host::capabilities(&host.anthropic, &mut parent_keys, &resolution);
    let mut capabilities = AnthropicCapabilities {
        environment: &mut parent_environment,
        catalogs: &catalogs,
        budgets: &host.anthropic.budgets,
        llm_provider: VERTEX_PROVIDER,
    };
    let mut override_keys = ModelCostKeys::default();
    let mut override_environment =
        super::super::host::capabilities(&host.anthropic, &mut override_keys, &resolution);
    let mut overrides = VertexBodyOverrides {
        environment: &mut override_environment,
        catalogs: &catalogs,
    };
    NativeMessagesBinding {
        model,
        messages: messages.to_vec(),
        optional_params: params.clone(),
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
    })
}

fn selection(
    host: &GatewayHost,
    call: &NativeMessagesCall<GatewayMessagesConfig>,
    model: &str,
) -> Result<(Vec<PromptJson>, Resolution), NativeMessagesFailure> {
    let (messages, request_params) = super::prompt_request(call).map_err(|error| *error)?;
    let mut extra: Extra = call.kwargs.clone();
    extra.extend(convert::<_, Extra>(&request_params)?);
    extra.insert("stream".to_owned(), Json::Bool(call.stream));
    let selected = select(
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
    Ok((messages, selected))
}

async fn environment(
    host: &GatewayHost,
    call: &NativeMessagesCall<GatewayMessagesConfig>,
    model: &str,
    messages: &[PromptJson],
    selection: &Resolution,
) -> Result<Environment, NativeMessagesFailure> {
    let params_for_environment = convert(&selection.optional_params)?;
    let headers = forwarded_headers(&call.kwargs, VERTEX_PROVIDER)
        .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
    let header_map = AnthropicHeaders { values: headers };
    let environment_request = EnvironmentRequest {
        headers: &header_map,
        model,
        messages,
        optional_params: &params_for_environment,
        params: VertexParams {
            project: selection.project.as_deref(),
            ai_project: None,
            location: selection.location.as_deref(),
            ai_location: None,
            credentials: selection.credentials.as_ref(),
            ai_credentials: None,
        },
        settings: &host.vertex,
        catalog: &host.anthropic.catalog,
        api_base: selection.api_base.as_deref(),
    };
    authenticate(host, &environment_request).await
}

async fn authenticate(
    host: &GatewayHost,
    request: &EnvironmentRequest<'_>,
) -> Result<Environment, NativeMessagesFailure> {
    let files = StdFiles;
    let aws: Arc<dyn AwsCredentialsSource> = host.aws.clone();
    let dependencies = LoadDeps {
        environment: &host.vertex.adc,
        files: &files,
        http: &host.vertex_google,
        aws,
        clock: Arc::clone(&host.vertex_credential_clock),
    };
    validate_environment(request, |credentials, project| async move {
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
    })
}
