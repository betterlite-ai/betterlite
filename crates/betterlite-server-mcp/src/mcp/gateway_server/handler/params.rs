use std::collections::BTreeMap;

use betterlite_core::api::mcp_client_resources::types::GetPromptRequestParams as PromptOperation;
use rmcp::model::{ErrorData, GetPromptRequestParams};
use url::Url;

use super::super::{convert, invalid_request_params};

// GetPromptRequestParams.arguments is dict[str, str] | None; anything else is a params validation error
pub(super) fn prompt_params(
    request: &GetPromptRequestParams,
) -> Result<PromptOperation, ErrorData> {
    let arguments: Option<BTreeMap<String, String>> =
        convert(&request.arguments).map_err(|_error| invalid_request_params())?;
    Ok(PromptOperation {
        name: request.name.clone(),
        arguments,
    })
}

// ReadResourceRequestParams.uri is a str in the SDK; B8199's operation takes a parsed Url
pub(super) fn resource_url(uri: &str) -> Result<Url, ErrorData> {
    Url::parse(uri)
        .map_err(|_error| ErrorData::invalid_params(format!("Invalid resource URI: {uri}"), None))
}
