use betterlite_db::mcp_stored_contracts::MAX_STORED_DEPTH;
use betterlite_prompts::arguments::json::{Json, Object};
use indexmap::map::Entry;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_with::{Map, serde_as};

use super::{IssueKind, Location, UpdateError};

// Keep entries in input order until duplicate keys have been checked, including escaped spellings.
#[serde_as]
#[derive(Deserialize)]
struct Entries<'input>(
    #[serde_as(as = "Map<_, _>")]
    #[serde(borrow)]
    Vec<(String, &'input RawValue)>,
);

fn check_integer(text: &str) -> Result<(), UpdateError> {
    // Python's JSON decoder counts digits only, before Pydantic sees the value.
    const MAX_JSON_DIGITS: usize = 4_300;
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.len() > MAX_JSON_DIGITS && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(UpdateError::IntegerTooLong);
    }
    Ok(())
}

pub(super) fn decode(raw: &RawValue, loc: &mut Vec<Location>) -> Result<Json, UpdateError> {
    let text = raw.get();
    let invalid = |source| UpdateError::Invalid {
        kind: IssueKind::ValueError,
        loc: loc.clone(),
        source,
    };
    // Untagged Number also accepts a private marker object. Only decode scalar tokens that way.
    if !matches!(text.as_bytes().first(), Some(b'{' | b'[')) {
        check_integer(text)?;
        return serde_json::from_str(text).map_err(invalid);
    }
    // The path starts at body, so its length includes the current container.
    if loc.len() > MAX_STORED_DEPTH {
        return Err(UpdateError::TooDeep { loc: loc.clone() });
    }
    if text.starts_with('{') {
        let entries: Entries<'_> = serde_json::from_str(text).map_err(invalid)?;
        let mut object = Object::with_capacity(entries.0.len());
        for (key, value) in entries.0 {
            loc.push(Location::Field(key.clone()));
            let Entry::Vacant(slot) = object.entry(key) else {
                return Err(UpdateError::Duplicate { loc: loc.clone() });
            };
            slot.insert(decode(value, loc)?);
            loc.pop();
        }
        Ok(Json::Object(object))
    } else {
        let items: Vec<&RawValue> = serde_json::from_str(text).map_err(invalid)?;
        let mut list = Vec::with_capacity(items.len());
        for (index, item) in items.into_iter().enumerate() {
            loc.push(Location::Index(index));
            list.push(decode(item, loc)?);
            loc.pop();
        }
        Ok(Json::List(list))
    }
}
