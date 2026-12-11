use http::header::{HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};

use super::StudioBindingError;

// The one header the Studio leaves fill with the API key; the transport must not print it.
const CREDENTIAL_HEADERS: [&str; 1] = ["x-goog-api-key"];

// The transport's map over a leaf's headers; a credential header is marked sensitive so no client or log writes it out.
#[must_use]
pub fn header_map<'header, Entries>(headers: Entries) -> Result<HeaderMap, StudioBindingError>
where
    Entries: IntoIterator<Item = (&'header String, &'header SecretString)>,
{
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|source| {
            StudioBindingError::Request {
                source: Box::new(http::Error::from(source)),
            }
        })?;
        let mut header_value = HeaderValue::from_str(value.expose_secret()).map_err(|source| {
            StudioBindingError::Request {
                source: Box::new(http::Error::from(source)),
            }
        })?;
        if CREDENTIAL_HEADERS
            .iter()
            .any(|credential| name.eq_ignore_ascii_case(credential))
        {
            header_value.set_sensitive(true);
        }
        map.insert(header_name, header_value);
    }
    Ok(map)
}
