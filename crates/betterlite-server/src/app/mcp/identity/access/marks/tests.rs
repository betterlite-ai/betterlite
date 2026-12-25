#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::with_explicit_grants_only;
use betterlite_mcp::ceilings::live::AdmissionMarkReads as _;
use betterlite_mcp::ceilings::reads::AdmissionMarks;

use super::ResolvedMarks;

fn plain() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

#[test]
fn a_plain_key_carries_no_admission_marks() {
    assert_eq!(
        ResolvedMarks.admission_marks(&plain()),
        AdmissionMarks::default()
    );
}

// delegated_resource_subject marks the reloaded human as explicit grants only
#[test]
fn the_delegated_subject_mark_is_read_back() {
    let marked = with_explicit_grants_only(plain());
    assert_eq!(
        ResolvedMarks.admission_marks(&marked),
        AdmissionMarks {
            admitted_user_subject: false,
            explicit_grants_only: true,
        }
    );
}
