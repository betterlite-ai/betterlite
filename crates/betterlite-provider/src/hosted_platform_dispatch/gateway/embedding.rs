use std::io::Error as IoError;

use betterlite_models::controls::call_params::normalize_drop_params;
use betterlite_models::decisions::Json as DecisionsJson;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::params::ParameterError;
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_openai::fireworks_ai_embedding;
use betterlite_openai::nvidia_nim_embedding;
use betterlite_openai::openai_base_config::Object as OpenAiObject;
use betterlite_prompts::arguments::json::{Json, Object};
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Method};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Error as JsonError;
use url::Url;

use crate::hosted_platform_dispatch::call::EmbeddingCall;
use crate::hosted_platform_dispatch::context::{DispatchSettings, first_nonempty, first_secret};
use crate::hosted_platform_dispatch::embedding as hosted_embedding;
use crate::hosted_platform_dispatch::perplexity;
use crate::operation::{EmbeddingOperation, OperationError, OperationResult};
use crate::prepared::body::{self, authorization_value};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest, Upstream};
use crate::regional_host_dispatch::compatible_gateway::flatten_extra;
use crate::transform_retry::TransformRetry;

use self::embedding_params::{
    extra_fields, merge_provider_fields, resolve_format, standard_params,
};
use super::chat_call;
use super::{
    HostedAnswer, HostedPlatform, HostedPlatformPrepared, HostedSettings, runtime_for, unavailable,
};

mod embedding_params;

// the three embedding hosts the OpenAI client serves; a fourth, Perplexity, keeps its own prepared request
#[derive(Clone, Copy)]
enum Family {
    Fireworks,
    Together,
    Nvidia,
}

// main.py's embedding arms: Perplexity prepares itself, Groq and Cloudflare have no arm, the rest are OpenAI calls.
pub(super) fn prepare(
    platform: HostedPlatform,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    match platform {
        HostedPlatform::Perplexity => {
            perplexity::adapter::prepared_embedding(operation, deployment)
        }
        HostedPlatform::Groq | HostedPlatform::Cloudflare => {
            Err(OperationError::UnsupportedOperation {
                provider: platform.endpoint().slug.to_owned(),
                operation: String::from("embedding"),
            })
        }
        HostedPlatform::FireworksAi => hosted(platform, Family::Fireworks, operation, deployment),
        HostedPlatform::TogetherAi => hosted(platform, Family::Together, operation, deployment),
        HostedPlatform::NvidiaNim => hosted(platform, Family::Nvidia, operation, deployment),
    }
}

fn hosted(
    platform: HostedPlatform,
    family: Family,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let runtime = runtime_for(platform, deployment)?;
    let settings = DispatchSettings::from(&runtime.hosted.keys);
    let call = resolve(family, platform, operation, deployment, settings)?;
    let requested: Object = body::convert(&operation.request)?;
    let optional = optional_params(family, &requested, &call, deployment, &runtime.hosted)?;
    let key = call.api_key.as_ref().ok_or(OperationError::MissingApiKey)?;
    let url = embeddings_url(call.api_base.as_deref().unwrap_or_default())?;
    let headers = headers(key)?;
    let input: Json = body::convert(&operation.request.input)?;
    let mut body = Object::new();
    body.insert(String::from("model"), Json::Text(call.model.clone()));
    body.insert(String::from("input"), input);
    body.extend(optional);
    let encoded = serde_json::to_vec(&body).map_err(|source| OperationError::Encode { source })?;
    let chat = PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url,
            headers,
            body: encoded,
            deadline: deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: operation.request.model.clone(),
    };
    let experimental_handler = runtime.hosted.experimental_handler;
    Ok(PreparedRequest::HostedPlatform(Box::new(
        HostedPlatformPrepared {
            chat,
            platform,
            model: call.model,
            stream: false,
            answer: HostedAnswer::Embedding,
            experimental_handler,
        },
    )))
}

// the arm's base and key: the deployment's, then litellm's, with the OpenAI credentials never reaching these hosts
fn resolve(
    family: Family,
    platform: HostedPlatform,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
    settings: DispatchSettings<'_>,
) -> Result<EmbeddingCall, OperationError> {
    let api_base = first_nonempty([Some(deployment.api_base.as_str()), settings.api_base])
        .unwrap_or_else(|| String::from(platform.endpoint().base.unwrap_or_default()));
    let call = EmbeddingCall {
        model: deployment.model.clone(),
        input: operation.request.input.clone(),
        optional_params: Object::new(),
        litellm_params: Object::new(),
        api_key: first_secret([deployment.api_key.as_ref(), settings.api_key]),
        api_base: Some(api_base),
        headers: None,
        timeout: deployment.timeout,
        aembedding: false,
    };
    match family {
        Family::Fireworks => {
            // main.py's fireworks_ai arm: the passed key, litellm.api_key and FIREWORKS_AI_API_KEY
            match hosted_embedding::dispatch(ProviderId::FireworksAi, &call, settings) {
                Some(Ok(resolved)) => Ok(resolved),
                Some(Err(error)) => Err(chat_call::dispatch_error(error)),
                None => Err(unavailable(platform)),
            }
        }
        Family::Together | Family::Nvidia => Ok(call),
    }
}

fn optional_params(
    family: Family,
    requested: &Object,
    call: &EmbeddingCall,
    deployment: &Deployment,
    hosted: &HostedSettings,
) -> Result<Object, OperationError> {
    match family {
        Family::Fireworks => fireworks_params(requested, call, deployment),
        Family::Together => together_params(requested, hosted),
        Family::Nvidia => nvidia_params(requested, hosted),
    }
}

// FireworksAIEmbeddingConfig: dimensions only for the nomic family, and any other set parameter is refused.
fn fireworks_params(
    requested: &Object,
    call: &EmbeddingCall,
    deployment: &Deployment,
) -> Result<Object, OperationError> {
    let non_default = standard_params(requested);
    let supported = fireworks_ai_embedding::supported_openai_params(&call.model);
    if !drops(deployment) {
        let names: Vec<String> = non_default
            .keys()
            .filter(|name| !supported.contains(&name.as_str()))
            .cloned()
            .collect();
        if !names.is_empty() {
            return Err(OperationError::Parameters {
                source: ParameterError::Unsupported {
                    model: call.model.clone(),
                    names,
                },
            });
        }
    }
    let fields: IndexMap<String, DecisionsJson> = body::convert(non_default)?;
    let mapped = fireworks_ai_embedding::map_openai_params(&fields, IndexMap::new(), &call.model);
    let mut optional: Object = body::convert(mapped)?;
    merge_provider_fields(&mut optional, extra_fields(requested)?)?;
    flatten_extra(&mut optional)?;
    Ok(optional)
}

// get_optional_params_embeddings' OpenAI branch: the standard names pass, and the other request fields go in extra_body.
fn together_params(requested: &Object, hosted: &HostedSettings) -> Result<Object, OperationError> {
    let mut optional = standard_params(requested);
    merge_provider_fields(&mut optional, extra_fields(requested)?)?;
    resolve_format(&mut optional, hosted.embedding_format.as_deref());
    flatten_extra(&mut optional)?;
    Ok(optional)
}

// NvidiaNimEmbeddingConfig.map_openai_params: input_type and truncate travel in extra_body, which the client flattens.
fn nvidia_params(requested: &Object, hosted: &HostedSettings) -> Result<Object, OperationError> {
    let non_default: OpenAiObject = body::convert(standard_params(requested))?;
    let extras: OpenAiObject = body::convert(extra_fields(requested)?)?;
    let mapped = nvidia_nim_embedding::map_params(&non_default, OpenAiObject::new(), Some(&extras))
        .map_err(|error| OperationError::Parameters {
            source: ParameterError::NotAnObject {
                name: error.to_string(),
            },
        })?;
    let mut optional: Object = body::convert(mapped)?;
    resolve_format(&mut optional, hosted.embedding_format.as_deref());
    flatten_extra(&mut optional)?;
    Ok(optional)
}

fn drops(deployment: &Deployment) -> bool {
    deployment.global_drop_params
        || normalize_drop_params(deployment.drop_params.as_ref()).unwrap_or(false)
}

// OpenAIGPTConfig.complete_url: the SDK joins the base and the resource path.
fn embeddings_url(base: &str) -> Result<Url, OperationError> {
    let trimmed = base.trim_end_matches('/');
    Url::parse(&format!("{trimmed}/embeddings")).map_err(|source| OperationError::Encode {
        source: JsonError::io(IoError::other(format!(
            "the embeddings url {base} cannot be read: {source}"
        ))),
    })
}

fn headers(key: &SecretString) -> Result<HeaderMap, OperationError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        authorization_value(&format!("Bearer {}", key.expose_secret()))?,
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Ok(headers)
}

// convert_to_model_response_object: the reply's embeddings, named for the model the client asked for.
pub(super) fn decode(
    sent: &HostedPlatformPrepared,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    let Upstream::Buffered(response) = upstream else {
        return Err(super::params::provider_error(
            500,
            format!(
                "the {} embedding answer is not a body",
                sent.platform.endpoint().slug
            ),
        ));
    };
    let mut decoded: EmbeddingResponse = body::parse(response, "embedding")?;
    if let Some(model) = &sent.chat.client_model {
        model.clone_into(&mut decoded.model);
    }
    Ok(OperationResult::Embedding(Box::new(decoded)))
}
