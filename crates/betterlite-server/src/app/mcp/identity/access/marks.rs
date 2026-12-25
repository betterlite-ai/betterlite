mod tests;

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use betterlite_mcp::ceilings::live::AdmissionMarkReads;
use betterlite_mcp::ceilings::reads::AdmissionMarks;

// the marks B4673's admission and B4671's delegated subject leave inside the resolved key
pub struct ResolvedMarks;

impl AdmissionMarkReads for ResolvedMarks {
    fn admission_marks(&self, auth: &UserAPIKeyAuth) -> AdmissionMarks {
        AdmissionMarks {
            admitted_user_subject: key_identity(auth).mcp_admitted_user_subject,
            explicit_grants_only: source_identity(auth).mcp_explicit_grants_only,
        }
    }
}
