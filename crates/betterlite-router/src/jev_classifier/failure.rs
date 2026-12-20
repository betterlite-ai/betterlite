use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::service::{ClassifierRequest, failure_outcome};

use super::service::JevClassifierService;
use super::verdict::JevClassification;

// _classifier_failure_outcome over B331's outcome types: the shared ladder, then the Jev packaging
pub(super) fn fallback(
    service: &JevClassifierService,
    request: &ClassifierRequest<'_>,
    signal: Option<&str>,
) -> Result<JevClassification, ClassifierError> {
    let outcome = failure_outcome(service, request, None, signal)?;
    Ok(JevClassification {
        outcome,
        verdict: None,
    })
}
