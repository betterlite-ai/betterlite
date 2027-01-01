use std::path::Path;

use serde::Deserialize;

use crate::OracleError;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Until {
    pub(crate) present: Vec<String>,
    pub(crate) timeout_ms: u64,
}

impl Until {
    pub(super) fn validate(&self, path: &Path, index: usize) -> Result<(), OracleError> {
        let invalid = |reason: &str| OracleError::CaseInvalid {
            path: path.to_owned(),
            message: format!("step {index} until.{reason}"),
        };
        if self.present.is_empty() {
            return Err(invalid("present cannot be empty"));
        }
        if self.present.iter().any(|pointer| !pointer.starts_with('/')) {
            return Err(invalid("present pointers must start with /"));
        }
        if !(1..=10_000).contains(&self.timeout_ms) {
            return Err(invalid("timeout_ms must be between 1 and 10000"));
        }
        Ok(())
    }
}
