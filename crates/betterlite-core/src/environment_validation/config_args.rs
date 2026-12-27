use std::io::ErrorKind;
use std::path::Path;

use betterlite_config::sections::includes;
use indexmap::IndexMap;
use serde_json::value::RawValue;

use super::error::EnvironmentValidationError;

// LiteLLM reads any size; a config file past this is refused so a bad path cannot fill memory.
pub const MAX_CONFIG_BYTES: u64 = includes::MAX_CONFIG_BYTES;

pub fn read_config_args(
    config_path: &Path,
) -> Result<IndexMap<String, Box<RawValue>>, EnvironmentValidationError> {
    let mut remaining = MAX_CONFIG_BYTES;
    let bytes = includes::read_config_bytes(config_path, &mut remaining).map_err(|source| {
        let path = config_path.to_path_buf();
        if source.kind() == ErrorKind::FileTooLarge {
            EnvironmentValidationError::ConfigTooLarge {
                path,
                limit: MAX_CONFIG_BYTES,
            }
        } else {
            EnvironmentValidationError::ReadConfig { path, source }
        }
    })?;
    serde_json::from_slice(&bytes).map_err(|source| EnvironmentValidationError::ParseConfig {
        path: config_path.to_path_buf(),
        source,
    })
}
