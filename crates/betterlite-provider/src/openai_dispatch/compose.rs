use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::credentials::stream_options::apply_stream_options;
use betterlite_openai::credentials::{ExplicitCredentials, LiteLlmGlobals, get_openai_credentials};
use betterlite_openai::embedding::{EmbeddingRequest, EncodingFormat};
use betterlite_openai::openai_base_config::{Headers, Object, OpenAiSettings};
use http::Method;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

use crate::operation::OperationError;
use crate::prepared::body::{chat_fields, encode, request_fields};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::transform_retry::TransformRetry;

use super::EMBEDDING_BODY_LIMIT;
use super::call::{ChatCall, Composition, Credentials, EmbeddingCall, Resolved};
use super::error::OpenAiProviderError;
use super::headers::{chat_headers, embedding_headers, present_text, resolved_headers};
use super::metadata::requester_metadata;
use super::system_first::instructions_first;

const NONE_FORMAT: &str = "none";
const NEVER_SENT: [&str; 5] = [
    "mock_response",
    "mock_tool_calls",
    "headers",
    "extra_headers",
    "default_headers",
];

// What a prepared chat call keeps for the failure log.
pub struct ChatPlan {
    pub prepared: PreparedRequest,
    pub api_base: String,
    // main.py logs the resolved header map itself, after the experimental handler has added its own entries
    pub logged_headers: Option<Headers>,
}

// B500 resolves the base, the key and the organization the same way for both the chat and the text branch.
#[must_use]
pub fn resolve(composition: &Composition, explicit: &Credentials) -> Resolved {
    let globals = LiteLlmGlobals {
        api_base: composition.globals.api_base.clone(),
        api_key: composition.globals.api_key.clone(),
        openai_key: composition.globals.openai_key.clone(),
        organization: composition.globals.organization.clone(),
    };
    let resolved = get_openai_credentials(
        ExplicitCredentials {
            api_base: explicit.api_base.clone(),
            api_key: explicit.api_key.clone(),
            organization: explicit.organization.clone(),
        },
        globals,
        &composition.credentials,
        composition.env_api_key.clone(),
    );
    Resolved {
        api_base: resolved.api_base,
        api_key: resolved.api_key,
        organization: resolved.organization,
    }
}

pub fn chat_plan(
    composition: &Composition,
    call: &ChatCall,
) -> Result<ChatPlan, OpenAiProviderError> {
    let credentials = resolve(composition, &call.credentials);
    let deployment = chat_deployment(composition, call, &credentials)?;
    let body = chat_body(composition, call, &deployment)?;
    // completion() hands this branch the caller's headers already merged with its extra headers
    let headers = resolved_headers(
        composition,
        call.headers.as_ref(),
        call.extra_headers.as_ref(),
    );
    let logged_headers = logged_chat_headers(composition, &credentials, headers.as_ref());
    let http = chat_http(composition, &deployment, headers.as_ref(), body)?;
    let prepared = PreparedChat {
        http,
        retry: TransformRetry::DISABLED,
        // the provider's own model names the reply, exactly as the OpenAI transform leaves it
        client_model: None,
    };
    let prepared_request = if call.request.stream {
        PreparedRequest::Stream(Box::new(prepared))
    } else {
        PreparedRequest::Chat(Box::new(prepared))
    };
    Ok(ChatPlan {
        prepared: prepared_request,
        api_base: deployment.api_base,
        logged_headers,
    })
}

// the experimental handler never receives the organization, so that branch sends no organization header
fn chat_deployment(
    composition: &Composition,
    call: &ChatCall,
    credentials: &Resolved,
) -> Result<Deployment, OpenAiProviderError> {
    let organization = if composition.provider.experimental_handler {
        None
    } else {
        credentials.organization.clone()
    };
    let mut deployment = build_deployment(&call.model, call.timeout, credentials, organization)?;
    deployment.openai_system_messages_first = call.openai_system_messages_first;
    Ok(deployment)
}

// extra_headers travel as HTTP headers; the normal branch hands them to the SDK through optional_params
fn chat_body(
    composition: &Composition,
    call: &ChatCall,
    deployment: &Deployment,
) -> Result<Vec<u8>, OpenAiProviderError> {
    let mut body = chat_fields(&call.request, &call.model, &composition.catalog, deployment)?;
    instructions_first(&mut body, deployment)?;
    body.shift_remove("extra_headers");
    if call.request.stream && !composition.provider.experimental_handler {
        apply_stream_options(&mut body, &deployment.api_base);
    }
    if composition.provider.enable_preview_features
        && let Some(metadata) = call.metadata.as_ref().and_then(requester_metadata)
    {
        body.insert(String::from("metadata"), metadata);
    }
    merge_defaults(&mut body, &composition.chat_defaults)?;
    Ok(encode(body)?)
}

// main.py logs the map completion() resolved; the experimental branch logs the map validate_environment wrote instead.
fn logged_chat_headers(
    composition: &Composition,
    credentials: &Resolved,
    headers: Option<&Headers>,
) -> Option<Headers> {
    if composition.provider.experimental_handler {
        return experiment_logged_headers(headers, credentials.api_key.as_ref());
    }
    headers.cloned()
}

fn chat_http(
    composition: &Composition,
    deployment: &Deployment,
    headers: Option<&Headers>,
    body: Vec<u8>,
) -> Result<PreparedHttp, OpenAiProviderError> {
    Ok(PreparedHttp {
        method: Method::POST,
        url: deployment.endpoint.clone(),
        headers: chat_headers(
            deployment,
            headers,
            composition.provider.experimental_handler,
        )?,
        body,
        deadline: deployment.timeout,
        body_limit: None,
    })
}

// B504's validate_environment writes the key and the content type into the map it was handed, which main.py then logs.
fn experiment_logged_headers(
    headers: Option<&Headers>,
    api_key: Option<&SecretString>,
) -> Option<Headers> {
    // a call without caller headers passed None, and validate_environment mutated its own fresh map instead
    let mut logged = headers.cloned()?;
    if let Some(key) = api_key {
        logged.insert(
            String::from("Authorization"),
            format!("Bearer {}", key.expose_secret()),
        );
    }
    if !logged
        .keys()
        .any(|name| name.as_str() == "content-type" || name.as_str() == "Content-Type")
    {
        logged.insert(
            String::from("Content-Type"),
            String::from("application/json"),
        );
    }
    Some(logged)
}

pub fn embedding_plan(
    composition: &Composition,
    call: &EmbeddingCall,
) -> Result<PreparedRequest, OpenAiProviderError> {
    let credentials = resolve(composition, &call.credentials);
    // B006 builds its client without an organization, so the embedding branch sends no organization header
    let deployment = build_deployment(&call.model, call.timeout, &credentials, None)?;
    let body = EmbeddingBody {
        model: &call.model,
        request: &call.request,
        explicit_format: call.encoding_format.as_deref(),
        configured_format: composition.provider.embedding_format.as_deref(),
        headers: call.headers.as_ref(),
        // the reply's own model and object are returned, as convert_to_model_response_object copies them
        client_model: None,
    };
    Ok(embedding_prepared(&deployment, body)?)
}

// What main.py's OpenAI embedding branch hands the SDK: the body fields, the three format sources and the merged headers.
pub(crate) struct EmbeddingBody<'call> {
    pub(crate) model: &'call str,
    pub(crate) request: &'call EmbeddingRequest,
    pub(crate) explicit_format: Option<&'call str>,
    pub(crate) configured_format: Option<&'call str>,
    pub(crate) headers: Option<&'call Headers>,
    pub(crate) client_model: Option<String>,
}

// The header maps travel as HTTP headers and never in the body; default_headers is a client option main.py keeps out too.
pub(crate) fn embedding_prepared(
    deployment: &Deployment,
    body: EmbeddingBody<'_>,
) -> Result<PreparedRequest, OperationError> {
    let mut fields = request_fields(body.request, "embeddings")?;
    fields.insert(
        String::from("model"),
        JsonValue::Text(body.model.to_owned()),
    );
    for name in NEVER_SENT {
        fields.shift_remove(name);
    }
    // the explicit argument wins, then the body's value, then the configured default; a none sentinel drops the field
    let requested = present_text(body.explicit_format)
        .map(str::to_owned)
        .or_else(|| {
            body.request
                .encoding_format
                .map(encoding_text)
                .map(str::to_owned)
        })
        .or_else(|| body.configured_format.map(str::to_owned))
        .filter(|format| format.trim().to_lowercase() != NONE_FORMAT);
    match requested {
        Some(format) => {
            fields.insert(String::from("encoding_format"), JsonValue::Text(format));
        }
        None => {
            fields.shift_remove("encoding_format");
        }
    }
    let http = PreparedHttp {
        method: Method::POST,
        url: deployment.endpoint_for("embeddings"),
        headers: embedding_headers(deployment, body.headers)?,
        body: encode(fields)?,
        deadline: deployment.timeout,
        body_limit: Some(EMBEDDING_BODY_LIMIT),
    };
    Ok(PreparedRequest::Embedding(Box::new(PreparedChat {
        http,
        retry: TransformRetry::DISABLED,
        client_model: body.client_model,
    })))
}

const fn encoding_text(format: EncodingFormat) -> &'static str {
    match format {
        EncodingFormat::Float => "float",
        EncodingFormat::Base64 => "base64",
    }
}

// The chat branch merges every configured default that the call and its provider filter left absent.
fn merge_defaults(
    body: &mut IndexMap<String, JsonValue>,
    defaults: &OpenAiSettings,
) -> Result<(), OpenAiProviderError> {
    let serialized = serde_json::to_value(defaults)
        .map_err(|source| OpenAiProviderError::Operation(OperationError::Encode { source }))?;
    let fields: Object = serde_json::from_value(serialized)
        .map_err(|source| OpenAiProviderError::Operation(OperationError::Encode { source }))?;
    for (name, value) in fields {
        if body.contains_key(&name) {
            continue;
        }
        let converted: JsonValue = serde_json::from_value(value)
            .map_err(|source| OpenAiProviderError::Operation(OperationError::Encode { source }))?;
        body.insert(name, converted);
    }
    Ok(())
}

fn build_deployment(
    model: &str,
    timeout: Option<f64>,
    credentials: &Resolved,
    organization: Option<String>,
) -> Result<Deployment, OpenAiProviderError> {
    let mut params = IndexMap::new();
    params.insert(String::from("model"), JsonValue::Text(model.to_owned()));
    params.insert(
        String::from("api_base"),
        JsonValue::Text(credentials.api_base.clone()),
    );
    if let Some(key) = &credentials.api_key {
        params.insert(
            String::from("api_key"),
            JsonValue::Text(key.expose_secret().to_owned()),
        );
    }
    if let Some(name) = organization {
        params.insert(String::from("organization"), JsonValue::Text(name));
    }
    if let Some(seconds) = timeout {
        let number = Number::from_f64(seconds).ok_or(OpenAiProviderError::FieldType {
            field: "timeout",
            expected: "a number of seconds",
        })?;
        params.insert(String::from("timeout"), JsonValue::Number(number));
    }
    Ok(Deployment::from_params(params)?)
}
