use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_azure::azure_files::error::AzureFilesError;
use betterlite_config::sections::azure_endpoints::Settings as EndpointSettings;
use betterlite_config::sections::resource_sdk_settings::Settings as ResourceSettings;
use betterlite_core::api::file_content_stream::error::FileContentError;
use betterlite_core::api::file_content_stream::{
    ContentAnswer, ContentCall, ContentContext, ContentEntry, ContentKwargs, FileContentStream,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::files::FilesApi;
use betterlite_openai::files::error::{FilesError, StatusError};
use chrono::Utc;
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use super::dispatch::{ContentDispatch, DispatchError};
use super::ports::{
    BufferedReply, ContentOpener, OpenCall, OpenFailure, OpenedContent, StreamHidden, StreamedReply,
};
use crate::state::ServerState;

// B1030's SDK call, mounted on the proxy's outbound client and the config's provider settings
pub(crate) struct ProductionOpener {
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
    endpoints: EndpointSettings,
    settings: ResourceSettings,
    catalog: Arc<ModelCatalog>,
    api_key: Option<SecretString>,
    api_base: Option<String>,
}

impl ProductionOpener {
    pub(crate) fn new(state: &Arc<ServerState>) -> Self {
        let settings = state.config.sections.resource_sdk_settings.clone();
        Self {
            client: state.shared.client.clone(),
            environment: environment_variables(state),
            endpoints: state.config.sections.azure_endpoints.clone(),
            api_key: settings.api_key.clone(),
            api_base: settings.api_base.clone(),
            settings,
            catalog: Arc::clone(&state.shared.bundled_catalog),
        }
    }

    fn resolution<'deps>(
        &'deps self,
        known_models: &'deps BTreeSet<String>,
        custom_providers: &'deps BTreeSet<String>,
    ) -> ResolutionContext<'deps> {
        ResolutionContext {
            catalog: self.catalog.as_ref(),
            known_model_names: known_models,
            custom_providers,
            environment: &self.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials {
                api_key: self.api_key.clone(),
                api_base: self.api_base.clone(),
                xai_key: None,
                inception_key: None,
                lemonade_key: None,
            },
        }
    }

    fn dispatch(&self) -> ContentDispatch {
        ContentDispatch {
            openai: FilesApi {
                transport: self.client.clone(),
                boundaries: Uuid::new_v4,
            },
            client: self.client.clone(),
            environment: self.environment.clone(),
            endpoints: self.endpoints.clone(),
        }
    }
}

// `environment_variables:` is the proxy's own env source; an unset reference keeps the name only.
pub(super) fn environment_variables(state: &ServerState) -> BTreeMap<String, String> {
    state
        .config
        .environment_variables
        .iter()
        .map(|(name, value)| {
            let text = value
                .as_ref()
                .map_or_else(String::new, |secret| secret.expose_secret().to_owned());
            (name.clone(), text)
        })
        .collect()
}

#[async_trait]
impl ContentOpener for ProductionOpener {
    async fn open(&self, call: OpenCall) -> Result<OpenedContent, OpenFailure> {
        let known_models = BTreeSet::new();
        let custom_providers = BTreeSet::new();
        let resolution = self.resolution(&known_models, &custom_providers);
        let kwargs = match kwargs(&call.data) {
            Ok(kwargs) => kwargs,
            Err(error) => return Err(OpenFailure::Failure(error.to_string())),
        };
        let content_call = ContentCall {
            file_id: file_id(&call.data, &call),
            model: text(&call.data, "model"),
            custom_llm_provider: Some(provider(&call.data, &call).to_owned()),
            extra_headers: text_map(&call.data, "extra_headers"),
            extra_body: text_map(&call.data, "extra_body"),
            chunk_size: 0,
            stream: stream(&call.data).unwrap_or(call.stream),
            kwargs: &kwargs,
        };
        let service = FileContentStream {
            dispatch: self.dispatch(),
            settings: self.settings.clone(),
            resolution: &resolution,
            clock: || Utc::now().fixed_offset(),
            call_ids: Uuid::new_v4,
        };
        let context = ContentContext {
            trusted: call.trusted.as_ref(),
            client: None,
            logger: None,
            logging: None,
        };
        match service
            .run(ContentEntry::Async, &content_call, context)
            .await
        {
            Ok(answer) => opened(&call.data, answer),
            Err(error) => Err(failure(error)),
        }
    }
}

// B1030's answers carry the provider's status and headers; the streaming exit keeps its own stream
fn opened(data: &JsonObject, answer: ContentAnswer) -> Result<OpenedContent, OpenFailure> {
    match answer {
        ContentAnswer::Buffered(content) => Ok(OpenedContent::Buffered(BufferedReply {
            status: content.status,
            headers: content.headers,
            body: content.body,
        })),
        ContentAnswer::Streamed(streamed) => Ok(OpenedContent::Streamed(Box::new(StreamedReply {
            headers: streamed.headers,
            response: streamed.response,
            hidden: StreamHidden {
                model_id: String::new(),
                cache_key: String::new(),
                api_base: text(data, "api_base").map_or_else(String::new, str::to_owned),
            },
        }))),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0} is not the type its field declares")]
pub(super) struct KwargsError(&'static str);

pub(super) fn kwargs(data: &JsonObject) -> Result<ContentKwargs, KwargsError> {
    Ok(ContentKwargs {
        api_key: text(data, "api_key").map(|key| SecretString::from(key.to_owned())),
        api_base: text(data, "api_base").map(str::to_owned),
        api_version: text(data, "api_version").map(str::to_owned),
        organization: text(data, "organization").map(str::to_owned),
        timeout: timeout(data, "timeout")?,
        request_timeout: timeout(data, "request_timeout")?,
        max_retries: integer(data, "max_retries"),
        litellm_call_id: text(data, "litellm_call_id").map(str::to_owned),
        id: text(data, "id").map(str::to_owned),
    })
}

// GenericLiteLLMParams' timeout and request_timeout, decoded with the SDK's own timeout types
fn timeout<T: DeserializeOwned>(
    data: &JsonObject,
    field: &'static str,
) -> Result<Option<T>, KwargsError> {
    match data.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => serde_json::to_value(value)
            .map_err(|_error| KwargsError(field))
            .and_then(|raw| serde_json::from_value(raw).map_err(|_error| KwargsError(field)))
            .map(Some),
    }
}

// afile_content(**data) applies data last, so a pre-call rewrite of the id wins over the route's own
pub(super) fn file_id<'call>(data: &'call JsonObject, call: &'call OpenCall) -> &'call str {
    text(data, "file_id").unwrap_or(&call.file_id)
}

pub(super) fn provider<'call>(data: &'call JsonObject, call: &'call OpenCall) -> &'call str {
    text(data, "custom_llm_provider").unwrap_or(&call.provider)
}

pub(super) fn stream(data: &JsonObject) -> Option<bool> {
    match data.get("stream")? {
        Json::Bool(value) => Some(*value),
        Json::Null | Json::Text(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

pub(super) fn failure(error: FileContentError<DispatchError>) -> OpenFailure {
    // a rejected provider is LiteLLM's BadRequestError, an HTTPException with the synthesized 400 response
    if error.bad_request().is_some() {
        return OpenFailure::Status(Box::new(StatusError {
            status: 400,
            message: error.to_string(),
            error_type: None,
            param: None,
            code: None,
        }));
    }
    match error {
        FileContentError::Dispatch(error) => dispatch_failure(error),
        FileContentError::Timeout(error) => OpenFailure::Failure(error.to_string()),
        FileContentError::UnknownProvider { provider } => {
            OpenFailure::Failure(format!("{provider} is not a valid LlmProviders"))
        }
        FileContentError::Unsupported { provider } => OpenFailure::Failure(format!(
            "LiteLLM doesn't support {provider} for 'file_content'. Supported providers are 'openai', 'azure', 'vertex_ai', 'bedrock', 'manus', 'anthropic'."
        )),
        FileContentError::UnsupportedStreaming { provider } => OpenFailure::Failure(format!(
            "LiteLLM doesn't support {provider} for streaming 'file_content'. Supported providers are ['hosted_vllm', 'litellm_proxy', 'openai', 'vertex_ai']."
        )),
        FileContentError::SyncVertexStreaming => OpenFailure::Failure(String::from(
            "Streaming 'file_content' for vertex_ai is only supported through 'afile_content'.",
        )),
        FileContentError::Reply => OpenFailure::Failure(String::from(
            "the file content dispatch answered with another reply kind",
        )),
    }
}

fn dispatch_failure(error: DispatchError) -> OpenFailure {
    match error {
        DispatchError::Files(FilesError::Status(status)) => OpenFailure::Status(status),
        DispatchError::Files(error) => OpenFailure::Failure(error.to_string()),
        DispatchError::Azure(AzureFilesError::Files {
            source: FilesError::Status(status),
        }) => OpenFailure::Status(status),
        DispatchError::Azure(error) => OpenFailure::Failure(error.to_string()),
        DispatchError::Unbuilt { config } => OpenFailure::Failure(format!(
            "the {config} file content call is not implemented in this build"
        )),
        DispatchError::Reply => OpenFailure::Failure(String::from(
            "the file content dispatch answered with another reply kind",
        )),
    }
}

pub(super) fn text<'object>(object: &'object JsonObject, field: &str) -> Option<&'object str> {
    match object.get(field)? {
        Json::Text(text) => Some(text),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

pub(super) fn integer(object: &JsonObject, field: &str) -> Option<i64> {
    match object.get(field)? {
        Json::Number(number) => number.as_i64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

// afile_content(**data) forwards extra_headers and extra_body as the SDK's own arguments
pub(super) fn text_map(object: &JsonObject, field: &str) -> Option<BTreeMap<String, String>> {
    let Json::Object(entries) = object.get(field)? else {
        return None;
    };
    Some(
        entries
            .iter()
            .filter_map(|(name, value)| match value {
                Json::Text(text) => Some((name.clone(), text.clone())),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect(),
    )
}
