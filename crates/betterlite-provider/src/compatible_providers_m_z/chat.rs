use std::collections::BTreeMap;
use std::io::Error as IoError;

use betterlite_config::sections::compatible_providers_m_z::Settings;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat_content::{ChatContent, Mode, RefuseDownloads};
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use betterlite_openai::ovhcloud_chat::request::{
    ChatTransform as OvhCloudTransform, complete_url as ovhcloud_complete_url,
    transform_request as ovhcloud_request,
};
use betterlite_openai::sail_chat::SailChatConfig;
use betterlite_openai::sail_common::{PROVIDER as SAIL_PROVIDER, SailSettings};
use betterlite_openai::sambanova_chat;
use betterlite_openai::small_chat_hosts::{moonshot, novita::NovitaConfig};
use betterlite_prompts::arguments::json::{Json, Object};
use http::Method;
use secrecy::ExposeSecret as _;
use url::Url;

use self::params::Reasoning;
use super::identity::{self, Purpose};
use super::support::{rejected, sensitive};
use crate::operation::{ChatOperation, OperationError};
use crate::prepared::body::{chat_request_fields, convert, drop_nested_paths};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::regional_host_dispatch::compatible_gateway::{
    flatten_extra, gpt_complete_url, openai_body, standard_parameters,
};
use crate::transform_retry::TransformRetry;

mod maritalk;
mod params;

pub(super) fn prepare(
    provider: ProviderId,
    chat: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    let fallback = Settings::default();
    let settings = deployment
        .regional
        .as_deref()
        .map_or(&fallback, |runtime| &runtime.compatible_m_z);
    let effective = identity::effective_deployment(provider, deployment, settings, Purpose::Chat)?;
    let runtime = deployment.regional.as_deref();
    let reasoning = Reasoning {
        runtime,
        provider: <&'static str>::from(provider),
    };
    let supported = params::supported(provider, &chat.model, catalog, &effective, &reasoning);
    let mut listed = standard_parameters(&chat.request, &effective, &supported)?;
    listed.call_drop |= effective.global_drop_params;
    let mut optional = params::map(
        provider,
        &chat.model,
        catalog,
        &effective,
        settings,
        &reasoning,
        &listed,
    )?;
    optional.extend(listed.provider_fields.clone());
    // _stream_usage_tracking_updates: an acompletion stream whose model lists stream_options asks for the usage chunk
    if stream && supported.contains(&"stream_options") {
        ask_for_usage(&mut optional);
    }
    drop_nested_paths(&mut optional, &listed.additional_drop_params)?;
    let mut request_params = chat_request_fields(&chat.request)?.params;
    let explicit = match request_params.shift_remove("extra_headers") {
        None | Some(JsonValue::Null) => None,
        Some(value) => Some(convert(value)?),
    };
    let headers = headers(provider, settings, &effective, explicit)?;
    let url = complete_url(provider, &effective)?;
    let mut body = transform(
        provider,
        chat,
        &effective,
        &optional,
        settings,
        &reasoning,
        listed.call_drop,
    )?;
    // the router passes stream=false for buffered calls and openai_like always writes the flag
    body.insert(String::from("stream"), Json::Bool(stream));
    flatten_extra(&mut body)?;
    let prepared = Box::new(PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url,
            headers,
            body: serde_json::to_vec(&body).map_err(|source| OperationError::Encode { source })?,
            deadline: effective.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: chat.request.model.clone(),
    });
    Ok(if stream {
        PreparedRequest::Stream(prepared)
    } else {
        PreparedRequest::Chat(prepared)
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

fn transform(
    provider: ProviderId,
    chat: &ChatOperation,
    deployment: &Deployment,
    optional: &Object,
    settings: &Settings,
    reasoning: &Reasoning<'_>,
    drop_params: bool,
) -> Result<Object, OperationError> {
    let environment = BTreeMap::<String, String>::new();
    if provider == ProviderId::Ovhcloud {
        return ovhcloud_request(&OvhCloudTransform {
            model: &chat.model,
            messages: &chat.request.messages,
            optional_params: optional,
            environment: &environment,
            downloads: &RefuseDownloads,
        })
        .map_err(rejected);
    }
    if provider == ProviderId::Moonshot {
        let mut mapped = optional.clone();
        return moonshot::transform_request(
            reasoning,
            moonshot::TransformInput {
                model: &chat.model,
                messages: &chat.request.messages,
                optional_params: &mut mapped,
                environment: &environment,
                downloads: &RefuseDownloads,
            },
            Mode::Sync,
        )
        .map_err(rejected);
    }
    if provider == ProviderId::Sambanova {
        let messages =
            sambanova_chat::transform_messages(&chat.request.messages).map_err(rejected)?;
        return openai_body(
            &chat.model,
            &messages,
            optional,
            <&'static str>::from(provider),
            &deployment.api_base,
        );
    }
    if provider == ProviderId::Sail {
        let content = ChatContent {
            model: &chat.model,
            messages: &chat.request.messages,
            optional_params: optional,
            provider: Some(SAIL_PROVIDER),
            api_base: Some(&deployment.api_base),
            global_api_base: None,
            openai_system_messages_first: false,
            environment: &environment,
            downloads: &RefuseDownloads,
        };
        let config = SailChatConfig {
            settings: SailSettings {
                global_drop_params: settings.drop_params,
            },
        };
        return config
            .transform_request(&content, drop_params)
            .map_err(rejected);
    }
    if provider == ProviderId::Maritalk {
        return maritalk::body(
            &chat.model,
            &chat.request.messages,
            optional,
            &deployment.api_base,
        );
    }
    let provider_name = if provider == ProviderId::Zai {
        // ChatContent strips cache_control from every provider but a non-hosted openai one, and ZaiChatConfig keeps it
        "openai"
    } else {
        <&'static str>::from(provider)
    };
    openai_body(
        &chat.model,
        &chat.request.messages,
        optional,
        provider_name,
        &deployment.api_base,
    )
}

fn complete_url(provider: ProviderId, deployment: &Deployment) -> Result<Url, OperationError> {
    let base = Some(deployment.api_base.as_str()).filter(|value| !value.is_empty());
    let text = if provider == ProviderId::Maritalk {
        // OpenAILikeBase appends the endpoint with no trailing-slash trim, unless custom_endpoint was set
        format!("{}/chat/completions", base.unwrap_or_default())
    } else if provider == ProviderId::Moonshot {
        moonshot::complete_url(base)
    } else if provider == ProviderId::Ovhcloud {
        ovhcloud_complete_url(base)
    } else {
        gpt_complete_url(base)
    };
    Url::parse(&text).map_err(|source| OperationError::Encode {
        source: serde_json::Error::io(IoError::other(source)),
    })
}

fn headers(
    provider: ProviderId,
    settings: &Settings,
    deployment: &Deployment,
    explicit: Option<Headers>,
) -> Result<http::HeaderMap, OperationError> {
    let mut headers = if provider == ProviderId::Maritalk {
        // openai_like gets no headers from the dispatcher, not even the context's
        Headers::new()
    } else if provider == ProviderId::Ovhcloud {
        // OVHCloud forwards the context headers only, never litellm.headers
        explicit.unwrap_or_default()
    } else {
        context_headers(explicit, settings)
    };
    if provider == ProviderId::Maritalk {
        let Some(key) = deployment.api_key.as_ref() else {
            return Err(OperationError::MissingApiKey);
        };
        headers.insert(
            String::from("Content-Type"),
            String::from("application/json"),
        );
        headers.insert(
            String::from("Authorization"),
            format!("Bearer {}", key.expose_secret()),
        );
        return sensitive(&headers);
    }
    if provider == ProviderId::Novita {
        let validated = NovitaConfig::validate_environment(deployment.api_key.as_ref(), &headers)
            .map_err(rejected)?;
        return sensitive(&validated);
    }
    if let Some(key) = deployment.api_key.as_ref() {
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

fn context_headers(explicit: Option<Headers>, settings: &Settings) -> Headers {
    match explicit {
        Some(headers) if !headers.is_empty() => headers,
        Some(_) | None => settings.headers.clone().unwrap_or_default(),
    }
}
