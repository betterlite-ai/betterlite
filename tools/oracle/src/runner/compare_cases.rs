use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::Path;

use super::{GroupCapture, browser_flow_group, native_feature_eligibility};
use crate::OracleError;
use crate::artifacts;
use crate::case::Case;
use crate::compare;
use crate::http::Response;
use betterlite_oracle_runner::compare::Difference;
use betterlite_oracle_runner::mock::ProviderRequest;
use serde_json::Value;

mod tests;

pub(crate) fn compare_group(
    root: &Path,
    cases: &[Case],
    captures: &GroupCapture,
) -> Result<Vec<bool>, OracleError> {
    let mut outcomes = Vec::with_capacity(cases.len());
    let mut request_offset = 0;
    let mut response_offset = 0;
    for case in cases {
        let difference = compare_one_case(root, case, captures, response_offset, request_offset)?;
        let name = &case.name;
        match &difference {
            None => writeln!(io::stdout().lock(), "PASS {name}").map_err(OracleError::Output)?,
            Some(found) => {
                let slices = case_slices(case, captures, response_offset, request_offset);
                let lines = failure_lines(name, &found.pointer, slices);
                writeln!(io::stdout().lock(), "{}", lines.join("\n"))
                    .map_err(OracleError::Output)?;
            }
        }
        outcomes.push(difference.is_some());
        // A steps-based case contributes one response per step, so the offset stays flat.
        let response_count = case.steps.as_ref().map_or(1, Vec::len);
        response_offset = response_offset.saturating_add(response_count);
        request_offset = request_offset.saturating_add(case.upstream.len());
    }
    Ok(outcomes)
}

// a fix round reads only this output, so a FAIL line also shows what each side answered at the pointer
pub(crate) fn failure_lines(name: &str, pointer: &str, slices: CaseSlices<'_>) -> Vec<String> {
    let (first, second, first_requests, second_requests) = slices;
    let mut lines = vec![format!("FAIL {name}: {pointer}")];
    for (label, responses, requests) in [
        ("litellm", first, first_requests),
        ("betterlite", second, second_requests),
    ] {
        if let Some(value) = answered_at(responses, requests, pointer) {
            lines.push(format!("     {label}: {value}"));
        }
    }
    lines
}

fn answered_at(
    responses: &[Response],
    requests: &[ProviderRequest],
    pointer: &str,
) -> Option<String> {
    let (index, rest) = match pointer
        .strip_prefix("/upstream/")
        .or_else(|| pointer.strip_prefix("/steps/"))
    {
        Some(tail) => {
            let end = tail.find('/').unwrap_or(tail.len());
            (tail.get(..end)?.parse().ok()?, tail.get(end..)?)
        }
        None => (0, pointer),
    };
    let value = if pointer.starts_with("/upstream/") {
        let request = requests.get(index)?;
        if rest.is_empty() {
            Value::from(format!("{} {}", request.method, request.path))
        } else {
            part_value(
                &request.headers,
                &request.body,
                rest,
                rest.strip_prefix("/body"),
            )?
        }
    } else {
        let response = responses.get(index)?;
        if rest == "/status" {
            Value::from(response.status)
        } else {
            part_value(&response.headers, &response.body, rest, Some(rest))?
        }
    };
    Some(value.to_string().chars().take(300).collect())
}

fn part_value(
    headers: &BTreeMap<String, String>,
    body: &Value,
    rest: &str,
    body_pointer: Option<&str>,
) -> Option<Value> {
    match rest.strip_prefix("/headers/") {
        Some(name) => headers.get(name).map(|value| Value::from(value.as_str())),
        None => body.pointer(body_pointer?).cloned(),
    }
}

pub(crate) type CaseSlices<'slices> = (
    &'slices [Response],
    &'slices [Response],
    &'slices [ProviderRequest],
    &'slices [ProviderRequest],
);

// Both proxies answer the same case, so their slices share one offset pair.
fn case_slices<'slices>(
    case: &Case,
    captures: &'slices GroupCapture,
    response_offset: usize,
    request_offset: usize,
) -> CaseSlices<'slices> {
    let response_count = case.steps.as_ref().map_or(1, Vec::len);
    let response_end = response_offset.saturating_add(response_count);
    (
        captures
            .first
            .get(response_offset..response_end)
            .unwrap_or_default(),
        captures
            .second
            .get(response_offset..response_end)
            .unwrap_or_default(),
        captures
            .first_requests
            .get(request_offset..request_offset.saturating_add(case.upstream.len()))
            .unwrap_or_default(),
        captures
            .second_requests
            .get(request_offset..request_offset.saturating_add(case.upstream.len()))
            .unwrap_or_default(),
    )
}

// A steps-based case delegates to browser_flow_group; a single-request case compares directly.
fn compare_one_case(
    root: &Path,
    case: &Case,
    captures: &GroupCapture,
    response_offset: usize,
    request_offset: usize,
) -> Result<Option<Difference>, OracleError> {
    let (first_responses, second_responses, first_requests, second_requests) =
        case_slices(case, captures, response_offset, request_offset);
    if let Some(steps) = &case.steps {
        browser_flow_group::compare_case_steps(browser_flow_group::StepsCompareInput {
            root,
            case,
            steps,
            first: first_responses,
            second: second_responses,
            first_requests,
            second_requests,
            first_log: &captures.first_log,
            second_log: &captures.second_log,
        })
    } else {
        let first = first_responses
            .first()
            .ok_or(OracleError::MissingCapture(response_offset))?;
        let second = second_responses
            .first()
            .ok_or(OracleError::MissingCapture(response_offset))?;
        compare_case(artifacts::ArtifactInput {
            root,
            case,
            first,
            second,
            first_requests,
            second_requests,
            first_log: &captures.first_log,
            second_log: &captures.second_log,
            result: None,
        })
    }
}

fn compare_case(input: artifacts::ArtifactInput<'_>) -> Result<Option<Difference>, OracleError> {
    let result = compare::compare(
        input.first,
        input.second,
        input.first_requests,
        input.second_requests,
        &input.case.compare,
    );
    let artifact_directory = artifacts::write(artifacts::ArtifactInput {
        result: result.as_ref().err(),
        ..input
    })?;
    native_feature_eligibility::write_marker(
        &artifact_directory,
        input.case.native_feature_eligibility,
    )?;
    Ok(result.err())
}
