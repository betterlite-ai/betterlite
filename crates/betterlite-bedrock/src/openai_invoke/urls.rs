use betterlite_context::bedrock_model::runtime_arn::encode_runtime_modelid_arn;
use betterlite_context::bedrock_model::split_bedrock_region_path;
use serde_json::value::to_raw_value;
use thiserror::Error;

use super::Surface;
use crate::aws_endpoints::error::AwsEndpointError;
use crate::aws_endpoints::region::{LlmRegion, llm_region_name};
use crate::aws_endpoints::runtime::{
    BedrockEndpointType, RuntimeEndpoint, RuntimeEndpointInput, runtime_endpoint,
};
use crate::invoke_primitives::config::Params;
use crate::invoke_primitives::url::InvokeEnvironment;

#[derive(Debug, Error)]
pub enum UrlError {
    #[error(transparent)]
    Endpoint(#[from] AwsEndpointError),
    #[error("invalid field {field}")]
    Field {
        field: &'static str,
        #[source]
        source: serde_json::Error,
    },
}

pub struct UrlRequest<'call> {
    pub surface: Surface,
    pub model: &'call str,
    pub api_base: Option<&'call str>,
    pub optional_params: &'call Params,
    pub stream: bool,
    pub environment: InvokeEnvironment<'call>,
}

#[must_use]
pub fn model_id(model: &str) -> &str {
    let without_provider = model.strip_prefix("bedrock/").unwrap_or(model);
    without_provider
        .strip_prefix("openai/")
        .unwrap_or(without_provider)
}

pub fn region_from_path(options: &Params, model: &str) -> Result<Params, UrlError> {
    let mut copied = options.clone();
    let (region, _) = split_bedrock_region_path(model);
    if let Some(value) = region
        && read_string(options, "aws_region_name")?.is_none()
    {
        copied.insert(
            "aws_region_name".to_owned(),
            to_raw_value(&value).map_err(|source| UrlError::Field {
                field: "aws_region_name",
                source,
            })?,
        );
    }
    Ok(copied)
}

pub fn complete_url(request: UrlRequest<'_>) -> Result<String, UrlError> {
    if request.surface == Surface::Runtime
        && let Some(base) = request
            .api_base
            .filter(|base| base.contains("chat/completions"))
    {
        return Ok(base.trim_end_matches('/').to_owned());
    }
    let endpoint = resolve_endpoint(&request)?;
    match request.surface {
        Surface::Invoke => {
            let identifier = encode_runtime_modelid_arn(model_id(request.model));
            let action = if request.stream {
                "invoke-with-response-stream"
            } else {
                "invoke"
            };
            Ok(format!(
                "{}/model/{identifier}/{action}",
                endpoint.endpoint_url
            ))
        }
        Surface::Runtime => Ok(runtime_url(&endpoint.proxy_endpoint_url)),
    }
}

fn resolve_endpoint(request: &UrlRequest<'_>) -> Result<RuntimeEndpoint, UrlError> {
    let options = match request.surface {
        Surface::Invoke => request.optional_params.clone(),
        Surface::Runtime => region_from_path(request.optional_params, request.model)?,
    };
    let region = resolve_region(request, &options)?;
    let configured = match request.surface {
        Surface::Invoke => read_string(&options, "aws_bedrock_runtime_endpoint")?,
        Surface::Runtime => options
            .get("aws_bedrock_runtime_endpoint")
            .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok()),
    };
    Ok(runtime_endpoint(RuntimeEndpointInput {
        api_base: request.api_base,
        configured_endpoint: configured.as_deref(),
        environment_endpoint: request.environment.runtime_endpoint,
        region: &region,
        endpoint_type: BedrockEndpointType::Runtime,
    }))
}

fn runtime_url(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    if base.ends_with("/openai/v1/chat/completions") {
        base.to_owned()
    } else if base.ends_with("/openai/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/openai/v1/chat/completions")
    }
}

fn resolve_region(request: &UrlRequest<'_>, options: &Params) -> Result<String, UrlError> {
    let explicit = read_string(options, "aws_region_name")?;
    Ok(llm_region_name(LlmRegion {
        explicit: explicit.as_deref(),
        model: Some(request.model),
        model_id: None,
        environment_region_name: request.environment.region_name,
        environment_region: request.environment.region,
        session_region: request.environment.session_region,
    })?)
}

fn read_string(options: &Params, field: &'static str) -> Result<Option<String>, UrlError> {
    options.get(field).map_or(Ok(None), |raw| {
        serde_json::from_str(raw.get()).map_err(|source| UrlError::Field { field, source })
    })
}
