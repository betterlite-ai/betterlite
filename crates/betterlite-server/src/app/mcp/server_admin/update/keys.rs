use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_with::{Map, serde_as};

use super::{Location, UpdateError, typed_failure};

// Keep entries in input order until duplicate keys have been checked, including escaped spellings.
#[serde_as]
#[derive(Deserialize)]
struct Entries<'input>(
    #[serde_as(as = "Map<_, _>")]
    #[serde(borrow)]
    Vec<(String, &'input RawValue)>,
);

pub(super) fn check(
    raw: &RawValue,
    loc: &mut Vec<Location>,
    depth: usize,
) -> Result<(), UpdateError> {
    let text = raw.get();
    if !matches!(text.as_bytes().first(), Some(b'{' | b'[')) {
        return Ok(());
    }
    let remaining = depth
        .checked_sub(1)
        .ok_or_else(|| UpdateError::TooDeep { loc: loc.clone() })?;
    let invalid = |source| typed_failure(loc.clone(), source);
    // Serde accepts positional arrays for structs, but the MCP wire models require named fields.
    let requires_object = match loc.as_slice() {
        [_, Location::Field(field)] => field == "credentials",
        [_, Location::Field(field), Location::Index(_)] => field == "env_vars",
        _ => false,
    };
    if requires_object || text.starts_with('{') {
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
