use betterlite_http::passthrough::join_base_and_endpoint_path;
use betterlite_http::user_url::error::InvalidUrl;
use betterlite_http::user_url::httpx_url::HttpxUrl;
use percent_encoding::percent_decode_str;
use url::Url;

#[derive(Debug, thiserror::Error)]
pub enum TargetUrlError {
    #[error("the provider api base {base} is not a valid URL")]
    InvalidBase {
        base: String,
        #[source]
        source: url::ParseError,
    },
    #[error("the provider endpoint {endpoint} is not a valid URL")]
    InvalidEndpoint {
        endpoint: String,
        #[source]
        source: InvalidUrl,
    },
}

// httpx.URL(base).copy_with(path=join_base_and_endpoint_path(base, httpx.URL(endpoint).path))
pub fn provider_target_url(base: &str, endpoint: &str) -> Result<String, TargetUrlError> {
    let mut base_url = Url::parse(base).map_err(|source| TargetUrlError::InvalidBase {
        base: base.to_owned(),
        source,
    })?;
    let path = endpoint_path(endpoint)?;
    let joined = join_base_and_endpoint_path(base, &path);
    base_url.set_path(&joined);
    Ok(base_url.to_string())
}

// httpx.URL(endpoint).path: the percent-decoded path, an empty one read as "/", with a leading "/" added
fn endpoint_path(endpoint: &str) -> Result<String, TargetUrlError> {
    let url = HttpxUrl::parse(endpoint).map_err(|source| TargetUrlError::InvalidEndpoint {
        endpoint: endpoint.to_owned(),
        source,
    })?;
    let path = if url.path.is_empty() {
        "/"
    } else {
        url.path.as_str()
    };
    let decoded = percent_decode_str(path).decode_utf8_lossy();
    match decoded.strip_prefix('/') {
        Some(rest) => Ok(format!("/{rest}")),
        None => Ok(format!("/{decoded}")),
    }
}
