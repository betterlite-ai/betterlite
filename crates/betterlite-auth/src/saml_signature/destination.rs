use super::rejection::ResponseRejection;

// LiteLLM's script_name; python3-saml's get_self_url_no_query builds the receiving URL from it
pub const CALLBACK_PATH: &str = "/sso/saml/callback";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivingUrl {
    pub raw: String,
    pub normalized: String,
}

// the scheme and authority of the configured ACS URL, with the callback path LiteLLM serves it at
pub fn receiving_url(acs_url: &str) -> Result<ReceivingUrl, ResponseRejection> {
    let Some((scheme, rest)) = acs_url.split_once("://") else {
        return Err(ResponseRejection::InvalidAcsUrl);
    };
    if scheme.is_empty() {
        return Err(ResponseRejection::InvalidAcsUrl);
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err(ResponseRejection::InvalidAcsUrl);
    }
    let raw = format!("{scheme}://{authority}{CALLBACK_PATH}");
    let normalized = normalize_url(&raw);
    Ok(ReceivingUrl { raw, normalized })
}

// python3-saml's normalize_url: scheme and netloc lowercased, the rest left as given
#[must_use]
pub fn normalize_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let lowered_scheme = scheme.to_ascii_lowercase();
    let lowered_authority = authority.to_ascii_lowercase();
    format!("{lowered_scheme}://{lowered_authority}{tail}")
}

mod tests;
