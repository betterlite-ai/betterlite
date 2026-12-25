use std::collections::BTreeMap;
use std::str;

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use secrecy::ExposeSecret as _;
use serde_json::Value;
use url::form_urlencoded;

use super::{BrowserFlowError, CapturedValue, StepState};
use crate::case::browser_flow::{
    Encoding, PLACEHOLDER_PREFIX, PLACEHOLDER_SUFFIX, Step, find_placeholders,
};
use crate::case::saml_assertion::SamlAssertion;
use betterlite_oracle_runner::case::BodyKind::{Bytes, Json, Multipart};
use betterlite_oracle_runner::case::RequestBody;
use betterlite_oracle_runner::multipart_oracle::request::decode_request_body;

// Case loading parsed every placeholder before any capture had a value, so find_placeholders runs again here to read the actual substitution.
pub(crate) fn resolve_text(
    index: usize,
    text: &str,
    captures: &BTreeMap<String, CapturedValue>,
) -> Result<String, BrowserFlowError> {
    let placeholders = find_placeholders(text)
        .map_err(|source| BrowserFlowError::Placeholder { index, source })?;
    let mut output = String::new();
    let mut remaining = text;
    for placeholder in &placeholders {
        let (before, after_prefix) = remaining
            .split_once(PLACEHOLDER_PREFIX)
            .ok_or(BrowserFlowError::Interpolate { index })?;
        output.push_str(before);
        let (_, after) = after_prefix
            .split_once(PLACEHOLDER_SUFFIX)
            .ok_or(BrowserFlowError::Interpolate { index })?;
        let stored =
            captures
                .get(&placeholder.name)
                .ok_or_else(|| BrowserFlowError::MissingCapture {
                    index,
                    name: placeholder.name.clone(),
                })?;
        output.push_str(&encode(placeholder.encoding, stored.text.expose_secret()));
        remaining = after;
    }
    output.push_str(remaining);
    Ok(output)
}

fn encode(encoding: Encoding, text: &str) -> String {
    match encoding {
        Encoding::Raw => text.to_owned(),
        Encoding::Query => utf8_percent_encode(text, NON_ALPHANUMERIC).to_string(),
        Encoding::Form => form_urlencoded::byte_serialize(text.as_bytes()).collect(),
    }
}

// A JSON body is interpolated leaf by leaf so a captured value can never break JSON syntax; a bytes body is decoded to UTF-8 first.
pub(super) fn step_body(
    index: usize,
    step: &Step,
    state: &mut StepState<'_>,
) -> Result<RequestBody, BrowserFlowError> {
    if let Some(assertion) = &step.saml_assertion {
        return saml_body(index, assertion, state);
    }
    let multipart = |source| BrowserFlowError::Multipart { index, source };
    match step.request.body_kind {
        Bytes => {
            let RequestBody::Raw {
                content_type,
                bytes,
            } = decode_request_body(&step.request.body, Bytes).map_err(multipart)?
            else {
                return Err(BrowserFlowError::BytesBody { index });
            };
            let text = str::from_utf8(&bytes)
                .map_err(|source| BrowserFlowError::BodyUtf8 { index, source })?;
            let interpolated = resolve_text(index, text, state.captures)?;
            Ok(RequestBody::Raw {
                content_type,
                bytes: interpolated.into_bytes(),
            })
        }
        Json => {
            let resolved = resolve_value(index, &step.request.body, state.captures)?;
            decode_request_body(&resolved, Json).map_err(multipart)
        }
        Multipart => decode_request_body(&step.request.body, Multipart).map_err(multipart),
    }
}

fn saml_body(
    index: usize,
    assertion: &SamlAssertion,
    state: &mut StepState<'_>,
) -> Result<RequestBody, BrowserFlowError> {
    let request_value = match &assertion.request_id_capture {
        Some(name) => Some(
            state
                .captures
                .get(name)
                .ok_or_else(|| BrowserFlowError::MissingCapture {
                    index,
                    name: name.clone(),
                })?
                .text
                .expose_secret(),
        ),
        None => None,
    };
    state
        .signer
        .form_body(assertion, request_value)
        .map_err(|source| BrowserFlowError::Saml { index, source })
}

fn resolve_value(
    index: usize,
    value: &Value,
    captures: &BTreeMap<String, CapturedValue>,
) -> Result<Value, BrowserFlowError> {
    match value {
        Value::String(text) => Ok(Value::String(resolve_text(index, text, captures)?)),
        Value::Array(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for item in items {
                resolved.push(resolve_value(index, item, captures)?);
            }
            Ok(Value::Array(resolved))
        }
        Value::Object(fields) => {
            let mut resolved = serde_json::Map::new();
            for (key, item) in fields {
                resolved.insert(key.clone(), resolve_value(index, item, captures)?);
            }
            Ok(Value::Object(resolved))
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(value.clone()),
    }
}
