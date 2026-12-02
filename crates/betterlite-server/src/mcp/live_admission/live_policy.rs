use super::{
    AdmissionGates, AdmissionRejection, AdmissionRequest, AdmittedKeyStore, GateFailure,
    INVALID_CREDENTIAL_DETAIL, LiveAdmission,
};
use betterlite_auth::admitted_key::clear_budget_reservation;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use std::error::Error;
mod tests;

impl<K: AdmittedKeyStore, G: AdmissionGates> LiveAdmission<K, G> {
    pub async fn enforce_live_policy(
        &self,
        admitted: &mut UserAPIKeyAuth,
        request: &AdmissionRequest,
    ) -> Result<(), AdmissionRejection<K::KeyFault, G::Rejection>> {
        clear_budget_reservation(admitted);
        self.gates
            .route_allowed(admitted, request)
            .map_err(map_gate_failure)?;
        self.gates
            .common_checks(admitted, request)
            .await
            .map_err(map_gate_failure)
    }
}

pub fn map_gate_failure<K: Error + 'static, G: Error + 'static>(
    failure: GateFailure<G>,
) -> AdmissionRejection<K, G> {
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
