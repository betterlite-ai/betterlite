use form_urlencoded::parse;
use indexmap::IndexMap;
use url::Url;

use crate::sso_pkce::PkceChallengeParams;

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

// parse_qs and urlencode(doseq=True): blanks drop, repeated values stay grouped, and an assigned key keeps its place
pub(crate) fn with_challenge(url: &Url, pkce: &PkceChallengeParams) -> Url {
    let mut groups = query_groups(url);
    let assigned = [
        ("code_challenge", pkce.code_challenge.clone()),
        (
            "code_challenge_method",
            pkce.code_challenge_method.to_owned(),
        ),
    ];
    for (name, value) in assigned {
        let group = groups.entry(name.to_owned()).or_default();
        *group = vec![value];
    }
    let mut pairs: Vec<(String, String)> = Vec::new();
    for (name, values) in groups {
        for value in values {
            pairs.push((name.clone(), value));
        }
    }
    let mut rewritten = url.clone();
    rewritten.query_pairs_mut().clear().extend_pairs(pairs);
    rewritten
}

// parse_qs keeps the first appearance order and drops a key whose values are all blank
fn query_groups(url: &Url) -> IndexMap<String, Vec<String>> {
    let mut groups: IndexMap<String, Vec<String>> = IndexMap::new();
    for (name, value) in url.query_pairs() {
        if value.is_empty() {
            continue;
        }
        groups
            .entry(name.into_owned())
            .or_default()
            .push(value.into_owned());
    }
    groups
}
