use std::iter::repeat;
use std::path::Path;

use serde::Deserialize;

use crate::OracleError;
use crate::case::{Compare, Request};
use betterlite_oracle_runner::case::{Ignore, UpstreamAnswer};
use betterlite_oracle_runner::mock::MAX_BODY;
use betterlite_oracle_runner::multipart_oracle::request::decode_request_body;
use betterlite_oracle_runner::routing_mock_scripts::{Outcome, ScriptedReply, Wait};

pub(crate) mod compare;
pub(crate) mod run;
mod tests;

pub(crate) const MAX_STEPS: usize = 256;
pub(crate) const MAX_CONCURRENT: usize = 32;
// Mirrors http::REQUEST_TIMEOUT (30s) in milliseconds; http.rs is outside this task's scope to edit.
pub(crate) const MAX_DEADLINE_MS: u64 = 30_000;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub(crate) steps: Vec<ScenarioStep>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ScenarioStep {
    Http(HttpStep),
    Concurrent(ConcurrentStep),
    Join(JoinPoint),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HttpStep {
    pub(crate) request: Request,
    #[serde(default)]
    pub(crate) compare: Compare,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConcurrentStep {
    pub(crate) requests: Vec<HttpStep>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JoinPoint {
    #[serde(default = "default_deadline_ms")]
    pub(crate) deadline_ms: u64,
}

impl Default for JoinPoint {
    fn default() -> Self {
        Self {
            deadline_ms: default_deadline_ms(),
        }
    }
}

const fn default_deadline_ms() -> u64 {
    MAX_DEADLINE_MS
}

pub fn parse_scenario(bytes: &[u8]) -> Result<Scenario, OracleError> {
    if bytes.len() > MAX_BODY {
        return Err(OracleError::ScenarioTooLarge { bytes: bytes.len() });
    }
    let scenario = serde_json::from_slice::<Scenario>(bytes).map_err(OracleError::ScenarioParse)?;
    validate(&scenario).map_err(|message| OracleError::ScenarioInvalid { message })?;
    Ok(scenario)
}

pub(crate) fn validate_in_case(path: &Path, scenario: &Scenario) -> Result<(), OracleError> {
    validate(scenario).map_err(|message| OracleError::CaseInvalid {
        path: path.to_owned(),
        message,
    })
}

// Only a concurrent step's parties share a barrier, one per step and keyed by case.
pub(crate) fn upstream_waits(case_name: &str, scenario: &Scenario) -> Vec<Wait> {
    scenario
        .steps
        .iter()
        .enumerate()
        .flat_map(|(index, step)| match step {
            ScenarioStep::Http(_) => vec![Wait::None],
            ScenarioStep::Concurrent(concurrent) => {
                let name = format!("{case_name}-concurrent-{index}");
                vec![Wait::Barrier { name }; concurrent.requests.len()]
            }
            ScenarioStep::Join(_) => Vec::new(),
        })
        .collect()
}

// Provider calls past the client-visible request count (a retry) get no wait of their own.
pub(crate) fn scripted_replies(
    case_name: &str,
    scenario: &Scenario,
    upstream: &[UpstreamAnswer],
) -> Result<Vec<ScriptedReply>, OracleError> {
    let waits = upstream_waits(case_name, scenario);
    if upstream.len() < waits.len() {
        return Err(OracleError::ScenarioUpstreamShort {
            requests: waits.len(),
            upstream: upstream.len(),
        });
    }
    Ok(paired_replies(waits, upstream))
}

// answers past the last wait are served the moment they are asked for
pub(crate) fn paired_replies(waits: Vec<Wait>, upstream: &[UpstreamAnswer]) -> Vec<ScriptedReply> {
    waits
        .into_iter()
        .chain(repeat(Wait::None))
        .zip(upstream.iter().cloned())
        .map(|(wait, answer)| ScriptedReply {
            wait,
            then: Outcome::Answer(answer),
        })
        .collect()
}

fn validate(scenario: &Scenario) -> Result<(), String> {
    if scenario.steps.is_empty() {
        return Err("scenario.steps cannot be empty".to_owned());
    }
    if scenario.steps.len() > MAX_STEPS {
        return Err(format!("scenario.steps cannot exceed {MAX_STEPS}"));
    }
    let mut pending = false;
    for step in &scenario.steps {
        match step {
            ScenarioStep::Http(http_step) => validate_http_step(http_step)?,
            ScenarioStep::Concurrent(concurrent) => {
                if pending {
                    return Err(
                        "a concurrent step cannot start before the previous one joins".to_owned(),
                    );
                }
                validate_concurrent_step(concurrent)?;
                pending = true;
            }
            ScenarioStep::Join(join) => {
                if !pending {
                    return Err("join has no concurrent step to join".to_owned());
                }
                validate_join_point(join)?;
                pending = false;
            }
        }
    }
    if pending {
        return Err("scenario ends with an unjoined concurrent step".to_owned());
    }
    Ok(())
}

fn validate_http_step(step: &HttpStep) -> Result<(), String> {
    if step.request.path.is_empty() {
        return Err("scenario request.path cannot be empty".to_owned());
    }
    decode_request_body(&step.request.body, step.request.body_kind)
        .map_err(|source| source.to_string())?;
    ignores_are_valid(&step.compare.ignore)
}

fn validate_concurrent_step(step: &ConcurrentStep) -> Result<(), String> {
    if step.requests.len() < 2 {
        return Err("concurrent.requests needs at least two requests".to_owned());
    }
    if step.requests.len() > MAX_CONCURRENT {
        return Err(format!(
            "concurrent.requests cannot exceed {MAX_CONCURRENT}"
        ));
    }
    step.requests.iter().try_for_each(validate_http_step)
}

fn validate_join_point(join: &JoinPoint) -> Result<(), String> {
    if (1..=MAX_DEADLINE_MS).contains(&join.deadline_ms) {
        return Ok(());
    }
    Err(format!(
        "join.deadline_ms {} is outside 1 to {MAX_DEADLINE_MS}",
        join.deadline_ms
    ))
}

fn ignores_are_valid(ignores: &[Ignore]) -> Result<(), String> {
    for ignored in ignores {
        if !ignored.pointer.is_empty() && !ignored.pointer.starts_with('/') {
            return Err("compare.ignore pointers must be JSON pointers".to_owned());
        }
        if ignored.why.is_empty() {
            return Err("compare.ignore entries need a why".to_owned());
        }
    }
    Ok(())
}
