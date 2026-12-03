use betterlite_models::decisions::Json;

use crate::api::request_destination::RequestData;
use crate::api::request_metadata_safety::metadata::MetadataField;
use crate::api::request_principal_metadata::tags::{merge_tags, request_tags};

use super::controls::find_header;
use super::input::RequestFacts;
use super::metadata_flow::write_slot;
use super::settings::IntakeSettings;
use crate::api::request_setup_options::is_agentic_cli;

const REQUESTER_IP_KEY: &str = "requester_ip_address";
const USER_AGENT_KEY: &str = "user_agent";
const DROP_PARAMS_KEY: &str = "drop_params";
const TAGS_KEY: &str = "tags";
const CALLER_TAGS_KEY: &str = "caller_tags";
const METADATA_FIELD: &str = "metadata";
const FORWARDED_FOR_HEADER: &str = "x-forwarded-for";
const USER_AGENT_HEADER: &str = "user-agent";

pub(super) fn apply_identity(
    data: &mut RequestData,
    slot: MetadataField,
    request: &RequestFacts,
    settings: &IntakeSettings,
) {
    let requester_ip = match find_header(request.headers.iter(), FORWARDED_FOR_HEADER) {
        Some(forwarded) if settings.use_x_forwarded_for.0 => forwarded.to_owned(),
        _ => request.client_host.clone().unwrap_or_default(),
    };
    write_slot(data, slot, REQUESTER_IP_KEY, Json::Text(requester_ip));
    let user_agent = find_header(request.headers.iter(), USER_AGENT_HEADER)
        .cloned()
        .unwrap_or_default();
    write_slot(data, slot, USER_AGENT_KEY, Json::Text(user_agent.clone()));
    if is_agentic_cli(&user_agent)
        && !data.contains_key(DROP_PARAMS_KEY)
        && !settings.drop_params_configured.0
    {
        data.insert(DROP_PARAMS_KEY.to_owned(), Json::Bool(true));
    }
    apply_request_tags(data, slot, request);
}

fn apply_request_tags(data: &mut RequestData, slot: MetadataField, request: &RequestFacts) {
    let tags = request_tags(&request.headers, data);
    if let Some(request_tag_values) = &tags
        && let Some(Json::Object(current)) = data.get(slot.as_str())
    {
        let merged = merge_tags(current.get(TAGS_KEY), request_tag_values);
        write_slot(data, slot, TAGS_KEY, Json::List(merged));
    }
    let caller_body_tags = caller_body_tags(data, slot);
    if let Some(body_tags) = &caller_body_tags
        && !body_tags.is_empty()
        && let Some(Json::Object(current)) = data.get(slot.as_str())
    {
        let merged = merge_tags(current.get(TAGS_KEY), body_tags);
        write_slot(data, slot, TAGS_KEY, Json::List(merged));
    }
    let mut caller_tags: Vec<Json> = Vec::new();
    for tag in tags
        .unwrap_or_default()
        .into_iter()
        .chain(caller_body_tags.unwrap_or_default())
    {
        if !caller_tags.contains(&tag) {
            caller_tags.push(tag);
        }
    }
    write_slot(data, slot, CALLER_TAGS_KEY, Json::List(caller_tags));
}

// only a litellm_metadata route keeps the caller's metadata slot apart from the selected one
fn caller_body_tags(data: &RequestData, slot: MetadataField) -> Option<Vec<Json>> {
    if slot == MetadataField::Metadata {
        return None;
    }
    match data.get(METADATA_FIELD) {
        Some(Json::Object(metadata)) => match metadata.get(TAGS_KEY) {
            Some(Json::List(tags)) => Some(tags.clone()),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_),
            )
            | None => None,
        },
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}
