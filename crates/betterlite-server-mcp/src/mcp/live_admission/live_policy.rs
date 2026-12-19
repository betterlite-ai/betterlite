use super::{AdmissionRejection, GateFailure, INVALID_CREDENTIAL_DETAIL};
mod tests;

#[must_use]
pub fn map_gate_failure<K, G>(failure: GateFailure<G>) -> AdmissionRejection<K, G> {
    match failure {
        GateFailure::Rejected(error) => AdmissionRejection::Gate(error),
        GateFailure::BudgetExceeded { status, message } => AdmissionRejection::Http {
            status,
            detail: message,
        },
        GateFailure::DatabaseUnavailable { message } => AdmissionRejection::Http {
            status: 503,
            detail: message,
        },
        GateFailure::Unclassified => AdmissionRejection::Http {
            status: 401,
            detail: INVALID_CREDENTIAL_DETAIL.to_owned(),
        },
    }
}
