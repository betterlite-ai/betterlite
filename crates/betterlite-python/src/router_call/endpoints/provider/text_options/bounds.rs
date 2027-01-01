use super::super::fields::argument;
use crate::router_call::convert::ConvertError;
use crate::router_call::endpoints::{Error, destination::Budget};
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use serde::Deserialize;
use serde_json::{Deserializer, value::RawValue};

const LIMIT: &str = "at most 256 entries, 1024 JSON values and 64 KiB of keys and values";
const BUDGET: Budget = Budget {
    nodes: 1024,
    bytes: TransportLimits::DEFAULT.header_bytes,
};

#[derive(Deserialize)]
struct Collections<'body> {
    #[serde(borrow)]
    provider_specific_header: Option<&'body RawValue>,
    #[serde(borrow)]
    additional_drop_params: Option<&'body RawValue>,
    #[serde(borrow)]
    allowed_openai_params: Option<&'body RawValue>,
}

pub(in crate::router_call::endpoints) fn check_body(body: &str) -> Result<(), Error> {
    let raw: Collections<'_> =
        serde_json::from_str(body).map_err(|source| ConvertError::Json { source })?;
    for (field, value) in [
        ("provider_specific_header", raw.provider_specific_header),
        ("additional_drop_params", raw.additional_drop_params),
        ("allowed_openai_params", raw.allowed_openai_params),
    ] {
        if let Some(collection) = value
            && charge_raw(collection).is_none()
        {
            return Err(Error::Call(argument(field, LIMIT)));
        }
    }
    Ok(())
}

// Serde has checked the structure. Charge containers without materializing them and let Serde decode each scalar.
fn charge_raw(raw: &RawValue) -> Option<()> {
    let mut budget = BUDGET;
    let mut input = raw.get();
    let list = input.starts_with('[');
    let mut entries = 256_usize;
    let mut depth = 0_usize;
    while let Some(first) = input.as_bytes().first() {
        if list && depth == 1 && *first != b']' {
            entries = entries.checked_sub(1)?;
        }
        let mut length = 1;
        match first {
            b']' | b'}' => depth = depth.checked_sub(1)?,
            b'[' | b'{' => {
                budget.nodes = budget.nodes.checked_sub(1)?;
                depth = depth.checked_add(1)?;
            }
            _ => {
                let mut stream = Deserializer::from_str(input).into_iter::<&RawValue>();
                let scalar = stream.next()?.ok()?.get();
                length = stream.byte_offset();
                // Each decoded byte can require up to six bytes in a JSON string escape.
                if *first == b'"' && length > budget.bytes.checked_mul(6)?.checked_add(2)? {
                    return None;
                }
                budget.charge(&serde_json::from_str(scalar).ok()?)?;
            }
        }
        input = input.get(length..)?.trim_start();
        // Object keys consume bytes but are not separate JSON values.
        if input.starts_with(':') {
            budget.nodes = budget.nodes.checked_add(1)?;
        }
        input = input.trim_start_matches([',', ':']).trim_start();
    }
    Some(())
}

// A deployment or fallback can add options after the native request was decoded.
pub(super) fn check_text_options(args: &RequestMap) -> Result<(), GenericError> {
    const FIELDS: &str = "provider_specific_header additional_drop_params allowed_openai_params";
    for field in FIELDS.split_whitespace() {
        let Some(value) = args.get(field) else {
            continue;
        };
        let mut budget = BUDGET;
        if matches!(value, Json::List(items) if items.len() > 256) || budget.charge(value).is_none()
        {
            return Err(argument(field, LIMIT));
        }
    }
    Ok(())
}
