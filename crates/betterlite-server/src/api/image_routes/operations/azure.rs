use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_azure::azure_urls::AuthParams;
use betterlite_azure::credentials::source::CallableTokenProvider;
use betterlite_azure::endpoints::projection::LiteLlmParams;
use betterlite_azure::image_transport::SystemClock;
use betterlite_azure::images::error::ImageError;
use betterlite_azure::images::generation::{Begun, Generation, Runtime, begin, finish, send};
use betterlite_config::sections::azure_endpoints::Settings as EndpointSettings;
use betterlite_config::types::Config;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::image_generation_call::error::{provider_failure, value_failure};
use betterlite_core::api::image_generation_call::operations::{
    AzureRequest, BranchAnswer, EntraRequest, FoundryAuthRequest, FoundryRequest, Headers, Params,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_error::dispatch::RawException;
use betterlite_foundry::credentials::AZURE_AI_API_KEY_VAR;
use betterlite_foundry::credentials::auth_headers::{AuthHeaderRequest, get_azure_ai_auth_headers};
use betterlite_foundry::credentials::host::ApiKeyHeader;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::api::image_contracts::records::ImageResponse;
use betterlite_prompts::arguments::json::Object;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use secrecy::SecretString;
use tokio::time::Instant;

use super::super::success::now_seconds;
use super::seam::{Kept, RouteImageOperations, text_param};
use crate::api::responses_read_routes::processor::ServerProcessor;
use crate::shared_ports::secrets::azure::{EntraTokens, ProductionAzureTokens};

// the Azure sections AzureChatCompletion.image_generation reads at every call
pub(in crate::api::image_routes) struct AzureSetup {
    pub(in crate::api::image_routes) endpoints: EndpointSettings,
    pub(in crate::api::image_routes) refresh_enabled: bool,
    polling_timeout: Duration,
}

impl AzureSetup {
    pub(super) fn new(config: &Config) -> Self {
        let sections = &config.sections;
        Self {
            endpoints: sections.azure_endpoints.clone(),
            refresh_enabled: sections.azure_credentials.enable_azure_ad_token_refresh,
            polling_timeout: sections.azure_image_transport.operation_polling_timeout,
        }
    }
}

// AzureChatCompletion.image_generation, B536's leaf, with the headers and token B998 resolved for the branch
pub(super) async fn send_leaf(
    operations: &RouteImageOperations<'_>,
    request: &AzureRequest<'_>,
    provider: &str,
    logging: &mut LoggingState,
) -> Result<BranchAnswer, Box<RawException>> {
    let call = Generation {
        model: request.model,
        prompt: request.prompt,
        timeout: Some(request.timeout.as_secs_f64()),
        optional_params: request.optional_params.clone(),
        headers: request.headers.clone().into_iter().collect(),
        api_key: request.api_key,
        api_base: request.api_base,
        api_version: request.api_version,
        azure_ad_token: request.azure_ad_token,
        azure_ad_token_provider: request.azure_ad_token_provider.cloned(),
        base_model: request.base_model,
        params: client_params(request.litellm_params),
        delegate_async: request.asynchronous,
        now_seconds: request.now_seconds,
    };
    generated(operations, call, provider, logging).await
}

// the azure_ai branch hands the same leaf its request; LiteLLM passes it no clock of its own, so the reply is stamped now
pub(super) fn foundry_request<'request>(
    request: &FoundryRequest<'request>,
) -> AzureRequest<'request> {
    AzureRequest {
        now_seconds: now_seconds(),
        model: request.model,
        prompt: request.prompt,
        timeout: request.timeout,
        api_key: request.api_key,
        api_base: request.api_base,
        api_version: request.api_version,
        azure_ad_token: request.azure_ad_token,
        azure_ad_token_provider: request.azure_ad_token_provider,
        optional_params: request.optional_params,
        headers: request.headers,
        litellm_params: request.litellm_params,
        base_model: request.base_model,
        asynchronous: request.asynchronous,
    }
}

// begin logs the pre-call, send crosses the pooled client and finish logs and decodes the reply
async fn generated(
    operations: &RouteImageOperations<'_>,
    call: Generation<'_>,
    provider: &str,
    logging: &mut LoggingState,
) -> Result<BranchAnswer, Box<RawException>> {
    let model = call.model.map(str::to_owned);
    let setup = &operations.calls.generation.azure;
    let client = &operations.calls.executor.client;
    let clock = SystemClock {
        origin: Instant::now(),
    };
    let env = ServerProcessor::env(&operations.calls.executor.redactor);
    let mut log = LogContext {
        state: logging,
        env: &env,
    };
    let begun = start_generation(operations, call, &clock, &mut log)
        .map_err(|error| raised(&error, model.as_deref(), provider))?;
    let sent = send(&begun, client, &clock, setup.polling_timeout).await;
    if let Ok(response) = &sent {
        let record = &operations.client.record;
        let mut recorded = record.lock().unwrap_or_else(PoisonError::into_inner);
        recorded.headers = Some(ResponseHeaders::from(&response.headers));
    }
    let image = finish(&begun, sent, &mut log)
        .map_err(|error| raised(&error, model.as_deref(), provider))?;
    let kept = &operations.kept;
    *kept.lock().unwrap_or_else(PoisonError::into_inner) = Some(Kept::Reply(image.reply));
    Ok(BranchAnswer {
        response: ImageResponse::default(),
        hidden_model: image.hidden_model,
    })
}

// get_azure_ad_token_from_entra_id: a client secret credential for the tenant, asked for the scope at each call
pub(super) fn entra_provider(
    operations: &RouteImageOperations<'_>,
    request: &EntraRequest<'_>,
) -> Arc<dyn CallableTokenProvider> {
    let mut environment = operations.calls.generation.environment.clone();
    for (name, value) in [
        ("AZURE_CREDENTIAL", "ClientSecretCredential"),
        ("AZURE_TENANT_ID", request.tenant_id),
        ("AZURE_CLIENT_ID", request.client_id),
        ("AZURE_CLIENT_SECRET", request.client_secret),
    ] {
        environment.insert(name.to_owned(), value.to_owned());
    }
    Arc::new(EntraTokens {
        tokens: ProductionAzureTokens { environment },
        scope: request.scope.to_owned(),
    })
}

// get_azure_ai_auth_headers with the api-key header: the key, else an Entra token from litellm_params, else the ValueError
pub(super) fn foundry_headers(
    operations: &RouteImageOperations<'_>,
    request: &FoundryAuthRequest<'_>,
) -> Result<Headers, Box<RawException>> {
    let setup = &operations.calls.generation;
    let params: Object = transcode(request.litellm_params)
        .map_err(|error| Box::new(value_failure(&error.to_string(), None, Some("azure_ai"))))?;
    get_azure_ai_auth_headers(&AuthHeaderRequest {
        api_key: request.api_key,
        params: Some(&params),
        environment: &setup.environment,
        api_key_header: ApiKeyHeader::ApiKey,
        api_key_env_var: AZURE_AI_API_KEY_VAR,
        refresh_enabled: setup.azure.refresh_enabled,
        sources: &NoSources,
    })
    .map_err(|error| Box::new(value_failure(&error.to_string(), None, Some("azure_ai"))))
}

// initialize_azure_sdk_client reads the credential keys of litellm_params, the only ones B998 carries there
pub(in crate::api::image_routes) fn client_params(params: &Params) -> LiteLlmParams {
    LiteLlmParams {
        azure_ad_token: text_param(params, "azure_ad_token").map(SecretString::from),
        auth: AuthParams {
            tenant_id: text_param(params, "tenant_id").map(str::to_owned),
            client_id: text_param(params, "client_id").map(str::to_owned),
            client_secret: text_param(params, "client_secret").map(SecretString::from),
            azure_username: text_param(params, "azure_username").map(str::to_owned),
            azure_password: text_param(params, "azure_password").map(SecretString::from),
            azure_scope: text_param(params, "azure_scope").map(str::to_owned),
        },
        max_retries: None,
        timeout: None,
    }
}

// the leaf's own classification: a provider error keeps its status, and a plain Python error such as the TypeError carries none
fn raised(error: &ImageError, model: Option<&str>, provider: &str) -> Box<RawException> {
    let (class, status) = error.classification();
    let message = error.to_string();
    let Some(code) = status else {
        let mut failure = value_failure(&message, model, Some(provider));
        class.clone_into(&mut failure.exception_type);
        return Box::new(failure);
    };
    Box::new(provider_failure(
        code,
        &message,
        model.unwrap_or_default(),
        provider,
        class,
    ))
}

fn start_generation(
    operations: &RouteImageOperations<'_>,
    call: Generation<'_>,
    clock: &SystemClock,
    log: &mut LogContext<'_, '_>,
) -> Result<Begun, ImageError> {
    let setup = &operations.calls.generation.azure;
    let client = &operations.calls.executor.client;
    // the runtime borrows the logger only for begin, so nothing it holds crosses the send
    let mut runtime = Runtime {
        endpoints: &setup.endpoints,
        environment: &operations.calls.generation.environment,
        sources: &NoSources,
        refresh_enabled: setup.refresh_enabled,
        polling_timeout: setup.polling_timeout,
        constructor: client,
        clock,
        logger: log,
    };
    begin(call, &mut runtime)
}
