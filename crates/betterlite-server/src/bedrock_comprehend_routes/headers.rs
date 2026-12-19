use axum::http::header::{InvalidHeaderName, InvalidHeaderValue};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

// a header the signer produced that HTTP cannot carry, so no request can be built from it
#[derive(Debug, thiserror::Error)]
pub(super) enum HeaderError {
    #[error("the signed header name {name} is not a valid HTTP header name")]
    Name {
        name: String,
        #[source]
        source: InvalidHeaderName,
    },
    #[error("the value of the signed header {name} is not a valid HTTP header value")]
    Value {
        name: String,
        #[source]
        source: InvalidHeaderValue,
    },
}

// the signer's headers as secrets, the shape B3603's filter takes
#[must_use]
pub(super) fn secret_headers(headers: &[(String, String)]) -> IndexMap<String, SecretString> {
    headers
        .iter()
        .map(|(name, value)| (name.clone(), SecretString::from(value.clone())))
        .collect()
}

pub(super) fn header_map(
    headers: &IndexMap<String, SecretString>,
) -> Result<HeaderMap, HeaderError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header_name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|source| HeaderError::Name {
                name: name.clone(),
                source,
            })?;
        let header_value =
            HeaderValue::from_str(value.expose_secret()).map_err(|source| HeaderError::Value {
                name: name.clone(),
                source,
            })?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}
