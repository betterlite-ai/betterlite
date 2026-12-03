use std::collections::BTreeMap;

use super::records::{ParentRequest, ProxyServerRequest, SelectionSettings, TagsMetadata};

struct ParamsView<'request> {
    metadata: Option<&'request TagsMetadata>,
    litellm_metadata: Option<&'request TagsMetadata>,
    proxy: Option<&'request ProxyServerRequest>,
}

#[must_use]
pub fn parent_request_tags(
    request: Option<&ParentRequest>,
    settings: &SelectionSettings,
) -> Vec<String> {
    let Some(request) = request else {
        return Vec::new();
    };
    let params = params_view(request);
    let mut tags = params
        .metadata
        .and_then(|metadata| metadata.tags.clone())
        .or_else(|| {
            params
                .litellm_metadata
                .and_then(|metadata| metadata.tags.clone())
        })
        .unwrap_or_default();
    let proxy = params.proxy.or(request.proxy_server_request.as_ref());
    let headers = proxy.and_then(|proxy| proxy.headers.as_ref());
    append_header_tags(&mut tags, headers, settings);
    tags
}

fn params_view(request: &ParentRequest) -> ParamsView<'_> {
    match &request.litellm_params {
        Some(params) => ParamsView {
            metadata: params.metadata.as_ref(),
            litellm_metadata: params.litellm_metadata.as_ref(),
            proxy: params.proxy_server_request.as_ref(),
        },
        None => ParamsView {
            metadata: request.metadata.as_ref(),
            litellm_metadata: request.litellm_metadata.as_ref(),
            proxy: request.proxy_server_request.as_ref(),
        },
    }
}

// the user-agent product tags come before the configured extra header tags
fn append_header_tags(
    tags: &mut Vec<String>,
    headers: Option<&BTreeMap<String, String>>,
    settings: &SelectionSettings,
) {
    let Some(headers) = headers else {
        return;
    };
    let user_agent = if settings.disable_user_agent_tags {
        None
    } else {
        headers.get("user-agent")
    };
    if let Some(user_agent) = user_agent {
        if let Some((product, _rest)) = user_agent.split_once('/') {
            tags.push(format!("User-Agent: {product}"));
        }
        tags.push(format!("User-Agent: {user_agent}"));
    }
    for header_name in &settings.extra_spend_tag_headers {
        if let Some(value) = headers.get(header_name) {
            tags.push(format!("{header_name}: {value}"));
        }
    }
}
