use crate::websocket_oracle::WebSocketCase;
use std::collections::BTreeMap;
use std::path::Path;

use betterlite_postgres_fixture::seed::DatabaseFixture;
use serde::Deserialize;

use super::{Case, Compare, Request, mark_compare_self_check, validate_contracts};
use crate::OracleError;
use crate::routing_scenarios;
use betterlite_oracle_runner::case::UpstreamAnswer;
use betterlite_oracle_runner::case::helper::HelperCase;
use betterlite_oracle_runner::multipart_oracle::request::encode_answer_body;

// A scenario case carries its own fields so plain Case literals never gain an unused step field.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScenarioCase {
    pub(crate) name: String,
    pub(crate) config: String,
    pub(crate) env: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) native_feature_eligibility: bool,
    pub(crate) upstream: Vec<UpstreamAnswer>,
    pub(crate) scenario: routing_scenarios::Scenario,
    #[serde(default)]
    #[serde(alias = "database_fixture")]
    pub(crate) database: Option<DatabaseFixture>,
}

impl ScenarioCase {
    fn common(&self) -> CommonFields<'_> {
        CommonFields {
            name: &self.name,
            config: &self.config,
            env: &self.env,
            native_feature_eligibility: self.native_feature_eligibility,
            database: self.database.as_ref(),
            upstream: &self.upstream,
        }
    }

    pub(crate) fn with_self_check(&self, self_check: bool) -> Self {
        let mut owned = self.clone();
        for step in &mut owned.scenario.steps {
            mark_step_self_check(step, self_check);
        }
        owned
    }

    // Bridges to Case only where out-of-scope code (artifacts::prepare/write) requires the concrete type.
    pub(crate) fn as_case(&self) -> Case {
        Case {
            name: self.name.clone(),
            config: self.config.clone(),
            config_files: BTreeMap::new(),
            files: BTreeMap::new(),
            env: self.env.clone(),
            native_feature_eligibility: self.native_feature_eligibility,
            request: Box::new(Request::default()),
            upstream: self.upstream.clone(),
            upstream_barrier: 0,
            compare: Box::new(Compare::default()),
            steps: None,
            database: self.database.clone(),
        }
    }
}

fn mark_step_self_check(step: &mut routing_scenarios::ScenarioStep, self_check: bool) {
    match step {
        routing_scenarios::ScenarioStep::Http(http_step) => {
            mark_compare_self_check(&mut http_step.compare, self_check);
        }
        routing_scenarios::ScenarioStep::Concurrent(concurrent) => {
            for request in &mut concurrent.requests {
                mark_compare_self_check(&mut request.compare, self_check);
            }
        }
        routing_scenarios::ScenarioStep::Join(_join) => {}
    }
}

#[derive(Debug, Clone)]
pub(crate) enum LoadedCase {
    Http(Case),
    Scenario(ScenarioCase),
    Helper(HelperCase),
    WebSocket(Box<WebSocketCase>),
}

pub(super) fn validate_scenario_case(path: &Path, case: &ScenarioCase) -> Result<(), OracleError> {
    validate_common(path, &case.common())?;
    for step in routing_scenarios::compare::flatten(&case.scenario) {
        validate_contracts(path, &step.compare)?;
    }
    routing_scenarios::validate_in_case(path, &case.scenario)
}

pub(super) struct CommonFields<'input> {
    pub(super) name: &'input str,
    pub(super) config: &'input str,
    pub(super) env: &'input BTreeMap<String, String>,
    pub(super) native_feature_eligibility: bool,
    pub(super) database: Option<&'input DatabaseFixture>,
    pub(super) upstream: &'input [UpstreamAnswer],
}

pub(super) fn validate_common(path: &Path, fields: &CommonFields<'_>) -> Result<(), OracleError> {
    let invalid = |message: &str| OracleError::CaseInvalid {
        path: path.to_owned(),
        message: message.to_owned(),
    };
    if fields.name.is_empty() || fields.config.is_empty() {
        return Err(invalid("name and config cannot be empty"));
    }
    if fields.env.contains_key("LITELLM_LICENSE") {
        return Err(invalid("env cannot set LITELLM_LICENSE"));
    }
    if fields.env.contains_key("LITELLM_WORKER_STARTUP_HOOKS") {
        return Err(invalid("env cannot set LITELLM_WORKER_STARTUP_HOOKS"));
    }
    if fields.native_feature_eligibility && fields.env.contains_key("PYTHONPATH") {
        return Err(invalid("env cannot set PYTHONPATH on an eligible case"));
    }
    if super::config_inspection::requests_license(path, fields.config)? {
        return Err(invalid(
            "config cannot set general_settings.litellm_license or environment_variables.LITELLM_LICENSE",
        ));
    }
    if let Some(fixture) = fields.database {
        fixture
            .seed
            .validate()
            .map_err(|source| OracleError::HttpCaseFixture { source })?;
    }
    for answer in fields.upstream {
        if answer.body.is_some() == answer.events.is_some() {
            return Err(invalid(
                "each upstream answer must contain exactly one of body or events",
            ));
        }
        encode_answer_body(answer).map_err(OracleError::Multipart)?;
    }
    Ok(())
}
