use std::iter::once;

use betterlite_logging::logging_metadata::params::{LitellmParams, MetadataMap};
use betterlite_logging::logging_metadata::tags::{
    ProxyHeaders, TagError, TagSettings, get_request_tags,
};
use betterlite_models::decisions::Json;
use secrecy::ExposeSecret as _;

use super::records::{ParentRequest, ProxyServerRequest, SelectionSettings};

// LiteLLM reads litellm_params.metadata when litellm_params is present and the top-level kwargs otherwise
pub(super) fn metadata_view(
    request: &ParentRequest,
) -> (&Option<MetadataMap>, &Option<MetadataMap>) {
    request
        .litellm_params
        .as_ref()
        .map_or((&request.metadata, &request.litellm_metadata), |params| {
            (&params.metadata, &params.litellm_metadata)
        })
}

// the tag helpers clone these maps, so the caller caps their encoded size before calling here
fn params_view(request: &ParentRequest) -> LitellmParams {
    let (metadata, litellm_metadata) = metadata_view(request);
    LitellmParams {
        metadata: metadata.clone(),
        litellm_metadata: litellm_metadata.clone(),
        litellm_session_id: None,
        litellm_trace_id: None,
        prompt_id: None,
        prompt_variables: None,
        langfuse_masking_function: None,
    }
}

// litellm_params.proxy_server_request wins over the top-level one, as LiteLLM's `or` chain does
pub(super) fn proxy_view(request: &ParentRequest) -> Option<&ProxyServerRequest> {
    request
        .litellm_params
        .as_ref()
        .and_then(|params| params.proxy_server_request.as_ref())
        .or(request.proxy_server_request.as_ref())
}

pub fn parent_request_tags(
    request: Option<&ParentRequest>,
    settings: &SelectionSettings,
) -> Result<Vec<Json>, TagError> {
    let Some(request) = request else {
        return Ok(Vec::new());
    };
    let params = params_view(request);
    let given = proxy_view(request).and_then(|proxy| proxy.headers.as_ref());
    let mut headers = ProxyHeaders::new();
    if let Some(given) = given {
        let names =
            once("user-agent").chain(settings.extra_spend_tag_headers.iter().map(String::as_str));
        for name in names {
            if let Some(value) = given.get(name) {
                headers.insert(name.to_owned(), value.expose_secret().to_owned());
            }
        }
    }
    let tag_settings = TagSettings {
        disable_user_agent_tags: settings.disable_user_agent_tags,
        extra_spend_tag_headers: &settings.extra_spend_tag_headers,
    };
    get_request_tags(&params, Some(&headers), &tag_settings)
}
