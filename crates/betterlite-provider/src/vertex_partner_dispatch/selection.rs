use std::collections::BTreeMap;

use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::endpoint_target::error::EndpointTargetError;
use betterlite_vertex::endpoint_target::partner::Partner;
use betterlite_vertex::endpoint_target::target::{PartnerRequest, get_complete_vertex_url};
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::model_policy::partners::should_use_openai_handler;
use betterlite_vertex::token_cache::probe::AccessToken;
use secrecy::{ExposeSecret as _, SecretString};

use crate::live_catalog::LoadedCatalog;

use super::{ANTHROPIC_VERSION, MODEL, STREAM, VERTEX_REQUEST, VERTEX_VERSION, VertexPartnerInput};

// optional_params.get("stream", False) or False, written back; docs/compatibility.md makes a wrong type a named error
pub(super) fn stream_flag(optional_params: &mut Object) -> Result<bool, VertexAiError> {
    let stream = match optional_params.get(STREAM) {
        None => false,
        Some(value) if value.is_null() => false,
        Some(value) => value.as_bool().ok_or_else(|| VertexAiError {
            status_code: 400,
            message: String::from("optional_params.stream must be a boolean"),
            headers: None,
        })?,
    };
    optional_params.insert(STREAM.to_owned(), serde_json::json!(stream));
    Ok(stream)
}

// LiteLLM's partner order: the OpenAI-shaped handler first, then Mistral/Codestral, Jamba and Claude
pub(super) fn select(model: &str) -> Result<Partner, VertexAiError> {
    if should_use_openai_handler(model) {
        return Ok(Partner::Llama);
    }
    if model.contains("mistral") || model.contains("codestral") {
        return Ok(Partner::MistralAi);
    }
    if model.contains("jamba") {
        return Ok(Partner::Ai21);
    }
    if model.contains("claude") {
        return Ok(Partner::Claude);
    }
    Err(VertexAiError {
        status_code: 500,
        message: format!("Unknown partner model: {model}"),
        headers: None,
    })
}

// The partner URL keeps the versioned model; only the handler's body model loses the @ suffix
pub(super) fn vertex_url(
    catalog: &LoadedCatalog,
    input: &VertexPartnerInput,
    access_token: &AccessToken,
    partner: Partner,
    stream: bool,
) -> Result<String, VertexAiError> {
    get_complete_vertex_url(
        &catalog.snapshot.catalog,
        &PartnerRequest {
            custom_api_base: input.api_base.as_deref(),
            location: input.vertex_location.as_deref(),
            vertex_project: input.vertex_project.as_deref(),
            project_id: access_token.project.as_str(),
            partner,
            stream,
            model: input.model.as_str(),
        },
    )
    .map_err(|error| url_failure(&error))
}

// Python's split("@")[0], applied only to the Mistral and Codestral publishers
pub(super) fn strip_version(model: &str) -> &str {
    if model.contains("mistral") || model.contains("codestral") {
        return model.split('@').next().unwrap_or(model);
    }
    model
}

// the deployment's extra_headers stay shared: the Claude call gets a fresh map with the bearer token in it
pub(super) fn bearer_headers(
    shared: &BTreeMap<String, String>,
    token: &SecretString,
) -> BTreeMap<String, String> {
    let mut headers = shared.clone();
    headers.insert(
        String::from("Authorization"),
        format!("Bearer {}", token.expose_secret()),
    );
    headers
}

// a URL failure carries no status of its own, so the partner boundary reports it as the source's Vertex 500
fn url_failure(source: &EndpointTargetError) -> VertexAiError {
    VertexAiError {
        status_code: 500,
        message: source.to_string(),
        headers: None,
    }
}

pub(super) fn write_flags(options: &mut Object, model: &str, partner: Partner, fim: bool) {
    if fim {
        options.insert(MODEL.to_owned(), serde_json::json!(model));
    }
    if partner == Partner::Claude {
        options.insert(
            ANTHROPIC_VERSION.to_owned(),
            serde_json::json!(VERTEX_VERSION),
        );
        options.insert(VERTEX_REQUEST.to_owned(), serde_json::json!(true));
    }
}
