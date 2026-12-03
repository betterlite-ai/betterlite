use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::api::request_destination::RequestData;
use crate::api::request_headers::trace_context::forward_traceparent;
use crate::api::request_metadata_safety::metadata::MetadataField;
use crate::api::request_principal_metadata::Metadata;
use crate::api::request_principal_metadata::error::RequestPrincipalMetadataError;
use crate::api::request_principal_metadata::key_controls::{
    add_key_level_controls, add_management_metadata,
};
use crate::api::request_principal_metadata::principal::{
    add_principal_metadata, strip_callback_config,
};
use crate::api::request_principal_metadata::tags::merge_tags;

use super::input::{IntakePrincipal, RequestFacts};
use super::json_ext::{as_list, as_object, as_text};
use super::metadata_flow::{headers_object, take_bucket, write_slot};
use super::settings::IntakeSettings;

mod budget;

const LITELLM_API_VERSION_KEY: &str = "litellm_api_version";
const GLOBAL_MAX_PARALLEL_KEY: &str = "global_max_parallel_requests";
const TAGS_KEY: &str = "tags";
const DISABLE_GLOBAL_GUARDRAILS_KEY: &str = "disable_global_guardrails";
const OPTOUT_GLOBAL_GUARDRAILS_KEY: &str = "opted_out_global_guardrails";
const SPEND_LOGS_KEY: &str = "spend_logs_metadata";
const INHERITED_TAGS_KEY: &str = "inherited_tags";
const OTEL_SERVICE_NAME_KEYS: [&str; 2] = ["otel_service_name_override", "otel_service_name"];
const KEY_METADATA_KEY: &str = "user_api_key_metadata";
const TEAM_METADATA_KEY: &str = "user_api_key_team_metadata";
const KEY_OBJECT_PERMISSION_KEY: &str = "user_api_key_object_permission_id";
const TEAM_OBJECT_PERMISSION_KEY: &str = "user_api_key_team_object_permission_id";
const HEADERS_KEY: &str = "headers";
const ENDPOINT_KEY: &str = "endpoint";
const RECEIVED_AT_KEY: &str = "litellm_received_at";
const TIMING_WINDOWS_KEY: &str = "llm_api_timing_windows";
const PARENT_OTEL_SPAN_KEY: &str = "litellm_parent_otel_span";
const ALLOWED_MODEL_REGION_KEY: &str = "allowed_model_region";

pub(super) struct Projection<'input> {
    pub data: &'input mut RequestData,
    pub slot: MetadataField,
    pub principal: &'input IntakePrincipal,
    pub settings: &'input IntakeSettings,
    pub carried_budget: &'input IndexMap<String, Json>,
    pub version: Option<&'input str>,
    pub request: &'input RequestFacts,
    pub safe_headers: &'input IndexMap<String, String>,
}

pub(super) fn project_principal(
    input: Projection<'_>,
) -> Result<(), RequestPrincipalMetadataError> {
    let Projection {
        data,
        slot,
        principal,
        settings,
        carried_budget,
        version,
        request,
        safe_headers,
    } = input;
    project_controls(data, slot, principal, settings, version)?;
    project_metadata_sources(data, slot, principal);
    project_budget(data, slot, principal, carried_budget);
    project_transport(data, slot, principal, request, safe_headers);
    forward_traceparent(
        data,
        &request.headers,
        settings.otel_enabled.0 && settings.forward_traceparent.0,
    );
    if let Some(region) = &principal.allowed_model_region {
        data.insert(
            ALLOWED_MODEL_REGION_KEY.to_owned(),
            Json::Text(region.clone()),
        );
    }
    Ok(())
}

fn project_controls(
    data: &mut RequestData,
    slot: MetadataField,
    principal: &IntakePrincipal,
    settings: &IntakeSettings,
    version: Option<&str>,
) -> Result<(), RequestPrincipalMetadataError> {
    let facts = &principal.facts;
    add_principal_metadata(data, slot, facts)?;
    write_slot(
        data,
        slot,
        LITELLM_API_VERSION_KEY,
        version.map_or(Json::Null, |text| Json::Text(text.to_owned())),
    );
    if settings.general_settings_supplied.0 {
        write_slot(
            data,
            slot,
            GLOBAL_MAX_PARALLEL_KEY,
            settings
                .global_max_parallel_requests
                .map_or(Json::Null, |value| {
                    Json::Number(serde_json::Number::from(value))
                }),
        );
    }
    add_key_level_controls(data, slot, &facts.metadata);
    apply_team_controls(data, slot, facts.team_metadata.as_ref());
    let project_tags = facts
        .project_metadata
        .as_ref()
        .and_then(|entry| entry.get(TAGS_KEY));
    merge_control_tags(data, slot, project_tags);
    Ok(())
}

fn project_metadata_sources(
    data: &mut RequestData,
    slot: MetadataField,
    principal: &IntakePrincipal,
) {
    let facts = &principal.facts;
    write_inherited_tags(data, slot, principal);
    add_management_metadata(data, slot, &facts.team_metadata.clone().unwrap_or_default());
    apply_otel_service_names(data, slot, facts.team_metadata.as_ref());
    apply_otel_service_names(data, slot, Some(&facts.metadata));
}

fn project_budget(
    data: &mut RequestData,
    slot: MetadataField,
    principal: &IntakePrincipal,
    carried_budget: &IndexMap<String, Json>,
) {
    budget::project_budget_fields!(budget, data, slot, principal);
    write_principal_bucket(data, slot, principal, carried_budget);
}

fn project_transport(
    data: &mut RequestData,
    slot: MetadataField,
    principal: &IntakePrincipal,
    request: &RequestFacts,
    safe_headers: &IndexMap<String, String>,
) {
    write_slot(data, slot, HEADERS_KEY, headers_object(safe_headers));
    write_slot(data, slot, ENDPOINT_KEY, Json::Text(request.url.clone()));
    write_slot(
        data,
        slot,
        RECEIVED_AT_KEY,
        request.received_at.map_or(Json::Null, |stamp| {
            serde_json::Number::from_f64(stamp).map_or(Json::Null, Json::Number)
        }),
    );
    write_slot(data, slot, TIMING_WINDOWS_KEY, Json::List(Vec::new()));
    write_slot(
        data,
        slot,
        PARENT_OTEL_SPAN_KEY,
        principal.parent_otel_span.clone().unwrap_or(Json::Null),
    );
}

fn apply_team_controls(data: &mut RequestData, slot: MetadataField, team: Option<&Metadata>) {
    let Some(team_metadata) = team else {
        return;
    };
    merge_control_tags(data, slot, team_metadata.get(TAGS_KEY));
    if let Some(Json::Bool(disabled)) = team_metadata.get(DISABLE_GLOBAL_GUARDRAILS_KEY) {
        write_slot(
            data,
            slot,
            DISABLE_GLOBAL_GUARDRAILS_KEY,
            Json::Bool(*disabled),
        );
    }
    if let Some(opted_out @ Json::List(_)) = team_metadata.get(OPTOUT_GLOBAL_GUARDRAILS_KEY) {
        write_slot(data, slot, OPTOUT_GLOBAL_GUARDRAILS_KEY, opted_out.clone());
    }
    if let Some(spend_logs) = team_metadata.get(SPEND_LOGS_KEY).and_then(as_object) {
        merge_spend_logs(data, slot, spend_logs);
    }
}

fn merge_control_tags(data: &mut RequestData, slot: MetadataField, tags_to_add: Option<&Json>) {
    let Some(tags) = tags_to_add.and_then(as_list) else {
        return;
    };
    if let Some(current) = data.get(slot.as_str()).and_then(as_object) {
        let merged = merge_tags(current.get(TAGS_KEY), tags);
        write_slot(data, slot, TAGS_KEY, Json::List(merged));
    }
}

// the request's own spend-log keys win; team-only keys are filled in
fn merge_spend_logs(data: &mut RequestData, slot: MetadataField, team: &Metadata) {
    match data
        .get(slot.as_str())
        .and_then(as_object)
        .and_then(|current| current.get(SPEND_LOGS_KEY))
        .and_then(as_object)
    {
        Some(request_spend) => {
            let mut merged = request_spend.clone();
            for (key, value) in team {
                merged.entry(key.clone()).or_insert_with(|| value.clone());
            }
            write_slot(data, slot, SPEND_LOGS_KEY, Json::Object(merged));
        }
        None => write_slot(data, slot, SPEND_LOGS_KEY, Json::Object(team.clone())),
    }
}

fn write_inherited_tags(data: &mut RequestData, slot: MetadataField, principal: &IntakePrincipal) {
    let facts = &principal.facts;
    let mut inherited: Vec<Json> = Vec::new();
    for tag in list_of(Some(&facts.metadata), TAGS_KEY)
        .into_iter()
        .chain(list_of(facts.team_metadata.as_ref(), TAGS_KEY))
        .chain(list_of(facts.project_metadata.as_ref(), TAGS_KEY))
    {
        if !inherited.contains(&tag) {
            inherited.push(tag);
        }
    }
    write_slot(data, slot, INHERITED_TAGS_KEY, Json::List(inherited));
}

fn list_of(source: Option<&Metadata>, key: &str) -> Vec<Json> {
    source
        .and_then(|fields| fields.get(key))
        .and_then(as_list)
        .cloned()
        .unwrap_or_default()
}

fn apply_otel_service_names(
    data: &mut RequestData,
    slot: MetadataField,
    metadata: Option<&Metadata>,
) {
    let service_names: Metadata = OTEL_SERVICE_NAME_KEYS
        .into_iter()
        .filter_map(|name| {
            let text = metadata?.get(name).and_then(as_text)?;
            (!text.trim().is_empty()).then(|| (name.to_owned(), Json::Text(text.to_owned())))
        })
        .collect();
    if !service_names.is_empty() {
        let mut bucket = take_bucket(data, slot);
        bucket.extend(service_names);
        data.insert(slot.as_str().to_owned(), Json::Object(bucket));
    }
}

fn write_principal_bucket(
    data: &mut RequestData,
    slot: MetadataField,
    principal: &IntakePrincipal,
    carried_budget: &IndexMap<String, Json>,
) {
    let facts = &principal.facts;
    let mut budget = take_bucket(data, slot);
    budget.extend(
        carried_budget
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    budget.insert(
        KEY_METADATA_KEY.to_owned(),
        Json::Object(strip_callback_config(&facts.metadata)),
    );
    budget.insert(
        TEAM_METADATA_KEY.to_owned(),
        facts.team_metadata.as_ref().map_or(Json::Null, |metadata| {
            Json::Object(strip_callback_config(metadata))
        }),
    );
    budget.insert(
        KEY_OBJECT_PERMISSION_KEY.to_owned(),
        principal
            .object_permission_id
            .clone()
            .map_or(Json::Null, Json::Text),
    );
    budget.insert(
        TEAM_OBJECT_PERMISSION_KEY.to_owned(),
        principal
            .team_object_permission_id
            .clone()
            .map_or(Json::Null, Json::Text),
    );
    data.insert(slot.as_str().to_owned(), Json::Object(budget));
}
