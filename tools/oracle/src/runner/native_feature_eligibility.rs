use std::collections::BTreeMap;
use std::fs;
use std::io::Error;
use std::path::Path;

use serde::Serialize;

use super::files::GatewayFiles;
use crate::OracleError;
use crate::case::Case;
use crate::http::capture_billing::{PYTHON_PATH_VARIABLE, STARTUP_HOOK, STARTUP_HOOKS_VARIABLE};
use crate::http::saml_idp::driver::{METADATA_MARKER, idp_metadata};

#[derive(Serialize)]
struct ArtifactMarker {
    native_feature_eligibility: bool,
}

// Resolved beside the crate manifest, not the caller's artifact root, so it is cwd-independent.
const FIXTURE_DIRECTORY: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/native-feature-oracle"
);

pub(crate) fn child_environment(
    case: &Case,
    litellm_child: bool,
    upstream: &str,
    files_directory: &Path,
) -> Result<BTreeMap<String, String>, OracleError> {
    let mut environment = expand_environment(case, upstream, files_directory)?;
    if litellm_child && case.native_feature_eligibility {
        environment.insert(
            STARTUP_HOOKS_VARIABLE.to_owned(),
            "startup:set_premium_user".to_owned(),
        );
        environment.insert(
            PYTHON_PATH_VARIABLE.to_owned(),
            FIXTURE_DIRECTORY.to_owned(),
        );
    }
    // Rust uses the mode and credential directly in its recording transport.
    if !litellm_child
        && environment.get(STARTUP_HOOKS_VARIABLE).map(String::as_str) == Some(STARTUP_HOOK)
    {
        environment.remove(STARTUP_HOOKS_VARIABLE);
        environment.remove(PYTHON_PATH_VARIABLE);
    }
    Ok(environment)
}

fn expand_environment(
    case: &Case,
    upstream: &str,
    files_directory: &Path,
) -> Result<BTreeMap<String, String>, OracleError> {
    let files_text = files_directory
        .to_str()
        .ok_or_else(|| OracleError::Filesystem {
            path: files_directory.to_owned(),
            source: Error::other("the files directory is not UTF-8"),
        })?;
    let metadata = if case
        .env
        .values()
        .any(|value| value.contains(METADATA_MARKER))
    {
        idp_metadata().map_err(OracleError::SamlIdpMetadata)?
    } else {
        String::new()
    };
    let environment = case
        .env
        .iter()
        .map(|(name, value)| {
            let upstream_text = value.replace("{{upstream}}", upstream);
            let files_value = upstream_text.replace("{{files}}", files_text);
            (
                name.clone(),
                files_value.replace(METADATA_MARKER, &metadata),
            )
        })
        .collect::<BTreeMap<_, _>>();
    Ok(environment)
}

pub(super) struct GatewayEnvironments {
    pub(super) litellm: BTreeMap<String, String>,
    pub(super) betterlite: BTreeMap<String, String>,
}

// Both pipelines hand each gateway its own environment, one value per files tree.
pub(super) fn gateway_environments(
    case: &Case,
    self_check: bool,
    upstream: &str,
    gateway_files: &GatewayFiles,
) -> Result<GatewayEnvironments, OracleError> {
    let litellm = child_environment(case, true, upstream, &gateway_files.litellm)?;
    let betterlite = child_environment(case, self_check, upstream, &gateway_files.betterlite)?;
    Ok(GatewayEnvironments {
        litellm,
        betterlite,
    })
}

pub(crate) fn write_marker(directory: &Path, eligible: bool) -> Result<(), OracleError> {
    let marker = ArtifactMarker {
        native_feature_eligibility: eligible,
    };
    let marker_path = directory.join("native-feature-eligibility.json");
    let marker_text = serde_json::to_string_pretty(&marker).map_err(OracleError::Json)?;
    fs::write(&marker_path, marker_text).map_err(|source| OracleError::Filesystem {
        path: marker_path,
        source,
    })?;
    Ok(())
}
