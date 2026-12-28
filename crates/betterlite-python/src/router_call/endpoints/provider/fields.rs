use super::error::{EndpointError, internal};
use crate::router_call::endpoints::destination::Budget;
use betterlite_context::owned_parameter_names::is_litellm_owned_kwarg;
use betterlite_http::proxy::limits::{TransportLimits, check_headers};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use http::{HeaderMap, HeaderName, HeaderValue, header::AUTHORIZATION};
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
type FieldsResult<T> = Result<T, GenericError>;
const HEADER_COUNT: usize = 256;
const HEADER_BYTES: usize = TransportLimits::DEFAULT.header_bytes;
pub(in crate::router_call::endpoints) fn check_text_options(args: &RequestMap) -> FieldsResult<()> {
    for field in ["provider_specific_header", "additional_drop_params"] {
        let Some(value) = args.get(field) else {
            continue;
        };
        let mut budget = Budget {
            nodes: 1024,
            bytes: HEADER_BYTES,
        };
        if matches!(value, Json::List(items) if items.len() > HEADER_COUNT)
            || budget.charge(value).is_none()
        {
            return Err(argument(
                field,
                "at most 256 entries, 1024 JSON values and 64 KiB of keys and values",
            ));
        }
    }
    Ok(())
}

pub(super) fn argument(key: &str, expected: &'static str) -> GenericError {
    GenericError::from(FailureCause::Argument {
        key: key.to_owned(),
        expected,
    })
}
pub(super) fn text_at(fields: &RequestMap, key: &str) -> FieldsResult<Option<String>> {
    match fields.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(_) => Err(argument(key, "a string")),
    }
}
pub(super) fn opt_text(fields: &mut RequestMap, key: &str) -> FieldsResult<Option<String>> {
    match fields.shift_remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text)),
        Some(_) => Err(argument(key, "a string")),
    }
}
pub(super) fn require_text(fields: &mut RequestMap, key: &str) -> FieldsResult<String> {
    let Some(text) = opt_text(fields, key)? else {
        return Err(argument(key, "a string"));
    };
    Ok(text)
}
pub(super) fn opt_i64(fields: &mut RequestMap, key: &str) -> FieldsResult<Option<i64>> {
    match fields.shift_remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Number(number)) => number
            .as_i64()
            .map(Some)
            .ok_or_else(|| argument(key, "an integer")),
        Some(_) => Err(argument(key, "an integer")),
    }
}
pub(super) fn take_map(fields: &mut RequestMap, key: &str) -> FieldsResult<Option<RequestMap>> {
    match fields.shift_remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(map)) => Ok(Some(map)),
        Some(_) => Err(argument(key, "a map")),
    }
}
pub(super) fn take_text_map(
    fields: &mut RequestMap,
    key: &str,
) -> FieldsResult<BTreeMap<String, String>> {
    let mut texts = BTreeMap::new();
    let Some(map) = take_map(fields, key)? else {
        return Ok(texts);
    };
    if map.len() > HEADER_COUNT {
        return Err(argument(key, "at most 256 header fields"));
    }
    for (name, value) in map {
        let Json::Text(text) = value else {
            return Err(argument(key, "a map of strings"));
        };
        texts.insert(name, text);
    }
    check_header_bytes(key, texts.iter())?;
    Ok(texts)
}
pub(super) fn check_text_headers<'header>(
    key: &str,
    headers: impl ExactSizeIterator<Item = (&'header String, &'header String)>,
) -> FieldsResult<()> {
    if headers.len() > HEADER_COUNT {
        return Err(argument(key, "at most 256 header fields"));
    }
    check_header_bytes(key, headers)
}
fn check_header_bytes<'header>(
    key: &str,
    headers: impl Iterator<Item = (&'header String, &'header String)>,
) -> FieldsResult<()> {
    let mut remaining = HEADER_BYTES;
    for (name, text) in headers {
        remaining = remaining
            .checked_sub(name.len())
            .and_then(|bytes| bytes.checked_sub(text.len()))
            .ok_or_else(|| argument(key, "header names and values totaling at most 64 KiB"))?;
    }
    Ok(())
}
pub(super) fn query_pairs(map: Option<RequestMap>) -> FieldsResult<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    for (name, value) in map.unwrap_or_default() {
        let text = if let Json::Text(text) = &value {
            text.clone()
        } else {
            serde_json::to_string(&value).map_err(EndpointError::Invalid)?
        };
        pairs.push((name, text));
    }
    Ok(pairs)
}
pub(super) fn reject_remaining(fields: &RequestMap) -> FieldsResult<()> {
    if let Some(key) = fields.keys().find(|key| !is_litellm_owned_kwarg(key)) {
        return Err(argument(key, "a supported provider parameter"));
    }
    Ok(())
}
pub(super) fn secret_headers(headers: BTreeMap<String, String>) -> BTreeMap<String, SecretString> {
    headers
        .into_iter()
        .map(|(name, value)| (name, SecretString::from(value)))
        .collect()
}
pub(in crate::router_call::endpoints) fn http_headers(
    headers: BTreeMap<String, SecretString>,
) -> FieldsResult<HeaderMap> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header = HeaderName::from_bytes(name.as_bytes()).map_err(internal)?;
        let mut parsed = HeaderValue::from_str(value.expose_secret()).map_err(internal)?;
        if header == AUTHORIZATION {
            parsed.set_sensitive(true);
        }
        map.try_insert(header, parsed).map_err(internal)?;
    }
    check_headers(&map, HEADER_BYTES).map_err(|_too_large| {
        argument(
            "extra_headers",
            "header names and values totaling at most 64 KiB",
        )
    })?;
    Ok(map)
}
