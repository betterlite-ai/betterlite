use std::collections::HashMap;

#[derive(Debug, Eq, PartialEq)]
pub(super) enum CallbackPath {
    Team(String),
    PartialMatch,
    Unknown,
}

// What the matched route spans: /callback on the static form, /callback/{callback_name} on B057's delete form, the rest on the alias
#[cfg_attr(test, mutants::skip)]
pub(super) fn callback_path(segments: &HashMap<String, String>) -> CallbackPath {
    let Some(team_id) = segments.get("team_id") else {
        return CallbackPath::Unknown;
    };
    let callback_name = segments.get("callback_name").map(String::as_str);
    if callback_name == Some("callback") {
        return CallbackPath::Team(format!("{team_id}/callback"));
    }
    if callback_name.is_some() {
        return CallbackPath::PartialMatch;
    }
    let Some(rest) = segments.get("rest") else {
        return CallbackPath::Team(team_id.clone());
    };
    let full = format!("{team_id}/{rest}");
    if let Some(id) = full.strip_suffix("/callback") {
        return CallbackPath::Team(id.to_owned());
    }
    if full
        .rsplit_once('/')
        .is_some_and(|(head, name)| !name.is_empty() && head.ends_with("/callback"))
    {
        return CallbackPath::PartialMatch;
    }
    CallbackPath::Unknown
}
