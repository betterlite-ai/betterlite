#![cfg(test)]

use betterlite_config::saml_provider::SamlFlag;
use rstest::rstest;

use crate::saml_provider::idp_metadata::IdpSettings;
use crate::saml_provider::settings::MergedSettings;
use crate::saml_provider::verify::{VerifiedAssertion, VerifiedAttribute, VerifiedResponse};
use crate::saml_signature::checks::SignatureCoverage;
use crate::saml_signature::document::{
    AssertionDocument, AttributeDocument, AuthnStatementDocument, ConditionsDocument,
    ConfirmationDataDocument, IssuerDocument, NameIdDocument, ResponseDocument, StatusDocument,
    SubjectConfirmationDocument,
};
use crate::saml_signature::rejection::ResponseRejection;

use super::verified_response;

const SP_ENTITY_ID: &str = "https://proxy.example.test/sso/saml/metadata";
const IDP_ENTITY_ID: &str = "https://idp.example.test/metadata";
const CALLBACK: &str = "https://proxy.example.test/sso/saml/callback";
const REQUEST_ID: &str = "ONELOGIN_request_1";
const OTHER_AUDIENCE: &str = "https://other.test/metadata";
const NAME_ID_FORMAT: &str = "urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress";
const BEARER: &str = "urn:oasis:names:tc:SAML:2.0:cm:bearer";
const STATUS_SUCCESS: &str = "urn:oasis:names:tc:SAML:2.0:status:Success";
const EXPIRY: i64 = 1_767_229_200;

fn attribute(name: Option<&str>, value: &str) -> AttributeDocument {
    AttributeDocument {
        name: name.map(str::to_owned),
        values: vec![value.to_owned()],
    }
}

fn idp_issuer() -> IssuerDocument {
    IssuerDocument {
        value: Some(IDP_ENTITY_ID.to_owned()),
    }
}

fn success_status() -> StatusDocument {
    StatusDocument {
        count: 1,
        code_count: 1,
        code: Some(STATUS_SUCCESS.to_owned()),
    }
}

fn sample_assertion() -> AssertionDocument {
    AssertionDocument {
        id: Some("_assertion_1".to_owned()),
        issuers: vec![idp_issuer()],
        conditions: vec![ConditionsDocument {
            not_before: None,
            not_on_or_after: None,
            audiences: vec![SP_ENTITY_ID.to_owned(), OTHER_AUDIENCE.to_owned()],
        }],
        authn_statements: vec![AuthnStatementDocument {
            session_not_on_or_after: None,
            session_index: Some("session-1".to_owned()),
        }],
        attribute_statements: 1,
        encrypted_attributes: 0,
        attributes: vec![
            attribute(Some("email"), "alice@example.test"),
            attribute(None, "ignored"),
        ],
        name_ids: vec![NameIdDocument {
            value: Some("alice@example.test".to_owned()),
            format: Some(NAME_ID_FORMAT.to_owned()),
            sp_name_qualifier: None,
        }],
        confirmations: vec![SubjectConfirmationDocument {
            method: Some(BEARER.to_owned()),
            data: Some(ConfirmationDataDocument {
                in_response_to: Some(REQUEST_ID.to_owned()),
                recipient: Some(CALLBACK.to_owned()),
                not_on_or_after: Some("2026-01-01T01:00:00Z".to_owned()),
                not_before: None,
            }),
        }],
    }
}

fn response(assertion: Option<AssertionDocument>) -> ResponseDocument {
    ResponseDocument {
        assertion,
        assertions: 1,
        ..base_response()
    }
}

fn base_response() -> ResponseDocument {
    ResponseDocument {
        id: Some("_response_1".to_owned()),
        version: Some("2.0".to_owned()),
        destination: Some(CALLBACK.to_owned()),
        in_response_to: Some(REQUEST_ID.to_owned()),
        status: success_status(),
        issuers: vec![idp_issuer()],
        assertion: None,
        assertions: 0_usize,
        encrypted_assertions: 0_usize,
        encrypted_ids: 0_usize,
        signatures: Vec::new(),
    }
}

fn base_settings() -> MergedSettings {
    MergedSettings {
        strict: SamlFlag(true),
        sp_entity_id: SP_ENTITY_ID.to_owned(),
        acs_url: CALLBACK.to_owned(),
        name_id_format: NAME_ID_FORMAT.to_owned(),
        want_assertions_signed: SamlFlag(true),
        want_messages_signed: SamlFlag(true),
        authn_requests_signed: SamlFlag(false),
        idp: IdpSettings {
            entity_id: Some(IDP_ENTITY_ID.to_owned()),
            sso_url: Some("https://idp.example.test/sso".to_owned()),
            slo_url: None,
            x509_cert: None,
            x509_cert_multi: None,
            name_id_format: None,
            want_authn_requests_signed: None,
        },
    }
}

fn loose_settings() -> MergedSettings {
    let mut settings = base_settings();
    settings.strict = SamlFlag(false);
    settings
}

fn both_signed() -> SignatureCoverage {
    SignatureCoverage {
        signed_response: true,
        signed_assertion: true,
    }
}

#[test]
fn projects_the_verified_facts() {
    let original = response(Some(sample_assertion()));
    let verified = sample_assertion();
    assert_eq!(
        verified_response(
            &original,
            Some(&verified),
            &base_settings(),
            both_signed(),
            Some(EXPIRY)
        ),
        Ok(VerifiedResponse {
            in_response_to: Some(REQUEST_ID.to_owned()),
            issuer: Some(IDP_ENTITY_ID.to_owned()),
            destination: Some(CALLBACK.to_owned()),
            assertions: vec![VerifiedAssertion {
                assertion_id: Some("_assertion_1".to_owned()),
                subject: Some("alice@example.test".to_owned()),
                name_id_format: Some(NAME_ID_FORMAT.to_owned()),
                session_index: Some("session-1".to_owned()),
                issuer: Some(IDP_ENTITY_ID.to_owned()),
                audience: vec![SP_ENTITY_ID.to_owned(), OTHER_AUDIENCE.to_owned()],
                in_response_to: Some(REQUEST_ID.to_owned()),
                not_on_or_after: Some(EXPIRY),
                attributes: vec![VerifiedAttribute {
                    name: "email".to_owned(),
                    values: vec!["alice@example.test".to_owned()],
                }],
                signed_assertion: true,
                signed_response: true,
            }],
            signed_response: true,
        })
    );
}

#[test]
fn refuses_a_response_without_a_direct_assertion() {
    assert_eq!(
        verified_response(
            &response(None),
            Some(&sample_assertion()),
            &base_settings(),
            both_signed(),
            None
        ),
        Err(ResponseRejection::AssertionNotOnResponse)
    );
}

#[test]
fn refuses_a_response_whose_assertion_was_not_verified() {
    assert_eq!(
        verified_response(
            &response(Some(sample_assertion())),
            None,
            &base_settings(),
            both_signed(),
            None
        ),
        Err(ResponseRejection::AssertionNotVerified)
    );
}

#[test]
fn refuses_an_assertion_with_another_id() {
    let mut verified = sample_assertion();
    verified.id = Some("_other".to_owned());
    assert_eq!(
        verified_response(
            &response(Some(sample_assertion())),
            Some(&verified),
            &base_settings(),
            both_signed(),
            None
        ),
        Err(ResponseRejection::AssertionNotVerified)
    );
}

#[test]
fn refuses_a_repeated_attribute_name() {
    let mut verified = sample_assertion();
    verified.attributes = vec![
        attribute(Some("email"), "alice@example.test"),
        attribute(Some("email"), "mallory@example.test"),
    ];
    assert_eq!(
        verified_response(
            &response(Some(sample_assertion())),
            Some(&verified),
            &base_settings(),
            both_signed(),
            None
        ),
        Err(ResponseRejection::DuplicatedAttributeName)
    );
}

#[test]
fn refuses_a_missing_name_id_in_strict_mode() {
    let mut verified = sample_assertion();
    verified.name_ids = Vec::new();
    assert_eq!(
        verified_response(
            &response(Some(sample_assertion())),
            Some(&verified),
            &base_settings(),
            both_signed(),
            None
        ),
        Err(ResponseRejection::MissingNameId)
    );
}

#[test]
fn refuses_an_empty_name_id_in_strict_mode() {
    let mut empty = sample_assertion();
    empty.name_ids = vec![NameIdDocument {
        value: Some(String::new()),
        format: None,
        sp_name_qualifier: None,
    }];
    assert_eq!(
        verified_response(
            &response(Some(sample_assertion())),
            Some(&empty),
            &base_settings(),
            both_signed(),
            None
        ),
        Err(ResponseRejection::EmptyNameId)
    );
    let mut absent = sample_assertion();
    absent.name_ids = vec![NameIdDocument {
        value: None,
        format: None,
        sp_name_qualifier: None,
    }];
    assert_eq!(
        verified_response(
            &response(Some(sample_assertion())),
            Some(&absent),
            &base_settings(),
            both_signed(),
            None
        ),
        Err(ResponseRejection::EmptyNameId)
    );
}

#[test]
fn refuses_another_sp_name_qualifier_in_strict_mode() {
    let mut verified = sample_assertion();
    verified.name_ids = vec![NameIdDocument {
        value: Some("alice@example.test".to_owned()),
        format: None,
        sp_name_qualifier: Some("https://other.test/metadata".to_owned()),
    }];
    assert_eq!(
        verified_response(
            &response(Some(sample_assertion())),
            Some(&verified),
            &base_settings(),
            both_signed(),
            None
        ),
        Err(ResponseRejection::SpNameQualifierMismatch)
    );
}

#[rstest]
#[case::the_sp_entity_id(Some(SP_ENTITY_ID))]
#[case::an_empty_qualifier(Some(""))]
#[case::no_qualifier(None)]
fn accepts_an_allowed_sp_name_qualifier(#[case] qualifier: Option<&str>) {
    let mut verified = sample_assertion();
    verified.name_ids = vec![NameIdDocument {
        value: Some("alice@example.test".to_owned()),
        format: None,
        sp_name_qualifier: qualifier.map(str::to_owned),
    }];
    let projected = verified_response(
        &response(Some(sample_assertion())),
        Some(&verified),
        &base_settings(),
        both_signed(),
        None,
    )
    .unwrap();
    assert_eq!(
        projected.assertions.first().unwrap().subject.as_deref(),
        Some("alice@example.test")
    );
}

#[test]
fn accepts_a_missing_name_id_outside_strict_mode() {
    let mut verified = sample_assertion();
    verified.name_ids = Vec::new();
    let projected = verified_response(
        &response(Some(sample_assertion())),
        Some(&verified),
        &loose_settings(),
        both_signed(),
        None,
    )
    .unwrap();
    let assertion = projected.assertions.first().unwrap();
    assert_eq!(assertion.subject, None);
    assert_eq!(assertion.name_id_format, None);
}

#[test]
fn keeps_an_empty_name_id_outside_strict_mode() {
    let mut verified = sample_assertion();
    verified.name_ids = vec![NameIdDocument {
        value: Some(String::new()),
        format: Some(String::new()),
        sp_name_qualifier: Some("https://other.test/metadata".to_owned()),
    }];
    let projected = verified_response(
        &response(Some(sample_assertion())),
        Some(&verified),
        &loose_settings(),
        both_signed(),
        None,
    )
    .unwrap();
    let assertion = projected.assertions.first().unwrap();
    assert_eq!(assertion.subject.as_deref(), Some(""));
    assert_eq!(assertion.name_id_format, None);
}

#[test]
fn skips_empty_issuers_on_both_levels() {
    let mut original = response(Some(sample_assertion()));
    original.issuers = vec![
        IssuerDocument {
            value: Some(String::new()),
        },
        IssuerDocument {
            value: Some(IDP_ENTITY_ID.to_owned()),
        },
    ];
    let mut verified = sample_assertion();
    verified.issuers = vec![
        IssuerDocument { value: None },
        IssuerDocument {
            value: Some(IDP_ENTITY_ID.to_owned()),
        },
    ];
    let projected = verified_response(
        &original,
        Some(&verified),
        &base_settings(),
        both_signed(),
        None,
    )
    .unwrap();
    assert_eq!(projected.issuer.as_deref(), Some(IDP_ENTITY_ID));
    assert_eq!(
        projected.assertions.first().unwrap().issuer.as_deref(),
        Some(IDP_ENTITY_ID)
    );
}

#[test]
fn reads_the_first_non_empty_confirmation_request() {
    let mut verified = sample_assertion();
    verified.confirmations = vec![
        SubjectConfirmationDocument {
            method: Some(BEARER.to_owned()),
            data: None,
        },
        SubjectConfirmationDocument {
            method: Some(BEARER.to_owned()),
            data: Some(ConfirmationDataDocument {
                in_response_to: Some(String::new()),
                recipient: None,
                not_on_or_after: None,
                not_before: None,
            }),
        },
        SubjectConfirmationDocument {
            method: Some(BEARER.to_owned()),
            data: Some(ConfirmationDataDocument {
                in_response_to: Some(REQUEST_ID.to_owned()),
                recipient: None,
                not_on_or_after: None,
                not_before: None,
            }),
        },
    ];
    let projected = verified_response(
        &response(Some(sample_assertion())),
        Some(&verified),
        &base_settings(),
        both_signed(),
        None,
    )
    .unwrap();
    assert_eq!(
        projected
            .assertions
            .first()
            .unwrap()
            .in_response_to
            .as_deref(),
        Some(REQUEST_ID)
    );
}

#[test]
fn reads_the_first_session_index() {
    let mut verified = sample_assertion();
    verified.authn_statements = vec![
        AuthnStatementDocument {
            session_not_on_or_after: None,
            session_index: None,
        },
        AuthnStatementDocument {
            session_not_on_or_after: None,
            session_index: Some("session-2".to_owned()),
        },
    ];
    let projected = verified_response(
        &response(Some(sample_assertion())),
        Some(&verified),
        &base_settings(),
        both_signed(),
        None,
    )
    .unwrap();
    assert_eq!(
        projected
            .assertions
            .first()
            .unwrap()
            .session_index
            .as_deref(),
        Some("session-2")
    );
}

#[test]
fn drops_an_empty_name_id_format() {
    let mut verified = sample_assertion();
    verified.name_ids = vec![NameIdDocument {
        value: Some("alice@example.test".to_owned()),
        format: Some(String::new()),
        sp_name_qualifier: None,
    }];
    let projected = verified_response(
        &response(Some(sample_assertion())),
        Some(&verified),
        &base_settings(),
        both_signed(),
        None,
    )
    .unwrap();
    assert_eq!(projected.assertions.first().unwrap().name_id_format, None);
}

#[test]
fn keeps_a_foreign_sp_name_qualifier_outside_strict_mode() {
    let mut verified = sample_assertion();
    verified.name_ids = vec![NameIdDocument {
        value: Some("alice@example.test".to_owned()),
        format: None,
        sp_name_qualifier: Some("https://other.test/metadata".to_owned()),
    }];
    let projected = verified_response(
        &response(Some(sample_assertion())),
        Some(&verified),
        &loose_settings(),
        both_signed(),
        None,
    )
    .unwrap();
    assert_eq!(
        projected.assertions.first().unwrap().subject.as_deref(),
        Some("alice@example.test")
    );
}

#[test]
fn reports_the_signature_coverage() {
    let coverage = SignatureCoverage {
        signed_response: false,
        signed_assertion: true,
    };
    let projected = verified_response(
        &response(Some(sample_assertion())),
        Some(&sample_assertion()),
        &base_settings(),
        coverage,
        None,
    )
    .unwrap();
    assert!(!projected.signed_response);
    let assertion = projected.assertions.first().unwrap();
    assert!(assertion.signed_assertion);
    assert!(!assertion.signed_response);
}
