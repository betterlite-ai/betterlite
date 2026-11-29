#![cfg(test)]

use crate::saml_provider::verify::SamlVerificationError;

use super::ResponseRejection;

#[test]
fn a_rejection_crosses_the_port_as_the_rejection_it_is() {
    let error = SamlVerificationError::from(ResponseRejection::AssertionExpired);
    assert!(matches!(
        error,
        SamlVerificationError::Rejected(ResponseRejection::AssertionExpired)
    ));
}

#[test]
fn a_rejection_names_its_reason() {
    assert_eq!(
        ResponseRejection::DeprecatedAlgorithm.to_string(),
        "a signature uses a deprecated algorithm"
    );
    assert_ne!(
        ResponseRejection::MissingId.to_string(),
        ResponseRejection::MissingStatus.to_string()
    );
}
