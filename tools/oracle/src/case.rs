use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str;

use crate::OracleError;
use crate::config_include_fixtures::{self, FixtureTree};
use crate::helpers::GROUPS;
use crate::websocket_oracle::{
    OracleLimits,
    decode::{FilesystemFixtures, decode_ws_case},
};
use betterlite_oracle_runner::case::helper::{check_helper_calls, parse_helper_case};
use betterlite_oracle_runner::case::{
    BodyKind, Ignore, RequestBody, UpstreamAnswer, validate_ignores,
};
use betterlite_postgres_fixture::seed::DatabaseFixture;
use serde::Deserialize;
use serde_json::Value;

use crate::http::capture_billing;
use crate::oracle_comparison_contracts::{self, Contracts, ExpectedDifference, NumericRule};
use crate::process::release_fixture;
use betterlite_oracle_runner::multipart_oracle::error::MultipartError;
use betterlite_oracle_runner::multipart_oracle::request::decode_request_body;
use serde::de::IgnoredAny;

pub mod browser_flow;
mod config_inspection;
mod group;
mod load;
pub mod saml_assertion;

pub(crate) use group::{LoadedCase, ScenarioCase};
pub(crate) use load::{
    load_cases, load_http_scenario_cases, load_probe_cases, load_sdk_http_cases,
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub(crate) name: String,
    pub(crate) config: String,
    #[serde(default)]
    pub(crate) config_files: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) files: BTreeMap<String, String>,
    pub(crate) env: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) native_feature_eligibility: bool,
    #[serde(default)]
    pub(crate) request: Box<Request>,
    pub(crate) upstream: Vec<UpstreamAnswer>,
    // the first N provider calls wait at the mock until all N arrive, for calls one request sends side by side
    #[serde(default)]
    pub(crate) upstream_barrier: usize,
    #[serde(default)]
    pub(crate) compare: Box<Compare>,
    #[serde(default)]
    pub(crate) steps: Option<Vec<browser_flow::Step>>,
    #[serde(default)]
    #[serde(alias = "database_fixture")]
    pub(crate) database: Option<DatabaseFixture>,
}

pub type HttpCase = Case;

impl Case {
    pub(crate) fn with_self_check(&self, self_check: bool) -> Self {
        let mut owned = self.clone();
        mark_compare_self_check(&mut owned.compare, self_check);
        if let Some(steps) = &mut owned.steps {
            for step in steps {
                mark_compare_self_check(&mut step.compare, self_check);
            }
        }
        owned
    }

    fn common(&self) -> group::CommonFields<'_> {
        group::CommonFields {
            name: &self.name,
            config: &self.config,
            env: &self.env,
            native_feature_eligibility: self.native_feature_eligibility,
            database: self.database.as_ref(),
            upstream: &self.upstream,
        }
    }
}

#[derive(Deserialize)]
struct CaseKind {
    kind: Option<String>,
    scenario: Option<IgnoredAny>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: Value,
    #[serde(default)]
    pub(crate) body_kind: BodyKind,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(from = "CompareWire")]
pub(crate) struct Compare {
    pub(crate) headers: Vec<String>,
    pub(crate) headers_present: Vec<String>,
    pub(crate) upstream_headers: Vec<String>,
    pub(crate) ignore: Vec<Ignore>,
    // one pointer keeps a scenario step under the enum variant size lint
    pub(crate) contracts: Option<Box<Contracts>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompareWire {
    headers: Vec<String>,
    headers_present: Vec<String>,
    upstream_headers: Vec<String>,
    ignore: Vec<Ignore>,
    #[serde(default)]
    numeric: Vec<NumericRule>,
    #[serde(default)]
    expected_difference: Vec<ExpectedDifference>,
}

impl From<CompareWire> for Compare {
    fn from(wire: CompareWire) -> Self {
        let declared = !wire.numeric.is_empty() || !wire.expected_difference.is_empty();
        let contracts = declared.then(|| {
            Box::new(Contracts {
                numeric: wire.numeric,
                expected_difference: wire.expected_difference,
                self_check: false,
            })
        });
        Self {
            headers: wire.headers,
            headers_present: wire.headers_present,
            upstream_headers: wire.upstream_headers,
            ignore: wire.ignore,
            contracts,
        }
    }
}

pub(crate) fn mark_compare_self_check(compare: &mut Compare, self_check: bool) {
    if let Some(contracts) = compare.contracts.as_mut() {
        contracts.self_check = self_check;
    }
}

pub(crate) fn parse_case(path: &Path, text: &str) -> Result<LoadedCase, OracleError> {
    let parse_error = |source: serde_saphyr::Error| OracleError::CaseParse {
        path: path.to_owned(),
        source: Box::new(source),
    };
    // the case says what it is, so its folder never decides
    let probe: CaseKind = serde_saphyr::from_str(text).map_err(parse_error)?;
    if probe.kind.as_deref() == Some("websocket") {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/websocket-oracle");
        let fixtures = FilesystemFixtures { root };
        let case = decode_ws_case(text.as_bytes(), &OracleLimits::default(), &fixtures).map_err(
            |source| OracleError::WebSocketCase {
                path: path.to_owned(),
                source,
            },
        )?;
        return Ok(LoadedCase::WebSocket(Box::new(case)));
    }
    if probe.kind.is_some() {
        let case = parse_helper_case(path, text)?;
        check_helper_calls(path, &case, &GROUPS)?;
        return Ok(LoadedCase::Helper(case));
    }
    if probe.scenario.is_some() {
        let case: ScenarioCase = serde_saphyr::from_str(text).map_err(parse_error)?;
        group::validate_scenario_case(path, &case)?;
        return Ok(LoadedCase::Scenario(case));
    }
    let case = decode_case(path, text.as_bytes())?;
    Ok(LoadedCase::Http(case))
}

pub fn decode_http_body(bytes: &[u8]) -> Result<RequestBody, MultipartError> {
    let text = str::from_utf8(bytes).map_err(MultipartError::RequestUtf8)?;
    let request: Request = serde_saphyr::from_str(text)
        .map_err(|source| MultipartError::RequestSpecification(Box::new(source)))?;
    decode_request_body(&request.body, request.body_kind)
}

pub fn decode_case(path: &Path, bytes: &[u8]) -> Result<HttpCase, OracleError> {
    let text = str::from_utf8(bytes).map_err(|source| OracleError::CaseUtf8 { source })?;
    let billing = capture_billing::prepare(path, text)?;
    let prepared = release_fixture::prepare(path, billing.text())?;
    let mut case: Case = load::parse_case_text(path, prepared.text())?;
    validate(path, &case)?;
    if let Some(fixture) = prepared.fixture() {
        fixture.apply(&mut case);
    }
    if let Some(fixture) = billing.fixture() {
        fixture.apply(&mut case);
    }
    Ok(case)
}

pub(crate) fn validate(path: &Path, case: &Case) -> Result<(), OracleError> {
    let invalid = |message: String| OracleError::CaseInvalid {
        path: path.to_owned(),
        message,
    };
    group::validate_common(path, &case.common())?;
    config_include_fixtures::validate(FixtureTree::Config, &case.config_files)
        .map_err(|source| invalid(source.to_string()))?;
    config_include_fixtures::validate(FixtureTree::Files, &case.files)
        .map_err(|source| invalid(source.to_string()))?;
    if case.upstream_barrier == 1 || case.upstream_barrier > case.upstream.len() {
        return Err(invalid(
            "upstream_barrier holds two or more of the case's upstream answers".to_owned(),
        ));
    }
    if case.files.is_empty() && case.env.values().any(|value| value.contains("{{files}}")) {
        return Err(invalid(
            "env names {{files}} but the case declares no files".to_owned(),
        ));
    }
    for (destination, document) in &case.config_files {
        if config_inspection::requests_license(path, document)? {
            let license = config_include_fixtures::FixtureTreeError::License {
                destination: destination.clone(),
            };
            return Err(invalid(license.to_string()));
        }
    }
    validate_request_or_steps(path, case)
}

// Serde defaults the unused side of request/compare or steps, so emptiness stands in for absence.
fn validate_request_or_steps(path: &Path, case: &Case) -> Result<(), OracleError> {
    let invalid = |message: &str| OracleError::CaseInvalid {
        path: path.to_owned(),
        message: message.to_owned(),
    };
    let plain_request_unset =
        *case.request == Request::default() && *case.compare == Compare::default();
    if let Some(steps) = &case.steps {
        if !plain_request_unset {
            return Err(invalid("a case cannot set both request/compare and steps"));
        }
        return browser_flow::validate_steps(path, steps);
    }
    if case.request.path.is_empty() {
        return Err(invalid("request.path cannot be empty"));
    }
    decode_request_body(&case.request.body, case.request.body_kind)
        .map_err(OracleError::Multipart)?;
    validate_ignores(path, &case.compare.ignore)?;
    validate_contracts(path, &case.compare)
}

pub(crate) fn validate_contracts(path: &Path, compare: &Compare) -> Result<(), OracleError> {
    let Some(contracts) = compare.contracts.as_deref() else {
        return Ok(());
    };
    let outcome =
        oracle_comparison_contracts::validate(&contracts.numeric, &contracts.expected_difference);
    outcome.map_err(|error| OracleError::CaseInvalid {
        path: path.to_owned(),
        message: error.to_string(),
    })
}
