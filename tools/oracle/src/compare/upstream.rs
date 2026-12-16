use std::collections::BTreeSet;

use serde_json::Value;

use super::multipart::{
    captured_parts, first_part_difference, mask_generated_filenames, masked_boundary,
};
use crate::case::Compare;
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
            if left_part.filename.is_some() || right_part.filename.is_some() {
                rendered.insert(format!("/upstream/{index}/parts/{part}/metadata/filename"));
            }
            if left_part.content_type.is_some() || right_part.content_type.is_some() {
                rendered.insert(format!(
                    "/upstream/{index}/parts/{part}/metadata/content_type"
                ));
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
    for (part, (left_part, right_part)) in left_parts.iter_mut().zip(&mut right_parts).enumerate() {
        if selected.contains(format!("/upstream/{index}/parts/{part}/metadata/filename").as_str()) {
            left_part.filename = None;
            right_part.filename = None;
        }
        if selected
            .contains(format!("/upstream/{index}/parts/{part}/metadata/content_type").as_str())
        {
            left_part.content_type = None;
            right_part.content_type = None;
        }
    }
    left_parts.sort_by(|left_part, right_part| left_part.name.cmp(&right_part.name));
    right_parts.sort_by(|left_part, right_part| left_part.name.cmp(&right_part.name));
    // Multipart field order is transport detail; preserve duplicate-name order while comparing fields.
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
    let base = format!("/upstream/{index}/body");
    let ignored: Vec<&str> = selected
        .iter()
        .copied()
        .filter_map(|pointer| pointer.strip_prefix(base.as_str()))
        .filter(|remainder| remainder.starts_with('/'))
        .collect();
    if ignored.is_empty() || !json_body(left) || !json_body(right) {
        return left.body == right.body;
    }
    let (mut left_value, mut right_value) = (left.body.clone(), right.body.clone());
    for json_pointer in ignored {
        remove_pointer(&mut left_value, json_pointer);
        remove_pointer(&mut right_value, json_pointer);
    }
    left_value == right_value
}
// capture_request keeps raw bodies as bytes and a body it cannot parse as a JSON string
fn json_body(request: &ProviderRequest) -> bool {
    let raw = request.headers.get("content-type").is_some_and(|value| {
        value.starts_with("multipart/form-data") || value.starts_with("application/octet-stream")
    });
    !raw && !matches!(&request.body, Value::String(_))
}
