use std::path::{Path, PathBuf};

use crate::OracleError;
use crate::case::Case;
use crate::config_include_fixtures;

const LITELLM_DIRECTORY: &str = "litellm-files";
const BETTERLITE_DIRECTORY: &str = "betterlite-files";

pub(super) struct GatewayFiles {
    pub(super) litellm: PathBuf,
    pub(super) betterlite: PathBuf,
}

// LiteLLM runs from tools/oracle/litellm and betterlite from the repository root, so each gets an absolute tree
pub(super) fn write(
    group_dir: &Path,
    case: &Case,
    upstream: &str,
) -> Result<GatewayFiles, OracleError> {
    let litellm = group_dir.join(LITELLM_DIRECTORY);
    let betterlite = group_dir.join(BETTERLITE_DIRECTORY);
    config_include_fixtures::write_tree(&litellm, &case.files, upstream)?;
    config_include_fixtures::write_tree(&betterlite, &case.files, upstream)?;
    Ok(GatewayFiles {
        litellm,
        betterlite,
    })
}

mod tests;
