use betterlite_core::api::vertex_location::validate_vertex_location;
use betterlite_models::api_base_lookup::{ApiBaseError, ApiBaseHooks, LoginFreeProvider};

use super::error::VertexUrlError;

// The get_api_base hooks the gateway shares: no login-free base, and vertex claude urls from get_vertex_base_url
pub struct VertexApiBaseHooks;

impl ApiBaseHooks for VertexApiBaseHooks {
    // litellm reads the login-free base from the provider's auth file, which is not a runtime input
    fn login_free_api_base(&self, _provider: LoginFreeProvider) -> Option<String> {
        None
    }

    fn vertex_claude_url(
        &self,
        location: &str,
        project: &str,
        model: &str,
        stream: bool,
    ) -> Result<String, ApiBaseError> {
        let base = get_vertex_base_url(Some(location)).map_err(|error| {
            ApiBaseError::InvalidVertexLocation {
                message: error.to_string(),
            }
        })?;
        let action = if stream {
            "streamRawPredict"
        } else {
            "rawPredict"
        };
        Ok(format!(
            "{base}/v1/projects/{project}/locations/{location}/publishers/anthropic/models/{model}:{action}"
        ))
    }
}

pub fn get_vertex_base_url(location: Option<&str>) -> Result<String, VertexUrlError> {
    // the host is chosen only after the location passes the injection check
    Ok(host_for(validate_vertex_location(location)?))
}

#[must_use]
pub(crate) fn host_for(location: &str) -> String {
    match location {
        "global" => "https://aiplatform.googleapis.com".to_owned(),
        geography if geography.contains('-') => {
            format!("https://{geography}-aiplatform.googleapis.com")
        }
        geography => format!("https://aiplatform.{geography}.rep.googleapis.com"),
    }
}
