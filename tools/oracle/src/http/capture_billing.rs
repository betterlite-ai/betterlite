use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use crate::OracleError;
use crate::case::Case;
use crate::process::release_fixture::RELEASE_FIXTURE_KEY;

mod tests;

// the case-level selector that swaps the OpenAI bill transport for a scripted one
pub(crate) const FIXTURE_KEY: &str = "capture_billing_fixture";
pub(crate) const STARTUP_HOOKS_VARIABLE: &str = "LITELLM_WORKER_STARTUP_HOOKS";
pub(crate) const PYTHON_PATH_VARIABLE: &str = "PYTHONPATH";
pub(crate) const MODE_VARIABLE: &str = "CAPTURE_BILLING_FIXTURE";
pub(crate) const ADMIN_KEY_VARIABLE: &str = "OPENAI_ADMIN_KEY";
pub(crate) const STARTUP_HOOK: &str = "startup:install_capture_billing";
pub(crate) const ADMIN_KEY: &str = "oracle-admin";
pub(crate) const FIXTURE_DIRECTORY: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/capture-billing");
const NATIVE_CONFLICT: &str =
    "capture_billing_fixture cannot be combined with native_feature_eligibility";
const RELEASE_CONFLICT: &str =
    "capture_billing_fixture cannot be combined with latest_release_fixture";
const CONFIG_CONFLICT: &str =
    "capture_billing_fixture cannot be combined with a config that sets OPENAI_ADMIN_KEY";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CaptureBillingFixture {
    Success,
    ZeroBill,
    ProviderFailure,
}

impl CaptureBillingFixture {
    pub(crate) fn apply(self, case: &mut Case) {
        case.env
            .insert(STARTUP_HOOKS_VARIABLE.to_owned(), STARTUP_HOOK.to_owned());
        case.env.insert(
            PYTHON_PATH_VARIABLE.to_owned(),
            FIXTURE_DIRECTORY.to_owned(),
        );
        case.env
            .insert(MODE_VARIABLE.to_owned(), self.mode().to_owned());
        case.env
            .insert(ADMIN_KEY_VARIABLE.to_owned(), ADMIN_KEY.to_owned());
    }

    const fn mode(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::ZeroBill => "zero_bill",
            Self::ProviderFailure => "provider_failure",
        }
    }
}

pub(crate) enum PreparedCaptureBillingCase<'text> {
    Plain(&'text str),
    Fixture {
        text: String,
        fixture: CaptureBillingFixture,
    },
}

impl PreparedCaptureBillingCase<'_> {
    pub(crate) const fn text(&self) -> &str {
        match self {
            Self::Plain(text) => text,
            Self::Fixture { text, .. } => text.as_str(),
        }
    }

    pub(crate) const fn fixture(&self) -> Option<CaptureBillingFixture> {
        match self {
            Self::Plain(_) => None,
            Self::Fixture { fixture, .. } => Some(*fixture),
        }
    }
}

#[derive(Deserialize)]
struct FixtureHost {
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    native_feature_eligibility: bool,
    #[serde(default)]
    config: String,
}

pub(crate) fn prepare<'text>(
    path: &Path,
    text: &'text str,
) -> Result<PreparedCaptureBillingCase<'text>, OracleError> {
    if !text.contains(FIXTURE_KEY) {
        return Ok(PreparedCaptureBillingCase::Plain(text));
    }
    let mut document: Value =
        serde_saphyr::from_str(text).map_err(|source| OracleError::CaseParse {
            path: path.to_owned(),
            source: Box::new(source),
        })?;
    let Some(object) = document.as_object_mut() else {
        return Ok(PreparedCaptureBillingCase::Plain(text));
    };
    let Some(value) = object.remove(FIXTURE_KEY) else {
        return Ok(PreparedCaptureBillingCase::Plain(text));
    };
    if object.contains_key(RELEASE_FIXTURE_KEY) {
        return Err(invalid(path, RELEASE_CONFLICT));
    }
    let fixture: CaptureBillingFixture = serde_json::from_value(value)
        .map_err(|source| invalid(path, &format!("{FIXTURE_KEY}: {source}")))?;
    let host: FixtureHost = serde_json::from_value(document.clone()).map_err(|source| {
        invalid(
            path,
            &format!("the case around {FIXTURE_KEY} does not read: {source}"),
        )
    })?;
    validate(path, &host)?;
    let serialized = serde_json::to_string(&document).map_err(OracleError::Json)?;
    Ok(PreparedCaptureBillingCase::Fixture {
        text: serialized,
        fixture,
    })
}

fn validate(path: &Path, host: &FixtureHost) -> Result<(), OracleError> {
    if host.native_feature_eligibility {
        return Err(invalid(path, NATIVE_CONFLICT));
    }
    for variable in [
        STARTUP_HOOKS_VARIABLE,
        PYTHON_PATH_VARIABLE,
        MODE_VARIABLE,
        ADMIN_KEY_VARIABLE,
    ] {
        if host.env.contains_key(variable) {
            return Err(invalid(
                path,
                &format!("{FIXTURE_KEY} cannot be combined with env {variable}"),
            ));
        }
    }
    if host.config.contains(ADMIN_KEY_VARIABLE) {
        return Err(invalid(path, CONFIG_CONFLICT));
    }
    Ok(())
}

fn invalid(path: &Path, message: &str) -> OracleError {
    OracleError::CaseInvalid {
        path: path.to_owned(),
        message: message.to_owned(),
    }
}
