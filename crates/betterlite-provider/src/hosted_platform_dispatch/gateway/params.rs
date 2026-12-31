use betterlite_config::sections::settings::JsonValue;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::fireworks_catalog_metadata::Catalog as FireworksCatalog;
use betterlite_models::params::ParameterError;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::fireworks_ai_chat_params::FireworksChatParamsError;
use betterlite_openai::fireworks_ai_chat_params::mapping::map_openai_params as fireworks_map;
use betterlite_openai::fireworks_ai_chat_params::supported::supported_openai_params as fireworks_supported;
use betterlite_openai::groq_chat::error::GroqChatError;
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
use betterlite_openai::together_ai_chat::TogetherChatError;
use betterlite_openai::together_ai_chat::{OptionMapping, TogetherAiChatConfig};
use betterlite_prompts::arguments::json::{Json, Object};
use futures_executor::block_on;
use http::HeaderMap;
use thiserror::Error;

use crate::operation::OperationError;
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::regional_host_dispatch::compatible_gateway::standard_parameters;
use crate::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT as STREAM_ABSENT;

use super::{HostedPlatform, HostedSettings};

#[derive(Debug, Error)]
enum MapError {
    #[error(transparent)]
    Groq(#[from] GroqChatError),
    #[error(transparent)]
    Together(#[from] TogetherChatError),
    #[error(transparent)]
    Fireworks(#[from] FireworksChatParamsError),
}

// The hosted runtime a deployment runs against: its cost map, the key section and the configured embedding format.
#[derive(Clone, Copy)]
pub(super) struct Context<'context> {
    pub(super) catalog: &'context CatalogCapabilities,
    pub(super) hosted: &'context HostedSettings,
    pub(super) deployment: &'context Deployment,
}

// Together, Groq and Cloudflare extend the plain OpenAIGPTConfig, so an unknown model gets no reasoning_effort from the base list
fn config() -> OpenAiConfig {
    OpenAiConfig {
        family: ConfigFamily::Other,
        api_key: None,
        headers: OpenAiHeaders::new(),
        settings: OpenAiSettings::default(),
    }
}

// get_optional_params: the platform's allowlist, its own mapping, then the provider fields under extra_body.
pub(super) fn optional_params(
    platform: HostedPlatform,
    request: &ChatRequest,
    context: Context<'_>,
) -> Result<Object, OperationError> {
    let model = context.deployment.model.as_str();
    let names =
        |target: &str| supported(platform, target, context.catalog, &context.hosted.catalog);
    let deployment_names = names(model)?;
    let hint = request
        .passthrough
        .get("base_model")
        .and_then(JsonValue::as_str);
    let validate =
        |accepted: &[&'static str]| standard_parameters(request, context.deployment, accepted);
    let listed = if let Some(base) = hint.filter(|base| !base.is_empty() && *base != model) {
        let mut accepted = names(base)?;
        accepted.extend_from_slice(&deployment_names);
        validate(&accepted)?
    } else {
        validate(&deployment_names)?
    };
    let (mut optional, remaining) = mapped(platform, &listed.standard, &context, listed.call_drop)?;
    if platform == HostedPlatform::Perplexity {
        optional.retain(|name, _| deployment_names.contains(&name.as_str()));
    }
    let mut provider_fields = listed.provider_fields;
    provider_fields.retain(|name, _value| name != STREAM_ABSENT && name != "base_model");
    merge_provider_fields(&mut optional, provider_fields)?;
    let mut non_default = remaining.unwrap_or(listed.standard);
    for name in listed.allowed_openai_params {
        if let Some(value) = non_default.remove(&name) {
            optional.entry(name).or_insert(body::convert(value)?);
        }
    }
    body::drop_nested_paths(&mut optional, &listed.additional_drop_params)?;
    set_stream(&mut optional, platform, request, context.hosted);
    Ok(optional)
}

fn set_stream(
    optional: &mut Object,
    platform: HostedPlatform,
    request: &ChatRequest,
    hosted: &HostedSettings,
) {
    // The bridge marks an absent stream flag because the OpenAI client pops it for buffered calls.
    let absent = !request.stream && request.passthrough.contains_key(STREAM_ABSENT);
    let pops_stream =
        platform == HostedPlatform::Perplexity || platform == HostedPlatform::NvidiaNim;
    if !absent && (request.stream || !pops_stream || hosted.experimental_handler) {
        optional.insert(String::from("stream"), Json::Bool(request.stream));
    }
}

// get_supported_openai_params of the platform's config, which ChatParams answers for the same tags; capabilities is the cost map the platform's gates read
pub(crate) fn supported(
    platform: HostedPlatform,
    model: &str,
    catalog: &CatalogCapabilities,
    capabilities: &ModelCatalog,
) -> Result<Vec<&'static str>, OperationError> {
    match platform {
        HostedPlatform::FireworksAi => {
            let mut reader = capabilities;
            let fireworks = FireworksCatalog::new();
            Ok(block_on(fireworks_supported(
                &mut reader,
                &fireworks,
                model,
            )))
        }
        HostedPlatform::TogetherAi => Ok(TogetherAiChatConfig { base: config() }.supported_params(
            model,
            catalog,
            capabilities,
        )),
        HostedPlatform::Groq => get_supported_openai_params(&SupportedParams {
            model,
            config: &config(),
            catalog,
            capabilities,
        })
        .map_err(|error| map_error(&MapError::Groq(error))),
        HostedPlatform::Cloudflare => Ok(config().supported_params(model, catalog)),
        HostedPlatform::Perplexity => Ok(perplexity_supported(capabilities, model)),
        HostedPlatform::NvidiaNim => Ok(NvidiaNimConfig::supported_params(model)),
    }
}

fn mapped(
    platform: HostedPlatform,
    standard: &OpenAiObject,
    context: &Context<'_>,
    call_drop: bool,
) -> Result<(Object, Option<OpenAiObject>), OperationError> {
    let model = context.deployment.model.as_str();
    let mut optional = OpenAiObject::new();
    match platform {
        HostedPlatform::NvidiaNim => {
            optional = NvidiaNimConfig::map_params(model, standard, OpenAiObject::new());
        }
        HostedPlatform::Groq => {
            let groq = groq_map(&MapParams {
                model,
                non_default: standard,
                optional_params: &optional,
                config: &config(),
                catalog: context.catalog,
                capabilities: &*context.hosted.catalog,
                drop_params: call_drop,
            })
            .map_err(|error| map_error(&MapError::Groq(error)))?;
            // Groq consumes search options to build a tool, so only its remaining inputs can be restored.
            return Ok((body::convert(groq.optional_params)?, Some(groq.non_default)));
        }
        HostedPlatform::TogetherAi => {
            context.map_together(standard, &mut optional, call_drop)?;
        }
        HostedPlatform::FireworksAi => {
            map_fireworks(model, standard, context, &mut optional)?;
        }
        HostedPlatform::Perplexity | HostedPlatform::Cloudflare => optional.clone_from(standard),
    }
    Ok((body::convert(optional)?, None))
}

// add_provider_specific_params_to_optional_params: the provider fields travel under extra_body, which the client flattens at send time.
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
                source: ParameterError::NotAnObject {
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
fn map_error(error: &MapError) -> OperationError {
    let status = match error {
        MapError::Groq(source) => source.status_code(),
        MapError::Together(source) => source.status_code(),
        MapError::Fireworks(source) => source.status_code().unwrap_or(400),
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

fn map_fireworks(
    model: &str,
    standard: &OpenAiObject,
    context: &Context<'_>,
    optional: &mut OpenAiObject,
) -> Result<(), OperationError> {
    let mut capabilities = &*context.hosted.catalog;
    let fireworks = FireworksCatalog::new();
    let pairs = standard
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect::<Vec<_>>();
    block_on(fireworks_map(
        &mut capabilities,
        &fireworks,
        model,
        &pairs,
        optional,
    ))
    .map_err(|error| map_error(&MapError::Fireworks(error)))?;
    Ok(())
}

impl Context<'_> {
    fn map_together(
        &self,
        standard: &OpenAiObject,
        optional: &mut OpenAiObject,
        call_drop: bool,
    ) -> Result<(), OperationError> {
        TogetherAiChatConfig { base: config() }
            .map_openai_params(
                OptionMapping {
                    model: self.deployment.model.as_str(),
                    non_default_params: standard,
                    optional_params: optional,
                    catalog: self.catalog,
                    drop_params: DropParams {
                        global: self.deployment.global_drop_params,
                        request: call_drop,
                    },
                },
                &*self.hosted.catalog,
            )
            .map_err(|error| map_error(&MapError::Together(error)))
    }
}
