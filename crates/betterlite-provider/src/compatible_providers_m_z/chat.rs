use crate::prepared::TextHeaders;
use betterlite_config::sections::compatible_providers_m_z::Settings;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use betterlite_openai::ovhcloud_chat::request::complete_url as ovhcloud_complete_url;
use betterlite_openai::small_chat_hosts::moonshot;
use betterlite_openai::small_chat_hosts::novita::NovitaConfig;
use betterlite_prompts::arguments::json::{Json, Object};
use secrecy::ExposeSecret as _;
use url::Url;

use self::params::Reasoning;
use super::identity;
use super::support::{parse_url, prepared, rejected, sensitive};
use crate::operation::{ChatOperation, OperationError, OperationRequest, RequestKind};
use crate::prepared::PreparedRequest;
use crate::prepared::body::{
    drop_nested_paths,
    headers::{mark_sensitive, sdk_accept, supplied_error},
    stream_options::sdk_stream_options,
};
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::Purpose;
use crate::regional_host_dispatch::compatible_gateway::{
    flatten_extra, gpt_complete_url, standard_parameters,
};

mod bodies;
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
    catalog: &'request CatalogCapabilities,
    reasoning: Reasoning<'request>,
}

// The listed options after the host's mapping, before the body transform.
struct Mapped {
    optional: Object,
    call_drop: bool,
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
        catalog,
        reasoning: Reasoning {
            runtime: deployment.regional.as_deref(),
            provider: <&'static str>::from(provider),
        },
    };
    let protected = TextHeaders::current().filter(|text| {
        supplied.is_none() && provider != ProviderId::Maritalk && !text.merged.is_empty()
    });
    let headers = resolved_headers(&context, supplied, protected.as_deref())?;
    let request = build(&context, headers.clone(), stream, protected.as_deref())?;
    Ok(Prepared {
        messages: &chat.request.messages,
        deployment: effective,
        headers,
        request,
    })
}

fn resolved_headers(
    context: &Context<'_>,
    supplied: Option<Headers>,
    protected: Option<&TextHeaders>,
) -> Result<Headers, OperationError> {
    if let Some(text) = protected {
        return Ok(TextHeaders::public_values(&text.merged));
    }
    let explicit = match supplied {
        Some(headers) => Some(headers),
        None => context
            .chat
            .request
            .supplied_headers()
            .map_err(supplied_error)?,
    };
    Ok(context_headers(context, explicit))
}

fn build(
    context: &Context<'_>,
    fields: Headers,
    stream: bool,
    protected: Option<&TextHeaders>,
) -> Result<PreparedRequest, OperationError> {
    let mut mapped = mapped_parameters(context)?;
    let url = complete_url(context)?;
    // the openai_compatible members reach openai_chat_completions, and the native ones post through their own handlers
    if stream && !NATIVE_CHAT.contains(&context.provider) {
        sdk_stream_options(context.deployment, url.as_str(), &mut mapped.optional)?;
    }
    let mut headers = headers(context, fields)?;
    if let Some(text) = protected {
        text.insert_compatible(
            &mut headers,
            context.provider,
            context.deployment.api_key.is_some(),
        )?;
    }
    mark_sensitive(&mut headers);
    let mut body = bodies::transform(context, &mapped.optional, mapped.call_drop)?;
    if stream || NATIVE_CHAT.contains(&context.provider) {
        body.insert(String::from("stream"), Json::Bool(stream));
    }
    flatten_extra(&mut body)?;
    let prepared = prepared(
        context.deployment,
        context.chat.request.model.clone(),
        url,
        headers,
        &body,
    )?;
    Ok(if stream {
        PreparedRequest::Stream(prepared)
    } else {
        PreparedRequest::Chat(prepared)
    })
}

fn mapped_parameters(context: &Context<'_>) -> Result<Mapped, OperationError> {
    let supported = params::supported(context);
    let mut listed = standard_parameters(&context.chat.request, context.deployment, &supported)?;
    listed.call_drop |= context.deployment.global_drop_params;
    let mut optional = params::map(context, &listed, &supported)?;
    optional.extend(listed.provider_fields.clone());
    drop_nested_paths(&mut optional, &listed.additional_drop_params)?;
    Ok(Mapped {
        optional,
        call_drop: listed.call_drop,
    })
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
    parse_url(&text)
}

fn headers(context: &Context<'_>, mut headers: Headers) -> Result<http::HeaderMap, OperationError> {
    if context.provider == ProviderId::Maritalk && context.deployment.api_key.is_none() {
        return Err(OperationError::MissingApiKey);
    }
    if !NATIVE_CHAT.contains(&context.provider) {
        sdk_accept(&mut headers, context.deployment);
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
