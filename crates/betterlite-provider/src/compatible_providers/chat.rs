use super::error::BindingError;
use super::parameters::Parameters;
use crate::operation::ChatOperation;
use crate::prepared::body::{
    convert, drop_nested_paths,
    headers::{insert_compatible, mark_sensitive, supplied_error},
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::regional_host_dispatch::compatible_gateway::{
    flatten_extra, openai_body, standard_parameters,
};
use crate::transform_retry::TransformRetry;
use betterlite_config::sections::compatible_provider_settings::Settings;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::lookup::{info::ModelQuery, resolve::find_info};
use betterlite_openai::agent_and_diffusion_hosts::heroku::HerokuChatConfig;
use betterlite_openai::bytez_wire::{messages::RawMessage, request::request_body};
use betterlite_openai::chat_content::{Mode, RefuseDownloads};
use betterlite_openai::deepseek_chat::request::{
    RequestInput, transform_request as deepseek_request,
};
use betterlite_openai::host_model_identity::clarifai_request_model;
use betterlite_openai::json_provider_policy::ChatCapabilities;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, OpenAiConfig, OpenAiSettings,
};
use betterlite_openai::{deepinfra::chat as deepinfra, gdc_policy};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;
use http::Method;
use std::collections::BTreeMap;

// These provider configs list stream among their supported params, so the proxy's stream=False reaches the body.
const STREAM_FALSE_PROVIDERS: [ProviderId; 8] = [
    ProviderId::Cometapi,
    ProviderId::Compactifai,
    ProviderId::Datarobot,
    ProviderId::Deepseek,
    ProviderId::Gdc,
    ProviderId::GradientAi,
    ProviderId::Heroku,
    ProviderId::TextCompletionInception,
];

pub(super) fn prepare(
    provider: ProviderId,
    chat: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
) -> Result<PreparedRequest, BindingError> {
    let fallback = Settings::default();
    let settings = deployment
        .regional
        .as_deref()
        .map_or(&fallback, |runtime| &runtime.compatible);
    let json = super::selection::select(provider, &chat.model, catalog)?;
    let parent = OpenAiConfig {
        family: ConfigFamily::Other,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    };
    let (capabilities, supports_vision) = capabilities(provider, deployment);
    let parameters = Parameters {
        provider,
        model: &chat.model,
        parent: &parent,
        catalog,
        json: json.as_ref(),
        capabilities,
        supports_vision,
    };
    prepare_http(&parameters, chat, deployment, settings)
}

fn prepare_http(
    parameters: &Parameters<'_>,
    chat: &ChatOperation,
    deployment: &Deployment,
    settings: &Settings,
) -> Result<PreparedRequest, BindingError> {
    let provider = parameters.provider;
    let mut listed = standard_parameters(&chat.request, deployment, &parameters.supported())?;
    listed.call_drop |= deployment.global_drop_params;
    let mut optional = parameters.map(&listed)?;
    drop_nested_paths(&mut optional, &listed.additional_drop_params)?;
    let supplied = chat.request.supplied_headers().map_err(supplied_error)?;
    let mut headers = super::wire::headers(provider, chat, deployment, supplied)?;
    if let Some(text) = &chat.request.text_headers {
        insert_compatible(text, &mut headers, provider, false)?;
    }
    mark_sensitive(&mut headers);
    let url = super::wire::endpoint(provider, deployment, settings, &optional, parameters.json)?;
    let mut body = transform(parameters, chat, deployment, &optional)?;
    if writes_stream(provider, chat, deployment) {
        body.insert(String::from("stream"), Json::Bool(chat.request.stream));
    }
    flatten_extra(&mut body)?;
    let prepared = Box::new(PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url,
            headers,
            body: serde_json::to_vec(&body)?,
            deadline: deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: chat.request.model.clone(),
    });
    Ok(if chat.request.stream {
        PreparedRequest::Stream(prepared)
    } else {
        PreparedRequest::Chat(prepared)
    })
}

fn writes_stream(provider: ProviderId, chat: &ChatOperation, deployment: &Deployment) -> bool {
    chat.request.stream
        || STREAM_FALSE_PROVIDERS.contains(&provider)
        || deployment
            .regional
            .as_deref()
            .is_some_and(|runtime| runtime.hosted.experimental_handler)
}

fn transform(
    parameters: &Parameters<'_>,
    chat: &ChatOperation,
    deployment: &Deployment,
    optional: &Object,
) -> Result<Object, BindingError> {
    let environment = BTreeMap::<String, String>::new();
    let input = deepinfra::ChatTransform {
        model: &chat.model,
        messages: &chat.request.messages,
        optional_params: optional,
        environment: &environment,
        downloads: &RefuseDownloads,
    };
    if parameters.provider == ProviderId::Bytez {
        let messages: Vec<RawMessage> = convert(input.messages)?;
        return Ok(convert(request_body(&messages, optional)?)?);
    }
    if parameters.provider == ProviderId::Deepseek {
        return Ok(deepseek_request(
            &RequestInput {
                model: input.model,
                messages: input.messages,
                optional_params: optional,
                supports_vision: parameters.supports_vision,
                supports_reasoning: parameters.capabilities.supports_reasoning,
            },
            Mode::Sync,
        )?);
    }
    if let Some(body) = transform_shared(parameters.provider, &input)? {
        return Ok(body);
    }
    transform_openai(parameters, &input, &deployment.api_base)
}

fn transform_shared(
    provider: ProviderId,
    input: &deepinfra::ChatTransform<'_>,
) -> Result<Option<Object>, BindingError> {
    let body = if provider == ProviderId::Deepinfra {
        deepinfra::transform_request(input, Mode::Sync)?
    } else if provider == ProviderId::Gdc {
        gdc_policy::transform_request(
            input.model,
            input.messages,
            input.optional_params,
            input.environment,
            input.downloads,
        )?
    } else if provider == ProviderId::Heroku {
        HerokuChatConfig::transform_request(
            input.model,
            input.messages,
            &convert(input.optional_params)?,
            Mode::Sync,
        )?
    } else {
        return Ok(None);
    };
    Ok(Some(body))
}

fn transform_openai(
    parameters: &Parameters<'_>,
    input: &deepinfra::ChatTransform<'_>,
    api_base: &str,
) -> Result<Object, BindingError> {
    let messages = parameters
        .json
        .map(|policy| policy.transform_messages(input.messages))
        .transpose()?
        .unwrap_or_else(|| input.messages.to_vec());
    let model = if parameters.provider == ProviderId::Clarifai {
        clarifai_request_model(Some(input.model))?.unwrap_or_else(|| input.model.to_owned())
    } else {
        input.model.to_owned()
    };
    Ok(openai_body(
        &model,
        &messages,
        input.optional_params,
        &parameters.provider.to_string(),
        api_base,
    )?)
}

fn capabilities(provider: ProviderId, deployment: &Deployment) -> (ChatCapabilities, bool) {
    let Some(runtime) = deployment.regional.as_deref() else {
        return (ChatCapabilities::default(), false);
    };
    let slug = provider.to_string();
    let query = ModelQuery {
        model: &deployment.model,
        provider: Some(&slug),
    };
    let found = find_info(&runtime.model_cost.load().catalog, &BEDROCK_NAMES, &query)
        .ok()
        .flatten();
    let chat = ChatCapabilities {
        supports_function_calling: found
            .as_ref()
            .is_some_and(|info| info.capabilities.supports_function_calling == Some(true)),
        supports_reasoning: found
            .as_ref()
            .is_some_and(|info| info.capabilities.supports_reasoning == Some(true)),
    };
    let vision = found
        .as_ref()
        .is_some_and(|info| info.capabilities.supports_vision == Some(true));
    (chat, vision)
}

#[path = "tests/capabilities.rs"]
mod tests;
