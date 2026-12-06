use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::header::HOST;
use axum::http::header::InvalidHeaderValue;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use percent_encoding::percent_decode_str;
use thiserror::Error;
use url::ParseError;
use url::Url;

use super::UrlGuardError;
use super::UrlGuardPort;

const NONE_TEXT: &str = "None";
const HTTP_SCHEME: &str = "http://";
const HTTPS_SCHEME: &str = "https://";

// the flags _build_langfuse_proxy_target reads, grouped so build_target takes one bool-free argument
#[derive(Debug, Clone, Copy)]
pub struct TargetPolicy {
    pub dynamic_host_supplied: bool,
    pub user_url_validation: bool,
}

#[derive(Debug)]
pub struct Target {
    pub url: String,
    pub headers: HeaderMap,
}

#[derive(Debug, Error)]
pub enum TargetError {
    #[error("Invalid Langfuse endpoint path")]
    InvalidPath,
    #[error("Invalid Langfuse host: {source}")]
    Parse {
        #[source]
        source: ParseError,
    },
    #[error("Invalid Langfuse host: {source}")]
    Rejected {
        #[source]
        source: UrlGuardError,
    },
    #[error("Invalid Langfuse host")]
    InvalidHost,
    #[error("Langfuse host must not include credentials")]
    Credentials,
    #[error("the Langfuse Host header is not valid")]
    HostHeader(#[source] InvalidHeaderValue),
    #[error("the Langfuse authorization header is not valid")]
    AuthorizationHeader(#[source] InvalidHeaderValue),
}

// _build_langfuse_proxy_target: the checked path over the checked host, SSRF-checked only for a dynamic host
pub fn build_target(
    endpoint: &str,
    base: &str,
    policy: TargetPolicy,
    guard: &dyn UrlGuardPort,
) -> Result<Target, TargetError> {
    let path = validate_path(endpoint)?;
    let mut url = normalize_base(base)?;
    // a '%' left after decoding is not a valid escape; write it as %25 so the target stays a valid URL
    url.set_path(&path.replace('%', "%25"));
    let mut headers = HeaderMap::new();
    let target = if policy.dynamic_host_supplied && policy.user_url_validation {
        let (target, host_header) = guard
            .validate_url(url.as_str())
            .map_err(|source| TargetError::Rejected { source })?;
        let host = HeaderValue::from_str(&host_header).map_err(TargetError::HostHeader)?;
        headers.insert(HOST, host);
        target
    } else {
        url.as_str().to_owned()
    };
    Ok(Target {
        url: target,
        headers,
    })
}

// the Basic header Langfuse checks; a missing key is written as the text None, as LiteLLM's f-string does
pub fn authorization_header(
    public_key: Option<&str>,
    secret_key: Option<&str>,
) -> Result<HeaderValue, TargetError> {
    let public = public_key.unwrap_or(NONE_TEXT);
    let secret = secret_key.unwrap_or(NONE_TEXT);
    let encoded = STANDARD.encode(format!("{public}:{secret}").as_bytes());
    HeaderValue::from_str(&format!("Basic {encoded}")).map_err(TargetError::AuthorizationHeader)
}

// _validate_langfuse_proxy_path
pub fn validate_path(endpoint: &str) -> Result<String, TargetError> {
    let decoded = decode_to_convergence(endpoint);
    if decoded.chars().any(|character| character < ' ') {
        return Err(TargetError::InvalidPath);
    }
    if decoded.contains('\\') || decoded.starts_with("//") {
        return Err(TargetError::InvalidPath);
    }
    let stripped = decoded.trim_start_matches('/');
    let path = format!("/{stripped}");
    if path
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err(TargetError::InvalidPath);
    }
    Ok(path)
}

// urllib.parse.unquote repeats until the text stops changing, and invalid UTF-8 becomes U+FFFD
fn decode_to_convergence(value: &str) -> String {
    let mut current = value.to_owned();
    loop {
        let decoded = percent_decode_str(&current)
            .decode_utf8_lossy()
            .into_owned();
        if decoded.eq(&current) {
            return decoded;
        }
        current = decoded;
    }
}

// _normalize_langfuse_base_url: a bare host gets http:// before the url crate reads it
pub fn normalize_base(base: &str) -> Result<Url, TargetError> {
    let candidate = if base.starts_with(HTTP_SCHEME) || base.starts_with(HTTPS_SCHEME) {
        base.to_owned()
    } else {
        format!("http://{base}")
    };
    let parsed = Url::parse(&candidate).map_err(|source| TargetError::Parse { source })?;
    accept_base(parsed)
}

fn accept_base(parsed: Url) -> Result<Url, TargetError> {
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(TargetError::InvalidHost);
    }
    if !parsed.has_host() {
        return Err(TargetError::InvalidHost);
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(TargetError::Credentials);
    }
    Ok(parsed)
}

mod tests;
