use form_urlencoded::parse as parse_form;

// FastAPI's request.query_params.getlist: every value of a repeated parameter, in request order
pub(crate) fn all_values(raw_query: Option<&str>, name: &str) -> Vec<String> {
    let Some(raw) = raw_query else {
        return Vec::new();
    };
    parse_form(raw.as_bytes())
        .filter(|(key, _value)| key == name)
        .map(|(_key, value)| value.into_owned())
        .collect()
}
