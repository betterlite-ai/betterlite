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
    let mut tags = metadata_tags(params.metadata)
        .or_else(|| metadata_tags(params.litellm_metadata))
        .unwrap_or_default();
    let proxy = params.proxy.or(request.proxy_server_request.as_ref());
    let headers = proxy.and_then(|proxy| proxy.headers.as_ref());
    if !settings.disable_user_agent_tags {
        append_user_agent_tags(&mut tags, headers);
    }
    append_extra_header_tags(&mut tags, headers, &settings.extra_spend_tag_headers);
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

// an explicit tags list is used as given; only an absent or null one falls through
fn metadata_tags(metadata: Option<&TagsMetadata>) -> Option<Vec<String>> {
    metadata.and_then(|metadata| metadata.tags.clone())
}

fn append_user_agent_tags(tags: &mut Vec<String>, headers: Option<&BTreeMap<String, String>>) {
    let Some(user_agent) = headers.and_then(|headers| headers.get("user-agent")) else {
        return;
    };
    if let Some((product, _rest)) = user_agent.split_once('/') {
        tags.push(format!("User-Agent: {product}"));
    }
    tags.push(format!("User-Agent: {user_agent}"));
}

fn append_extra_header_tags(
    tags: &mut Vec<String>,
    headers: Option<&BTreeMap<String, String>>,
    configured: &[String],
) {
    let Some(headers) = headers else {
        return;
    };
    for header_name in configured {
        if let Some(value) = headers.get(header_name) {
            tags.push(format!("{header_name}: {value}"));
        }
    }
}
