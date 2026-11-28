use form_urlencoded::parse;

// google_login's query parameters; existing_key stays decoded for parity but the redirect URL never carries it
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SsoLoginQuery {
    pub source: Option<String>,
    pub key: Option<String>,
    pub existing_key: Option<String>,
    pub return_to: Option<String>,
    pub user_code: Option<String>,
}

// Starlette decodes the raw query as latin-1 before parse_qsl keeps blanks, and QueryParams.get reads the last value
#[must_use]
pub fn decode_sso_login_query(query: &[u8]) -> SsoLoginQuery {
    let latin1: String = query.iter().map(|byte| char::from(*byte)).collect();
    let pairs: Vec<(String, String)> = parse(latin1.as_bytes()).into_owned().collect();
    SsoLoginQuery {
        source: last_value(&pairs, "source"),
        key: last_value(&pairs, "key"),
        existing_key: last_value(&pairs, "existing_key"),
        return_to: last_value(&pairs, "return_to"),
        user_code: last_value(&pairs, "user_code"),
    }
}

// a key repeated in the query keeps the value it carries last
fn last_value(pairs: &[(String, String)], name: &str) -> Option<String> {
    pairs
        .iter()
        .rev()
        .find(|(key, _value)| key == name)
        .map(|(_key, value)| value.clone())
}
