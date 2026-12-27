use std::collections::BTreeSet;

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

pub(super) fn check(
    raw: &RawValue,
    loc: &mut Vec<Location>,
    depth: usize,
) -> Result<(), UpdateError> {
    let text = raw.get();
    if !matches!(text.as_bytes().first(), Some(b'{' | b'[')) {
        return check_integer(text);
    }
    let remaining = depth
        .checked_sub(1)
        .ok_or_else(|| UpdateError::TooDeep { loc: loc.clone() })?;
    let invalid = |source| UpdateError::Invalid {
        kind: IssueKind::ValueError,
        loc: loc.clone(),
        source,
    };
    if text.starts_with('{') {
        let entries: Entries<'_> = serde_json::from_str(text).map_err(invalid)?;
        let mut seen = BTreeSet::new();
        for (key, value) in &entries.0 {
            loc.push(Location::Field(key.clone()));
            if !seen.insert(key) {
                return Err(UpdateError::Duplicate { loc: loc.clone() });
            }
            check(value, loc, remaining)?;
            loc.pop();
        }
    } else {
        let items: Vec<&RawValue> = serde_json::from_str(text).map_err(invalid)?;
        for (index, item) in items.into_iter().enumerate() {
            loc.push(Location::Index(index));
            check(item, loc, remaining)?;
            loc.pop();
        }
    }
    Ok(())
}
