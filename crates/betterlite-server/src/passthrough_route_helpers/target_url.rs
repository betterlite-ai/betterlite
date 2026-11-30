use betterlite_http::passthrough::join_base_and_endpoint_path;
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
}

// httpx.URL(base).copy_with(path=join_base_and_endpoint_path(base, httpx.URL(endpoint).path))
pub fn provider_target_url(base: &str, endpoint: &str) -> Result<String, TargetUrlError> {
    let mut base_url = Url::parse(base).map_err(|source| TargetUrlError::InvalidBase {
        base: base.to_owned(),
        source,
    })?;
    let path = endpoint_path(endpoint);
    let joined = join_base_and_endpoint_path(base, &path);
    base_url.set_path(&joined);
    Ok(base_url.to_string())
}

// httpx.URL(endpoint).path: the query and fragment are dropped, the bytes decoded, and a leading "/" added
fn endpoint_path(endpoint: &str) -> String {
    let target = endpoint_target(endpoint);
    let path = target.split(['?', '#']).next().unwrap_or_default();
    let decoded = percent_decode_str(path).decode_utf8_lossy();
    match decoded.strip_prefix('/') {
        Some(rest) => format!("/{rest}"),
        None if decoded.is_empty() => "/".to_owned(),
        None => format!("/{decoded}"),
    }
}

// an absolute URL contributes its path alone; a relative endpoint is a path already
fn endpoint_target(endpoint: &str) -> &str {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return endpoint;
    };
    if !valid_scheme(scheme) {
        return endpoint;
    }
    match rest.find(['/', '?', '#']) {
        Some(index) => rest.split_at(index).1,
        None => "",
    }
}

fn valid_scheme(scheme: &str) -> bool {
    let mut characters = scheme.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() => characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
        }),
        Some(_) | None => false,
    }
}
