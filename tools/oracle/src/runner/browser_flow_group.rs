use std::collections::BTreeMap;
use std::path::Path;

use super::native_feature_eligibility;
use crate::OracleError;
use crate::artifacts;
use crate::case::Case;
use crate::case::Compare;
use crate::case::browser_flow::Step;
use crate::compare;
use crate::http::Response;
use betterlite_oracle_runner::compare::Difference;
use betterlite_oracle_runner::mock::ProviderRequest;

#[derive(Clone, Copy)]
pub(crate) struct StepsCompareInput<'input> {
    pub(crate) root: &'input Path,
    pub(crate) case: &'input Case,
    pub(crate) steps: &'input [Step],
    pub(crate) first: &'input [Response],
    pub(crate) second: &'input [Response],
    pub(crate) first_requests: &'input [ProviderRequest],
    pub(crate) second_requests: &'input [ProviderRequest],
    pub(crate) first_log: &'input Path,
    pub(crate) second_log: &'input Path,
}

// The transcript compares once more through compare::compare with a sentinel response pair.
pub(crate) fn compare_case_steps(
    input: StepsCompareInput<'_>,
) -> Result<Option<Difference>, OracleError> {
    let result = compare_steps(input.steps, input.first, input.second).and_then(|()| {
        compare_transcript(input.steps, input.first_requests, input.second_requests)
    });
    let last = input.steps.len().saturating_sub(1);
    let first_last = input
        .first
        .get(last)
        .ok_or(OracleError::MissingCapture(last))?;
    let second_last = input
        .second
        .get(last)
        .ok_or(OracleError::MissingCapture(last))?;
    let artifact_directory = artifacts::write(artifacts::ArtifactInput {
        root: input.root,
        case: input.case,
        first: first_last,
        second: second_last,
        first_requests: input.first_requests,
        second_requests: input.second_requests,
        first_log: input.first_log,
        second_log: input.second_log,
        result: result.as_ref().err(),
    })?;
    native_feature_eligibility::write_marker(
        &artifact_directory,
        input.case.native_feature_eligibility,
    )?;
    Ok(result.err())
}

pub(crate) fn compare_steps(
    steps: &[Step],
    first: &[Response],
    second: &[Response],
) -> Result<(), Difference> {
    for (index, step) in steps.iter().enumerate() {
        let missing = || Difference {
            message: "a step's response was not captured".to_owned(),
            pointer: format!("/steps/{index}"),
        };
        let left = first.get(index).ok_or_else(missing)?;
        let right = second.get(index).ok_or_else(missing)?;
        // an /upstream/ selector counts the requests of the whole transcript, so compare_transcript applies it
        let response_compare = Compare {
            ignore: step
                .compare
                .ignore
                .iter()
                .filter(|ignored| !ignored.pointer.starts_with("/upstream/"))
                .cloned()
                .collect(),
            ..step.compare.clone()
        };
        compare::compare(left, right, &[], &[], &response_compare).map_err(|difference| {
            Difference {
                message: difference.message,
                pointer: format!("/steps/{index}{}", difference.pointer),
            }
        })?;
    }
    Ok(())
}

pub(crate) fn compare_transcript(
    steps: &[Step],
    first_requests: &[ProviderRequest],
    second_requests: &[ProviderRequest],
) -> Result<(), Difference> {
    let mut upstream_headers = steps
        .iter()
        .flat_map(|step| step.compare.upstream_headers.iter().cloned())
        .collect::<Vec<_>>();
    upstream_headers.sort();
    upstream_headers.dedup();
    let selectors = steps
        .iter()
        .flat_map(|step| &step.compare.ignore)
        .filter(|ignored| ignored.pointer.starts_with("/upstream/"))
        .cloned()
        .collect::<Vec<_>>();
    let sentinel = Response {
        status: 0,
        headers: BTreeMap::new(),
        body: serde_json::Value::Null,
    };
    let transcript_compare = Compare {
        headers: Vec::new(),
        headers_present: Vec::new(),
        upstream_headers,
        ignore: selectors,
        contracts: None,
    };
    compare::compare(
        &sentinel,
        &sentinel,
        first_requests,
        second_requests,
        &transcript_compare,
    )
}
