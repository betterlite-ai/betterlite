use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::fireworks_catalog_metadata::Catalog as FireworksCatalog;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::fireworks_ai_chat_params::mapping::map_openai_params as fireworks_map;
use betterlite_openai::fireworks_ai_chat_params::supported::supported_openai_params as fireworks_supported;
use betterlite_openai::groq_chat::options::{
    MapParams, SupportedParams, get_supported_openai_params, map_openai_params as groq_map,
};
use betterlite_openai::nvidia_nim_chat::NvidiaNimConfig;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers as OpenAiHeaders, Object as OpenAiObject,
    OpenAiConfig, OpenAiSettings,
};
use betterlite_openai::perplexity_chat::supported_openai_params as perplexity_supported;
use betterlite_openai::reasoning_models::DropParams;
use betterlite_openai::together_ai_chat::{OptionMapping, TogetherAiChatConfig};
use betterlite_prompts::arguments::json::{Json, Object};
use futures_util::executor::block_on;
use http::HeaderMap;
use thiserror::Error;

use crate::operation::OperationError;
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::compatible_gateway::standard_parameters;

use super::{HostedPlatform, HostedSettings};

#[derive(Debug, Error)]
enum MapError {
    #[error(transparent)]
    Groq(#[from] betterlite_openai::groq_chat::error::GroqChatError),
    #[error(transparent)]
    Together(#[from] betterlite_openai::together_ai_chat::TogetherChatError),
    #[error(transparent)]
    Fireworks(#[from] betterlite_openai::fireworks_ai_chat_params::FireworksChatParamsError),
}

fn config() -> OpenAiConfig {
    OpenAiConfig {
        family: ConfigFamily::OpenAi,
        api_key: None,
        headers: OpenAiHeaders::new(),
        settings: OpenAiSettings::default(),
    }
}

// get_optional_params: the platform's allowlist, its own mapping, then the provider fields under extra_body.
pub(super) fn optional_params(
    platform: HostedPlatform,
    request: &ChatRequest,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    hosted: &HostedSettings,
) -> Result<Object, OperationError> {
    let openai = config();
    let model = deployment.model.as_str();
    let supported = supported(platform, model, &openai, catalog, hosted)?;
    let listed = standard_parameters(request, deployment, &supported)?;
    let mapped = mapped(
        platform,
        model,
        &listed.standard,
        catalog,
        hosted,
        deployment,
        listed.call_drop,
    )?;
    let mut optional: Object = body::convert(mapped)?;
    merge_provider_fields(&mut optional, listed.provider_fields)?;
    body::drop_nested_paths(&mut optional, &listed.additional_drop_params)?;
    Ok(optional)
}

fn supported(
    platform: HostedPlatform,
    model: &str,
    openai: &OpenAiConfig,
    catalog: &CatalogCapabilities,
    hosted: &HostedSettings,
) -> Result<Vec<&'static str>, OperationError> {
    match platform {
        HostedPlatform::FireworksAi => {
            let mut capabilities = &*hosted.catalog;
            let fireworks = FireworksCatalog::new();
            Ok(block_on(fireworks_supported(
                &mut capabilities,
                &fireworks,
                model,
            )))
        }
        HostedPlatform::TogetherAi => Ok(TogetherAiChatConfig {
            base: openai.clone(),
        }
        .supported_params(model, catalog, &*hosted.catalog)),
        HostedPlatform::Groq => get_supported_openai_params(&SupportedParams {
            model,
            config: openai,
            catalog,
            capabilities: &*hosted.catalog,
        })
        .map_err(|error| map_error(MapError::Groq(error))),
        HostedPlatform::Cloudflare => Ok(openai.supported_params(model, catalog)),
        HostedPlatform::Perplexity => Ok(perplexity_supported(&*hosted.catalog, model)),
        HostedPlatform::NvidiaNim => Ok(NvidiaNimConfig::supported_params(model)),
    }
}

fn mapped(
    platform: HostedPlatform,
    model: &str,
    standard: &OpenAiObject,
    catalog: &CatalogCapabilities,
    hosted: &HostedSettings,
    deployment: &Deployment,
    call_drop: bool,
) -> Result<OpenAiObject, OperationError> {
    let openai = config();
    match platform {
        HostedPlatform::NvidiaNim => Ok(NvidiaNimConfig::map_params(
            model,
            standard,
            OpenAiObject::new(),
        )),
        HostedPlatform::Groq => {
            let empty = OpenAiObject::new();
            let mapped = groq_map(&MapParams {
                model,
                non_default: standard,
                optional_params: &empty,
                config: &openai,
                catalog,
                capabilities: &*hosted.catalog,
                drop_params: call_drop,
            })
            .map_err(|error| map_error(MapError::Groq(error)))?;
            Ok(mapped.optional_params)
        }
        HostedPlatform::TogetherAi => {
            let mut optional = OpenAiObject::new();
            TogetherAiChatConfig {
                base: openai.clone(),
            }
            .map_openai_params(
                OptionMapping {
                    model,
                    non_default_params: standard,
                    optional_params: &mut optional,
                    catalog,
                    drop_params: DropParams {
                        global: deployment.global_drop_params,
                        request: call_drop,
                    },
                },
                &*hosted.catalog,
            )
            .map_err(|error| map_error(MapError::Together(error)))?;
            Ok(optional)
        }
        HostedPlatform::FireworksAi => {
            let mut capabilities = &*hosted.catalog;
            let fireworks = FireworksCatalog::new();
            let pairs = standard
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect::<Vec<_>>();
            let mut optional = OpenAiObject::new();
            block_on(fireworks_map(
                &mut capabilities,
                &fireworks,
                model,
                &pairs,
                &mut optional,
            ))
            .map_err(|error| map_error(MapError::Fireworks(error)))?;
            Ok(optional)
        }
        HostedPlatform::Perplexity | HostedPlatform::Cloudflare => Ok(standard.clone()),
    }
}

// add_provider_specific_params_to_optional_params: the provider fields travel under extra_body, which the
// OpenAI client flattens over the body at send time.
fn merge_provider_fields(
    optional: &mut Object,
    provider_fields: Object,
) -> Result<(), OperationError> {
    if provider_fields.is_empty() {
        return Ok(());
    }
    let mut extra = match optional.shift_remove("extra_body") {
        None => Object::new(),
        Some(Json::Object(existing)) => existing,
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(OperationError::Parameters {
                source: betterlite_models::params::ParameterError::NotAnObject {
                    name: String::from("extra_body"),
                },
            });
        }
    };
    extra.extend(provider_fields);
    optional.insert(String::from("extra_body"), Json::Object(extra));
    Ok(())
}

// A mapped parameter the platform refuses is the 400 get_optional_params raises before any request.
fn map_error(error: MapError) -> OperationError {
    let status = match &error {
        MapError::Groq(error) => error.status_code(),
        MapError::Together(error) => error.status_code(),
        MapError::Fireworks(error) => error.status_code().unwrap_or(400),
    };
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: error.to_string().into_bytes(),
        }),
    }
}

// A transform failure before the request leaves is the status and text LiteLLM renders as the provider's error.
pub(super) fn provider_error(status: u16, message: String) -> OperationError {
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: message.into_bytes(),
        }),
    }
}
