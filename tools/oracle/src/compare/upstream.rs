use std::borrow::Cow;
use std::collections::BTreeSet;

use percent_encoding::percent_decode;
use serde_json::Value;
use url::form_urlencoded;

use super::multipart::{
    captured_parts, first_part_difference, mask_generated_filenames, masked_boundary,
};
use crate::case::{Compare, Request};
use betterlite_oracle_runner::compare::Difference;
use betterlite_oracle_runner::compare::value::remove_pointer;
use betterlite_oracle_runner::mock::ProviderRequest;

mod tests;

const NO_CAPTURED_SELECTOR: &str =
    "compare.ignore names no captured provider request, part or header";
const REPEATED_SELECTOR: &str = "compare.ignore repeats a selector";
const BODIES_DIFFER: &str = "provider request bodies differ";
const GENERATED_FILENAMES_DIFFER: &str = "generated filenames differ in shape";

pub(crate) fn compare_provider_requests(
    left: &[ProviderRequest],
    right: &[ProviderRequest],
    compare: &Compare,
) -> Result<(), Difference> {
    if left.len() != right.len() {
        return Err(Difference {
            pointer: "/upstream".to_owned(),
            message: "provider request counts differ".to_owned(),
        });
    }
    let selectors: Vec<&str> = compare
        .ignore
        .iter()
        .filter(|ignored| ignored.pointer.starts_with("/upstream/"))
        .map(|ignored| ignored.pointer.as_str())
        .collect();
    // a case without selectors never pays for decoding the captures a second time
    if !selectors.is_empty() {
        check_selectors(&selectors, &rendered_pointers(left, right))?;
    }
    let selected: BTreeSet<&str> = selectors.into_iter().collect();
    for (index, (left_request, right_request)) in left.iter().zip(right).enumerate() {
        compare_request(index, left_request, right_request, &selected, compare)?;
    }
    Ok(())
}

// a selector matches a rendered pointer or names a JSON field inside a captured body
fn check_selectors(selectors: &[&str], rendered: &BTreeSet<String>) -> Result<(), Difference> {
    let mut seen = BTreeSet::new();
    for pointer in selectors {
        if !seen.insert(*pointer) {
            return Err(Difference {
                pointer: (*pointer).to_owned(),
                message: REPEATED_SELECTOR.to_owned(),
            });
        }
    }
    for pointer in selectors {
        if !rendered.contains(*pointer) && !body_field(pointer, rendered) {
            return Err(Difference {
                pointer: (*pointer).to_owned(),
                message: NO_CAPTURED_SELECTOR.to_owned(),
            });
        }
    }
    Ok(())
}

// a body field selector names a JSON pointer inside a body this walk captured
fn body_field(pointer: &str, rendered: &BTreeSet<String>) -> bool {
    let Some((index, rest)) = pointer
        .strip_prefix("/upstream/")
        .and_then(|tail| tail.split_once('/'))
    else {
        return false;
    };
    let Some(remainder) = rest.strip_prefix("body") else {
        return false;
    };
    remainder.starts_with('/') && rendered.contains(&format!("/upstream/{index}/body"))
}
fn rendered_pointers(left: &[ProviderRequest], right: &[ProviderRequest]) -> BTreeSet<String> {
    let mut rendered = BTreeSet::new();
    for (index, (left_request, right_request)) in left.iter().zip(right).enumerate() {
        rendered.insert(format!("/upstream/{index}/body"));
        for name in left_request.headers.keys() {
            if right_request.headers.contains_key(name) {
                rendered.insert(format!("/upstream/{index}/headers/{name}"));
            }
        }
        let (Some(left_parts), Some(right_parts)) =
            (captured_parts(left_request), captured_parts(right_request))
        else {
            continue;
        };
        for (part, (left_part, right_part)) in left_parts.iter().zip(&right_parts).enumerate() {
            if left_part.filename.is_some() && right_part.filename.is_some() {
                rendered.insert(format!("/upstream/{index}/parts/{part}/filename"));
            }
        }
    }
    rendered
}

fn compare_request(
    index: usize,
    left: &ProviderRequest,
    right: &ProviderRequest,
    selected: &BTreeSet<&str>,
    compare: &Compare,
) -> Result<(), Difference> {
    if left.method != right.method || left.path != right.path {
        return Err(Difference {
            pointer: format!("/upstream/{index}"),
            message: "provider request targets differ".to_owned(),
        });
    }
    if !selected.contains(format!("/upstream/{index}/body").as_str()) {
        compare_body(index, left, right, selected)?;
    }
    for header in &compare.upstream_headers {
        let name = header.to_ascii_lowercase();
        let pointer = format!("/upstream/{index}/headers/{name}");
        if selected.contains(pointer.as_str()) {
            continue;
        }
        let left_value = left.headers.get(&name).map(|value| masked_boundary(value));
        if left_value != right.headers.get(&name).map(|value| masked_boundary(value)) {
            return Err(Difference {
                pointer,
                message: "provider header values differ".to_owned(),
            });
        }
    }
    Ok(())
}

fn compare_body(
    index: usize,
    left: &ProviderRequest,
    right: &ProviderRequest,
    selected: &BTreeSet<&str>,
) -> Result<(), Difference> {
    let (Some(mut left_parts), Some(mut right_parts)) =
        (captured_parts(left), captured_parts(right))
    else {
        return compare_captured_body(index, left, right, selected);
    };
    let count = left_parts.len().min(right_parts.len());
    let relaxed: Vec<usize> = (0..count)
        .filter(|part| {
            selected.contains(format!("/upstream/{index}/parts/{part}/filename").as_str())
        })
        .collect();
    if let Err(part) = mask_generated_filenames(&mut left_parts, &mut right_parts, &relaxed) {
        return Err(Difference {
            pointer: format!("/upstream/{index}/parts/{part}/filename"),
            message: GENERATED_FILENAMES_DIFFER.to_owned(),
        });
    }
    // two decoded captures compare part by part, so only their random boundaries may differ
    let Some(pointer) = first_part_difference(&left_parts, &right_parts) else {
        return Ok(());
    };
    Err(Difference {
        pointer: format!("/upstream/{index}{pointer}"),
        message: BODIES_DIFFER.to_owned(),
    })
}
// a selected body field is removed from both JSON captures through the response comparison's pointer code
fn compare_captured_body(
    index: usize,
    left: &ProviderRequest,
    right: &ProviderRequest,
    selected: &BTreeSet<&str>,
) -> Result<(), Difference> {
    if captured_bodies_equal(index, left, right, selected) {
        return Ok(());
    }
    Err(Difference {
        pointer: format!("/upstream/{index}/body"),
        message: BODIES_DIFFER.to_owned(),
    })
}
fn captured_bodies_equal(
    index: usize,
    left: &ProviderRequest,
    right: &ProviderRequest,
    selected: &BTreeSet<&str>,
) -> bool {
    if left.body == right.body {
        return true;
    }
    if let (Some(left_fields), Some(right_fields)) = (form_fields(left), form_fields(right)) {
        return left_fields == right_fields;
    }
    let base = format!("/upstream/{index}/body");
    let ignored: Vec<&str> = selected
        .iter()
        .copied()
        .filter_map(|pointer| pointer.strip_prefix(base.as_str()))
        .filter(|remainder| remainder.starts_with('/'))
        .collect();
    if ignored.is_empty() || !json_body(left) || !json_body(right) {
        return false;
    }
    let (mut left_value, mut right_value) = (left.body.clone(), right.body.clone());
    for json_pointer in ignored {
        remove_pointer(&mut left_value, json_pointer);
        remove_pointer(&mut right_value, json_pointer);
    }
    left_value == right_value
}

type FormField<'body> = (Cow<'body, str>, Cow<'body, str>);

fn form_fields(request: &ProviderRequest) -> Option<Vec<FormField<'_>>> {
    let content_type = request.headers.get("content-type")?;
    let media_type = content_type.split(';').next()?.trim_ascii();
    if !media_type.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
        return None;
    }
    Request::decode_form_fields(request.body.as_str()?.as_bytes())
}

impl Request {
    #[must_use]
    pub fn decode_form_fields(body: &[u8]) -> Option<Vec<FormField<'_>>> {
        // The form parser's UTF-8 replacement could make distinct credentials compare equal.
        percent_decode(body).decode_utf8().ok()?;
        let mut fields: Vec<_> = form_urlencoded::parse(body).collect();
        // Servers can use the first value of a repeated name, so keep those values in order.
        fields.sort_by(|left, right| left.0.cmp(&right.0));
        Some(fields)
    }
}

// capture_request keeps raw bodies as bytes and a body it cannot parse as a JSON string
fn json_body(request: &ProviderRequest) -> bool {
    let raw = request.headers.get("content-type").is_some_and(|value| {
        value.starts_with("multipart/form-data") || value.starts_with("application/octet-stream")
    });
    !raw && !matches!(&request.body, Value::String(_))
}
