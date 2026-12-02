use std::mem;

use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_destination::RequestData;
use crate::api::request_headers::ForwardedHeaders;
use crate::api::request_headers::backend_call::BackendCallArguments;
use crate::api::request_headers::cache_control::{CacheDirective, parse_cache_control};
use crate::api::request_headers::error::RequestHeadersError;
use crate::api::request_headers::provider_headers::{
    ProviderHeaders, ProviderSpecificHeader, provider_specific_headers,
};
use crate::api::request_metadata_safety::error::RequestMetadataSafetyError;
use crate::api::request_metadata_safety::metadata::{
    MetadataField, normalized_metadata_object, promoted_trace_control_fields,
};
use crate::api::request_metadata_safety::snapshot::refresh_proxy_server_request_body_snapshot;
use crate::api::request_metadata_safety::strip::{
    strip_client_callback_credentials, strip_client_message_redaction_opt_out,
    strip_client_pricing_overrides, strip_router_reserved_metadata,
};
use crate::api::request_principal_metadata::Metadata;
use crate::api::request_principal_metadata::tags::merge_tags;

use super::controls::{request_header, strip_late_metadata_controls, timestamp_json};
use super::json_ext::{as_list, as_object, as_object_mut};
use super::settings::IntakeFlag;

const METADATA_FIELD: &str = "metadata";
const LITELLM_METADATA_FIELD: &str = "litellm_metadata";
const API_VERSION_QUERY: &str = "api-version";
const API_VERSION_KEY: &str = "api_version";
const CACHE_CONTROL: &str = "cache-control";
const TTL_KEY: &str = "ttl";
const S_MAXAGE: &str = "s-maxage";
const TAGS_KEY: &str = "tags";
const REQUESTER_METADATA_KEY: &str = "requester_metadata";
const USED_CLIENT_OAUTH_TOKEN_KEY: &str = "used_client_oauth_token";
const PROVIDER_SPECIFIC_HEADER_KEY: &str = "provider_specific_header";
const HEADERS_KEY: &str = "headers";
const ORGANIZATION_KEY: &str = "organization";
const TIMEOUT_KEY: &str = "timeout";
const STREAM_TIMEOUT_KEY: &str = "stream_timeout";
const CLIENT_SIDE_TIMEOUT_KEY: &str = "client_side_timeout";
const NUM_RETRIES_KEY: &str = "num_retries";
const KEEPALIVE_SECONDS_KEY: &str = "keepalive_seconds";
const CUSTOM_LLM_PROVIDER_KEY: &str = "custom_llm_provider";
const EXTRA_HEADERS_KEY: &str = "extra_headers";

// pop metadata and litellm_metadata, accept a dict or a JSON string holding one, and strip spoofed auth keys
pub(super) fn pop_and_normalize(
    data: &mut RequestData,
    limits: ApiLimits,
) -> Result<(), RequestMetadataSafetyError> {
    for field in [MetadataField::Metadata, MetadataField::LitellmMetadata] {
        let Some(raw) = data.get(field.as_str()).cloned() else {
            continue;
        };
        if matches!(raw, Json::Null) {
            continue;
        }
        let normalized = normalized_metadata_object(field, &raw, limits)?;
        data.insert(field.as_str().to_owned(), Json::Object(normalized));
    }
    Ok(())
}

pub(super) fn initialize_slot(data: &mut RequestData, slot: MetadataField) {
    if matches!(data.get(slot.as_str()), None | Some(Json::Null)) {
        data.insert(slot.as_str().to_owned(), Json::Object(IndexMap::new()));
    }
}

pub(super) fn apply_api_version(data: &mut RequestData, query: &[(String, String)]) {
    if let Some((_name, version)) = query
        .iter()
        .rev()
        .find(|(name, _value)| name == API_VERSION_QUERY)
    {
        data.insert(API_VERSION_KEY.to_owned(), Json::Text(version.clone()));
    }
}

// data.update(add_litellm_data_for_backend_llm_call(...)), writing only the keys the call supplies
pub(super) fn apply_backend_arguments(data: &mut RequestData, backend: &BackendCallArguments) {
    if let Some(headers) = &backend.headers {
        let exposed = headers
            .iter()
            .map(|(name, value)| (name.clone(), Json::Text(value.expose().to_owned())))
            .collect();
        data.insert(HEADERS_KEY.to_owned(), Json::Object(exposed));
    }
    if let Some(organization) = &backend.organization {
        data.insert(
            ORGANIZATION_KEY.to_owned(),
            Json::Text(organization.clone()),
        );
    }
    if let Some(timeout) = backend.timeout {
        data.insert(TIMEOUT_KEY.to_owned(), timestamp_json(timeout));
    }
    if let Some(stream_timeout) = backend.stream_timeout {
        data.insert(
            STREAM_TIMEOUT_KEY.to_owned(),
            timestamp_json(stream_timeout),
        );
    }
    if backend.client_side_timeout {
        data.insert(CLIENT_SIDE_TIMEOUT_KEY.to_owned(), Json::Bool(true));
    }
    if let Some(num_retries) = backend.num_retries {
        data.insert(
            NUM_RETRIES_KEY.to_owned(),
            Json::Number(serde_json::Number::from(num_retries)),
        );
    }
    if let Some(keepalive) = backend.keepalive_seconds {
        data.insert(KEEPALIVE_SECONDS_KEY.to_owned(), timestamp_json(keepalive));
    }
}

pub(super) fn write_safe_headers(
    data: &mut RequestData,
    slot: MetadataField,
    safe: &IndexMap<String, String>,
) {
    write_slot(data, slot, HEADERS_KEY, headers_object(safe));
}

pub(super) fn headers_object(headers: &IndexMap<String, String>) -> Json {
    Json::Object(
        headers
            .iter()
            .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
            .collect(),
    )
}

// data[_metadata_variable_name]["used_client_oauth_token"] = add_provider_specific_headers_to_request(...)
pub(super) fn apply_provider_specific_headers(
    data: &mut RequestData,
    slot: MetadataField,
    headers: &ForwardedHeaders,
) -> ProviderHeaders {
    let provider = provider_specific_headers(headers);
    let scoped: Vec<Json> = provider.scoped.iter().map(scoped_header_json).collect();
    let value = match scoped.len() {
        0 => None,
        1 => scoped.into_iter().next(),
        _ => Some(Json::List(scoped)),
    };
    if let Some(value) = value {
        data.insert(PROVIDER_SPECIFIC_HEADER_KEY.to_owned(), value);
    }
    write_slot(
        data,
        slot,
        USED_CLIENT_OAUTH_TOKEN_KEY,
        Json::Bool(provider.used_client_oauth_token),
    );
    provider
}

fn scoped_header_json(entry: &ProviderSpecificHeader) -> Json {
    let extra_headers = entry
        .extra_headers
        .iter()
        .map(|(name, value)| (name.clone(), Json::Text(value.expose().to_owned())))
        .collect();
    Json::Object(IndexMap::from([
        (
            CUSTOM_LLM_PROVIDER_KEY.to_owned(),
            Json::Text(entry.custom_llm_provider.to_owned()),
        ),
        (EXTRA_HEADERS_KEY.to_owned(), Json::Object(extra_headers)),
    ]))
}

pub(super) fn apply_cache_control(
    data: &mut RequestData,
    headers: &IndexMap<String, String>,
) -> Result<(), RequestHeadersError> {
    let Some(cache_control) = request_header(headers, CACHE_CONTROL) else {
        return Ok(());
    };
    if cache_control.is_empty() {
        return Ok(());
    }
    let directives = parse_cache_control(cache_control)?;
    let ttl = match directives.get(S_MAXAGE) {
        Some(CacheDirective::Flag) => Json::Bool(true),
        Some(CacheDirective::Value(value)) => Json::Text(value.clone()),
        None => Json::Null,
    };
    data.insert(TTL_KEY.to_owned(), ttl);
    Ok(())
}

pub(super) fn late_strips(
    data: &mut RequestData,
    allow_opt_out: IntakeFlag,
    allow_pricing_override: IntakeFlag,
    turn_off_message_logging: IntakeFlag,
) {
    strip_late_metadata_controls(data, allow_opt_out.0);
    if !allow_pricing_override.0 {
        strip_client_pricing_overrides(data);
    }
    strip_router_reserved_metadata(data);
    strip_client_callback_credentials(data);
    if !allow_opt_out.0 && turn_off_message_logging.0 {
        strip_client_message_redaction_opt_out(data);
    }
}

pub(super) fn refresh_body_snapshot(data: &mut RequestData) {
    refresh_proxy_server_request_body_snapshot(data, None, false);
}

// requester_metadata, the litellm_metadata merge, and the chat slot's removal of litellm_metadata
pub(super) fn snapshot_requester_metadata_and_merge(data: &mut RequestData, slot: MetadataField) {
    snapshot_requester_metadata(data, slot);
    merge_secondary_metadata(data, slot);
}

fn snapshot_requester_metadata(data: &mut RequestData, slot: MetadataField) {
    let Some(requester) = data.get(METADATA_FIELD).and_then(as_object).cloned() else {
        return;
    };
    let promoted = if slot == MetadataField::LitellmMetadata {
        match data.get(slot.as_str()).and_then(as_object) {
            Some(secondary) => promoted_trace_control_fields(&requester, secondary),
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    write_slot(data, slot, REQUESTER_METADATA_KEY, Json::Object(requester));
    for (key, value) in promoted {
        write_slot(data, slot, &key, value);
    }
}

fn merge_secondary_metadata(data: &mut RequestData, slot: MetadataField) {
    let Some(secondary) = data
        .get(LITELLM_METADATA_FIELD)
        .and_then(as_object)
        .cloned()
    else {
        if slot == MetadataField::Metadata {
            data.shift_remove(LITELLM_METADATA_FIELD);
        }
        return;
    };
    let secondary_tags = secondary
        .get(TAGS_KEY)
        .and_then(as_list)
        .cloned()
        .unwrap_or_default();
    // when the slot is litellm_metadata itself, the taken bucket is the secondary map: merging changes nothing
    let mut bucket = take_bucket(data, slot);
    for (key, value) in &secondary {
        bucket.entry(key.clone()).or_insert_with(|| value.clone());
    }
    if slot == MetadataField::Metadata {
        let merged = merge_tags(bucket.get(TAGS_KEY), &secondary_tags);
        bucket.insert(TAGS_KEY.to_owned(), Json::List(merged));
        data.shift_remove(LITELLM_METADATA_FIELD);
    }
    put_bucket(data, slot, bucket);
}

pub(super) fn take_bucket(data: &mut RequestData, slot: MetadataField) -> Metadata {
    match data.get_mut(slot.as_str()).and_then(as_object_mut) {
        Some(bucket) => mem::take(bucket),
        None => IndexMap::new(),
    }
}

pub(super) fn put_bucket(data: &mut RequestData, slot: MetadataField, bucket: Metadata) {
    data.insert(slot.as_str().to_owned(), Json::Object(bucket));
}

pub(super) fn bucket<'data>(
    data: &'data RequestData,
    slot: MetadataField,
) -> Option<&'data Metadata> {
    data.get(slot.as_str()).and_then(as_object)
}

pub(super) fn write_slot(data: &mut RequestData, slot: MetadataField, key: &str, value: Json) {
    if let Some(bucket) = data.get_mut(slot.as_str()).and_then(as_object_mut) {
        bucket.insert(key.to_owned(), value);
    }
}
