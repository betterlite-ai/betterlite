use std::io::Error as IoError;

use betterlite_config::sections::compatible_providers_m_z::Settings;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use betterlite_openai::ovhcloud_chat::request::complete_url as ovhcloud_complete_url;
use betterlite_openai::small_chat_hosts::moonshot;
use betterlite_openai::small_chat_hosts::novita::NovitaConfig;
use betterlite_prompts::arguments::json::{Json, Object};
use http::Method;
use secrecy::ExposeSecret as _;
use url::Url;

use self::params::Reasoning;
use super::identity::{self, Purpose};
use super::support::{rejected, sensitive};
use crate::operation::{ChatOperation, OperationError, OperationRequest, RequestKind};
use crate::prepared::body::{chat_request_fields, convert, drop_nested_paths};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::regional_host_dispatch::compatible_gateway::{
    flatten_extra, gpt_complete_url, standard_parameters,
};
use crate::transform_retry::TransformRetry;

mod bodies;
mod maritalk;
mod params;

// openai_like always writes the flag, and _complete_nadir and _complete_ovhcloud pass the router's stream=False into the body.
pub(super) const NATIVE_CHAT: [ProviderId; 3] = [
    ProviderId::Maritalk,
    ProviderId::Nadir,
    ProviderId::Ovhcloud,
];

// The values every stage of one chat request shares; deployment is the effective one.
struct Context<'request> {
    provider: ProviderId,
    chat: &'request ChatOperation,
    deployment: &'request Deployment,
    settings: &'request Settings,
    reasoning: Reasoning<'request>,
}

// The listed options after the host's mapping, before the body transform.
struct Mapped {
    optional: Object,
    call_drop: bool,
    stream_options: bool,
}

pub(super) struct Prepared<'chat> {
    pub(super) messages: &'chat [ChatMessage],
    pub(super) deployment: Deployment,
    pub(super) headers: Headers,
    pub(super) request: PreparedRequest,
}

pub(super) fn prepare<'chat>(
    provider: ProviderId,
    operation: &'chat OperationRequest,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    supplied: Option<Headers>,
) -> Result<Prepared<'chat>, OperationError> {
    let (RequestKind::Chat(chat) | RequestKind::Stream(chat)) = operation.kind() else {
        return Err(OperationError::UnsupportedOperation {
            provider: provider.to_string(),
            operation: String::from("chat"),
        });
    };
    let stream = matches!(operation, OperationRequest::Stream(_));
    let fallback = Settings::default();
    let settings = deployment
        .regional
        .as_deref()
        .map_or(&fallback, |runtime| &runtime.compatible_m_z);
    let effective = identity::effective_deployment(provider, deployment, settings, Purpose::Chat)?;
    let context = Context {
        provider,
        chat,
        deployment: &effective,
        settings,
        reasoning: Reasoning {
            runtime: deployment.regional.as_deref(),
            provider: <&'static str>::from(provider),
        },
    };
    let explicit = match supplied {
        Some(headers) => Some(headers),
        None => explicit_headers(chat)?,
    };
    let headers = context_headers(&context, explicit);
    let request = build(&context, catalog, headers.clone(), stream)?;
    Ok(Prepared {
        messages: &chat.request.messages,
        deployment: effective,
        headers,
        request,
    })
}

fn build(
    context: &Context<'_>,
    catalog: &CatalogCapabilities,
    fields: Headers,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    let mut mapped = mapped_parameters(context, catalog)?;
    if stream && mapped.stream_options {
        ask_for_usage(&mut mapped.optional);
    }
    let headers = headers(context, fields)?;
    let url = complete_url(context)?;
    let mut body = bodies::transform(context, &mapped.optional, mapped.call_drop)?;
    if stream || NATIVE_CHAT.contains(&context.provider) {
        body.insert(String::from("stream"), Json::Bool(stream));
    }
    flatten_extra(&mut body)?;
    prepared(context, url, headers, &body, stream)
}

fn mapped_parameters(
    context: &Context<'_>,
    catalog: &CatalogCapabilities,
) -> Result<Mapped, OperationError> {
    let supported = params::supported(
        context.provider,
        &context.chat.model,
        catalog,
        context.deployment,
        &context.reasoning,
    );
    let mut listed = standard_parameters(&context.chat.request, context.deployment, &supported)?;
    listed.call_drop |= context.deployment.global_drop_params;
    let mut optional = params::map(&params::Mapping {
        provider: context.provider,
        model: &context.chat.model,
        catalog,
        settings: context.settings,
        reasoning: &context.reasoning,
        listed: &listed,
        supported: &supported,
    })?;
    optional.extend(listed.provider_fields.clone());
    drop_nested_paths(&mut optional, &listed.additional_drop_params)?;
    Ok(Mapped {
        optional,
        call_drop: listed.call_drop,
        stream_options: supported.contains(&"stream_options"),
    })
}

fn explicit_headers(chat: &ChatOperation) -> Result<Option<Headers>, OperationError> {
    let mut request_params = chat_request_fields(&chat.request)?.params;
    Ok(match request_params.shift_remove("extra_headers") {
        None | Some(JsonValue::Null) => None,
        Some(value) => Some(convert(value)?),
    })
}

// the caller's own options stay, a value that is not an object is replaced, and an explicit false is overwritten
fn ask_for_usage(optional: &mut Object) {
    if let Some(Json::Object(options)) = optional.get_mut("stream_options") {
        options.insert(String::from("include_usage"), Json::Bool(true));
        return;
    }
    optional.insert(
        String::from("stream_options"),
        Json::Object(Object::from([(
            String::from("include_usage"),
            Json::Bool(true),
        )])),
    );
}

fn complete_url(context: &Context<'_>) -> Result<Url, OperationError> {
    let base = Some(context.deployment.api_base.as_str()).filter(|value| !value.is_empty());
    let text = if context.provider == ProviderId::Maritalk {
        // OpenAILikeBase appends the endpoint with no trailing-slash trim, unless custom_endpoint was set
        format!("{}/chat/completions", base.unwrap_or_default())
    } else if context.provider == ProviderId::Moonshot {
        moonshot::complete_url(base)
    } else if context.provider == ProviderId::Ovhcloud {
        ovhcloud_complete_url(base)
    } else {
        gpt_complete_url(base)
    };
    Url::parse(&text).map_err(|source| OperationError::Encode {
        source: serde_json::Error::io(IoError::other(source)),
    })
}

fn headers(context: &Context<'_>, mut headers: Headers) -> Result<http::HeaderMap, OperationError> {
    if context.provider == ProviderId::Maritalk && context.deployment.api_key.is_none() {
        return Err(OperationError::MissingApiKey);
    }
    if context.provider == ProviderId::Novita {
        let validated =
            NovitaConfig::validate_environment(context.deployment.api_key.as_ref(), &headers)
                .map_err(rejected)?;
        return sensitive(&validated);
    }
    if let Some(key) = context.deployment.api_key.as_ref() {
        headers.insert(
            String::from("Authorization"),
            format!("Bearer {}", key.expose_secret()),
        );
    }
    if !headers.contains_key("content-type") && !headers.contains_key("Content-Type") {
        headers.insert(
            String::from("Content-Type"),
            String::from("application/json"),
        );
    }
    sensitive(&headers)
}

fn context_headers(context: &Context<'_>, explicit: Option<Headers>) -> Headers {
    if context.provider == ProviderId::Maritalk {
        return Headers::new();
    }
    if context.provider == ProviderId::Ovhcloud {
        return explicit.unwrap_or_default();
    }
    match explicit {
        Some(headers) if !headers.is_empty() => headers,
        Some(_) | None => context.settings.headers.clone().unwrap_or_default(),
    }
}

fn prepared(
    context: &Context<'_>,
    url: Url,
    headers: http::HeaderMap,
    body: &Object,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    let encoded = serde_json::to_vec(body).map_err(|source| OperationError::Encode { source })?;
    let prepared = Box::new(PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url,
            headers,
            body: encoded,
            deadline: context.deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: context.chat.request.model.clone(),
    });
    Ok(if stream {
        PreparedRequest::Stream(prepared)
    } else {
        PreparedRequest::Chat(prepared)
    })
}
