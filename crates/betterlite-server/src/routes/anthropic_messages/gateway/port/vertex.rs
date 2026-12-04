use betterlite_http::proxy::{StreamResponse, limits::TransportLimits};
use std::str::from_utf8;
use std::sync::Arc;

use super::super::host::GatewayHost;
use super::GatewayMessagesConfig;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::NativeMessagesCall;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_transform::capabilities::AnthropicCapabilities;
use betterlite_core::api::vertex_messages::VertexMessagesOverrides;
use betterlite_core::api::vertex_partner_bindings::NativeMessagesBinding;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::request::{
    deadline, outbound,
};
use betterlite_vertex::credential_sources::aws::AwsCredentialsSource;
use betterlite_vertex::credential_sources::files::StdFiles;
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

mod request;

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
    let selected = request::select(host, &call, model)?;
    let body = body(host, model, &selected.messages, &selected.params).await?;
    let prepared = selected.environment(host, &call.kwargs).await?;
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
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'body {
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
    validate_environment(request, |credentials, project| {
        access_token(
            dependencies,
            credentials.cloned(),
            project.map(str::to_owned),
        )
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

async fn access_token(
    dependencies: LoadDeps<'_>,
    credentials: Option<ConfiguredCredentials>,
    project: Option<String>,
) -> Result<AccessToken, CredentialCacheError> {
    let loaded = load_auth(credentials.as_ref(), project.as_deref(), &dependencies)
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
}
