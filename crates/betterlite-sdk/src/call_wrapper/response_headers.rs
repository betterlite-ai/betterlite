use std::fmt;
use std::str::from_utf8;

use http::HeaderMap;
use indexmap::IndexMap;
use indexmap::map::Entry;

// litellm_response_headers on a mapped exception: the provider's headers in arrival order, a repeated name joined as httpx joins it
#[derive(Clone, PartialEq, Eq)]
pub struct ResponseHeaders(IndexMap<String, String>);

impl ResponseHeaders {
    // httpx.Headers.get: the name matches without regard to case
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(held, _)| held.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

impl From<&HeaderMap> for ResponseHeaders {
    fn from(headers: &HeaderMap) -> Self {
        headers
            .iter()
            .filter_map(|(name, value)| match from_utf8(value.as_bytes()) {
                Ok(text) => Some((name.as_str().to_owned(), text.to_owned())),
                Err(error) => {
                    tracing::warn!(header = %name, %error, "provider header value is not UTF-8");
                    None
                }
            })
            .collect()
    }
}

impl FromIterator<(String, String)> for ResponseHeaders {
    fn from_iter<Pairs>(iter: Pairs) -> Self
    where
        Pairs: IntoIterator<Item = (String, String)>,
    {
        let mut kept: IndexMap<String, String> = IndexMap::new();
        for (name, value) in iter {
            match kept.entry(name) {
                Entry::Occupied(mut held) => {
                    let joined = held.get_mut();
                    joined.push_str(", ");
                    joined.push_str(&value);
                }
                Entry::Vacant(slot) => {
                    slot.insert(value);
                }
            }
        }
        Self(kept)
    }
}

// the exception's litellm_response_headers, as the failure log reads them for the provider's request id
impl From<&ResponseHeaders> for IndexMap<String, String> {
    fn from(headers: &ResponseHeaders) -> Self {
        headers.0.clone()
    }
}

// never the derived Debug: a vendor Set-Cookie value must not escape through format!("{:?}")
impl fmt::Debug for ResponseHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ResponseHeaders")
            .field(&self.0.keys().collect::<Vec<_>>())
            .finish()
    }
}
