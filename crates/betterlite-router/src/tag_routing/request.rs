use std::collections::BTreeSet;

use betterlite_prompts::arguments::json::{Json, Object};

use crate::tag_matchers::tokens::{split_tags, strip_routing_prefix};

pub const METADATA_VARIABLE_NAME: &str = "metadata";
pub const LITELLM_METADATA_VARIABLE_NAME: &str = "litellm_metadata";
pub const ROUTING_REQUEST_TAGS_KEY: &str = "_routing_request_tags";
pub const CONSUMED_REQUEST_TAGS_KEY: &str = "_consumed_request_tags";

// What the request-level controls say, read once from the kwargs the route carries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestKwargs {
    pub enable_tag_filtering: Option<bool>,
    pub metadata: Option<Metadata>,
}

// The metadata bucket's tag policy inputs: request tags after router consumption, the inherited snapshot and the user agent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    pub tags: Vec<String>,
    pub inherited: Option<Vec<String>>,
    pub user_agent: String,
    pub has_tag_routing: bool,
}

// _consumed_request_tags: the pre-routing stamp saying which tags picked the router it rewrote to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsumedRequestTags {
    pub model_group: String,
    pub tags: Vec<String>,
}

impl RequestKwargs {
    #[must_use]
    pub fn from_object(object: &Object, model: &str) -> Self {
        Self {
            enable_tag_filtering: request_flag(object),
            metadata: metadata_bucket(object, model),
        }
    }
}

impl Metadata {
    // _inherited_constraint_sets: None means the request carries no provenance, so nothing is protected.
    #[must_use]
    pub fn inherited_constraints(
        &self,
        routing_prefix: &str,
    ) -> (Option<BTreeSet<String>>, Option<BTreeSet<String>>) {
        let Some(inherited) = &self.inherited else {
            return (None, None);
        };
        let (rewritten, _confirmed) = strip_routing_prefix(inherited, routing_prefix);
        let parts = split_tags(&rewritten);
        (
            Some(parts.required.into_iter().collect()),
            Some(parts.excluded.into_iter().collect()),
        )
    }

    // the header string the regex patterns are matched against, built only when the request carries a user agent
    #[must_use]
    pub fn header_strings(&self) -> Vec<String> {
        if self.user_agent.is_empty() {
            return Vec::new();
        }
        vec![format!("User-Agent: {}", self.user_agent)]
    }
}

// get_metadata_variable_name_from_kwargs: the newer bucket wins whenever the request sent one.
#[must_use]
pub fn metadata_variable_name(kwargs: &Object) -> &'static str {
    if kwargs.contains_key(LITELLM_METADATA_VARIABLE_NAME) {
        LITELLM_METADATA_VARIABLE_NAME
    } else {
        METADATA_VARIABLE_NAME
    }
}

// _get_tags_from_request_kwargs: the bucket's tags, else the same bucket nested under litellm_params.
#[must_use]
pub fn tags_from_request_kwargs(
    kwargs: Option<&Object>,
    given_variable_name: Option<&str>,
) -> Vec<String> {
    let Some(kwargs) = kwargs else {
        return Vec::new();
    };
    let name = given_variable_name
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| metadata_variable_name(kwargs));
    if kwargs.contains_key(name) {
        return match kwargs.get(name) {
            Some(Json::Object(metadata)) => tags_in(metadata, "tags"),
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | None => Vec::new(),
        };
    }
    let Some(Json::Object(litellm_params)) = kwargs.get("litellm_params") else {
        return Vec::new();
    };
    match litellm_params.get(name) {
        Some(Json::Object(metadata)) => tags_in(metadata, "tags"),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => Vec::new(),
    }
}

fn request_flag(kwargs: &Object) -> Option<bool> {
    match kwargs.get("enable_tag_filtering") {
        Some(Json::Bool(flag)) => Some(*flag),
        Some(Json::Null | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

// _request_tags_after_router_consumption: the routed group drops the tags that already picked its router.
fn metadata_bucket(kwargs: &Object, model: &str) -> Option<Metadata> {
    let name = metadata_variable_name(kwargs);
    let Some(Json::Object(metadata)) = kwargs.get(name) else {
        return None;
    };
    Some(Metadata {
        tags: request_tags_after_consumption(metadata, model),
        inherited: inherited_tags(metadata),
        user_agent: user_agent(metadata),
        has_tag_routing: metadata.contains_key("tag_routing"),
    })
}

fn request_tags_after_consumption(metadata: &Object, model: &str) -> Vec<String> {
    let key = if metadata.contains_key(ROUTING_REQUEST_TAGS_KEY) {
        ROUTING_REQUEST_TAGS_KEY
    } else {
        "tags"
    };
    let request_tags = tags_in(metadata, key);
    let Some(stamp) = consumed_stamp(metadata) else {
        return request_tags;
    };
    if stamp.model_group != model {
        return request_tags;
    }
    let leftover: Vec<String> = request_tags
        .into_iter()
        .filter(|tag| !stamp.tags.contains(tag))
        .collect();
    match inherited_tags(metadata) {
        None => leftover,
        Some(inherited) => distinct(leftover, inherited),
    }
}

// dict.fromkeys(leftover + inherited strings): order kept, a value appears once.
fn distinct(leftover: Vec<String>, inherited: Vec<String>) -> Vec<String> {
    let mut merged = leftover;
    for tag in inherited {
        if !merged.contains(&tag) {
            merged.push(tag);
        }
    }
    merged
}

fn consumed_stamp(metadata: &Object) -> Option<ConsumedRequestTags> {
    let Some(Json::Object(stamp)) = metadata.get(CONSUMED_REQUEST_TAGS_KEY) else {
        return None;
    };
    let Some(Json::Text(model_group)) = stamp.get("model_group") else {
        return None;
    };
    Some(ConsumedRequestTags {
        model_group: model_group.clone(),
        tags: tags_in(stamp, "tags"),
    })
}

fn inherited_tags(metadata: &Object) -> Option<Vec<String>> {
    match metadata.get("inherited_tags") {
        Some(Json::List(items)) => Some(
            items
                .iter()
                .filter_map(Json::as_str)
                .map(str::to_owned)
                .collect(),
        ),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => None,
    }
}

fn user_agent(metadata: &Object) -> String {
    match metadata.get("user_agent") {
        Some(Json::Text(text)) => text.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => String::new(),
    }
}

// _tags_in_metadata: a shape that is not a list of strings carries no tags rather than raising.
fn tags_in(metadata: &Object, key: &str) -> Vec<String> {
    match metadata.get(key) {
        Some(Json::List(items)) => items
            .iter()
            .filter_map(Json::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => Vec::new(),
    }
}
