use serde::Serialize;

use super::run::GuardrailTestResultEntry;

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Passed,
    Unsupported,
    Error,
    Masked,
    Blocked,
}

#[must_use]
pub fn overall_action(results: &[GuardrailTestResultEntry<'_>]) -> Action {
    results
        .iter()
        .fold(Action::Passed, |worst, entry| worst.max(entry.action))
}
