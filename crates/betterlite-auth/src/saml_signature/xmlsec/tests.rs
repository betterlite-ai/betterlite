#![cfg(test)]

use betterlite_config::saml_provider::SamlFlag;

use crate::saml_provider::idp_metadata::{IdpMetadataError, IdpSettings};
use crate::saml_provider::settings::MergedSettings;
use crate::saml_provider::verify::{
    SamlResponseVerifier as _, SamlVerificationError, VerifiedAssertion, VerifiedAttribute,
    VerifiedResponse, VerifyRequest,
};
use crate::saml_signature::rejection::ResponseRejection;

use super::XmlSignatureVerifier;

const SP_ENTITY_ID: &str = "https://proxy.example.test/sso/saml/metadata";
const IDP_ENTITY_ID: &str = "https://idp.example.test/metadata";
const CALLBACK: &str = "https://proxy.example.test/sso/saml/callback";
const REQUEST_ID: &str = "ONELOGIN_request_1";
const NAME_ID_FORMAT: &str = "urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress";
const NOW: i64 = 1_767_227_400;
const CONFIRMATION_EXPIRY: i64 = 1_767_229_200;

const CERTIFICATE: &str = include_str!("../fixtures/idp-cert.pem");
const SIGNED_ASSERTION: &[u8] = include_bytes!("../fixtures/signed-assertion.xml");
const SIGNED_BOTH: &[u8] = include_bytes!("../fixtures/signed-both.xml");
const SIGNED_RESPONSE: &[u8] = include_bytes!("../fixtures/signed-response.xml");
const SIGNED_SHA1: &[u8] = include_bytes!("../fixtures/signed-sha1.xml");
const SUBJECT_CONFIRMATION_ONLY: &[u8] =
    include_bytes!("../fixtures/subject-confirmation-only.xml");
const UNSIGNED: &[u8] = include_bytes!("../fixtures/unsigned.xml");
const WRONG_KEY: &[u8] = include_bytes!("../fixtures/wrong-key.xml");
const WRONG_AUDIENCE: &[u8] = include_bytes!("../fixtures/wrong-audience.xml");
const WRONG_DESTINATION: &[u8] = include_bytes!("../fixtures/wrong-destination.xml");
const EXPIRED: &[u8] = include_bytes!("../fixtures/expired.xml");
const TAMPERED: &[u8] = include_bytes!("../fixtures/tampered.xml");
const WRAPPED: &[u8] = include_bytes!("../fixtures/wrapped.xml");
const DOCTYPE: &[u8] = include_bytes!("../fixtures/doctype.xml");

fn strict_settings() -> MergedSettings {
    MergedSettings {
        strict: SamlFlag(true),
        sp_entity_id: SP_ENTITY_ID.to_owned(),
        acs_url: CALLBACK.to_owned(),
        name_id_format: NAME_ID_FORMAT.to_owned(),
        want_assertions_signed: SamlFlag(true),
        want_messages_signed: SamlFlag(false),
        authn_requests_signed: SamlFlag(false),
        idp: IdpSettings {
            entity_id: Some(IDP_ENTITY_ID.to_owned()),
            sso_url: Some("https://idp.example.test/sso".to_owned()),
            slo_url: None,
            x509_cert: Some(CERTIFICATE.to_owned()),
            x509_cert_multi: None,
            name_id_format: None,
            want_authn_requests_signed: None,
        },
    }
}

fn loose_settings() -> MergedSettings {
    let mut settings = strict_settings();
    settings.strict = SamlFlag(false);
    settings.want_assertions_signed = SamlFlag(false);
    settings
}

fn settings_without_certificate() -> MergedSettings {
    let mut settings = strict_settings();
    settings.idp.x509_cert = None;
    settings
}

fn expected_assertion() -> VerifiedAssertion {
    VerifiedAssertion {
        assertion_id: Some("_assertion_1".to_owned()),
        subject: Some("alice@example.test".to_owned()),
        name_id_format: Some(NAME_ID_FORMAT.to_owned()),
        session_index: Some("_session".to_owned()),
        issuer: Some(IDP_ENTITY_ID.to_owned()),
        audience: vec![SP_ENTITY_ID.to_owned()],
        in_response_to: Some(REQUEST_ID.to_owned()),
        not_on_or_after: Some(CONFIRMATION_EXPIRY),
        attributes: vec![VerifiedAttribute {
            name: "email".to_owned(),
            values: vec!["alice@example.test".to_owned()],
        }],
        signed_assertion: true,
        signed_response: false,
    }
}

fn expected_response() -> VerifiedResponse {
    VerifiedResponse {
        in_response_to: Some(REQUEST_ID.to_owned()),
        issuer: Some(IDP_ENTITY_ID.to_owned()),
        destination: Some(CALLBACK.to_owned()),
        assertions: vec![expected_assertion()],
        signed_response: false,
    }
}

async fn verify_xml(
    xml: &[u8],
    settings: &MergedSettings,
    request_id: Option<&str>,
) -> Result<VerifiedResponse, SamlVerificationError> {
    let verifier = XmlSignatureVerifier;
    verifier
        .verify(
            &VerifyRequest {
                response_xml: xml,
                expected_request_id: request_id,
            },
            settings,
            NOW,
        )
        .await
}

#[tokio::test]
async fn accepts_a_signed_assertion() {
    let verified = verify_xml(SIGNED_ASSERTION, &strict_settings(), Some(REQUEST_ID))
        .await
        .unwrap();
    assert_eq!(verified, expected_response());
}

#[tokio::test]
async fn accepts_a_response_signed_with_its_assertion() {
    let mut assertion = expected_assertion();
    assertion.signed_response = true;
    let mut expected = expected_response();
    expected.assertions = vec![assertion];
    expected.signed_response = true;
    let verified = verify_xml(SIGNED_BOTH, &strict_settings(), Some(REQUEST_ID))
        .await
        .unwrap();
    assert_eq!(verified, expected);
}

#[tokio::test]
async fn accepts_a_response_only_signature_in_loose_mode() {
    let mut assertion = expected_assertion();
    assertion.signed_assertion = false;
    assertion.signed_response = true;
    assertion.not_on_or_after = None;
    let mut expected = expected_response();
    expected.assertions = vec![assertion];
    expected.signed_response = true;
    let verified = verify_xml(SIGNED_RESPONSE, &loose_settings(), Some(REQUEST_ID))
        .await
        .unwrap();
    assert_eq!(verified, expected);
}

#[tokio::test]
async fn refuses_a_response_only_signature_in_strict_mode() {
    assert!(matches!(
        verify_xml(SIGNED_RESPONSE, &strict_settings(), Some(REQUEST_ID)).await,
        Err(SamlVerificationError::Rejected(
            ResponseRejection::AssertionNotSigned
        ))
    ));
}

#[tokio::test]
async fn accepts_a_response_whose_subject_is_only_confirmed() {
    let mut expected = expected_response();
    expected.in_response_to = None;
    let verified = verify_xml(
        SUBJECT_CONFIRMATION_ONLY,
        &strict_settings(),
        Some(REQUEST_ID),
    )
    .await
    .unwrap();
    assert_eq!(verified, expected);
}

#[tokio::test]
async fn refuses_an_unsigned_response() {
    assert!(matches!(
        verify_xml(UNSIGNED, &strict_settings(), Some(REQUEST_ID)).await,
        Err(SamlVerificationError::Rejected(
            ResponseRejection::AssertionNotSigned
        ))
    ));
    assert!(matches!(
        verify_xml(UNSIGNED, &loose_settings(), Some(REQUEST_ID)).await,
        Err(SamlVerificationError::Rejected(
            ResponseRejection::NoSignature
        ))
    ));
}

#[tokio::test]
async fn refuses_a_response_signed_with_another_key() {
    assert!(matches!(
        verify_xml(WRONG_KEY, &strict_settings(), Some(REQUEST_ID)).await,
        Err(SamlVerificationError::Signature(_))
    ));
}

#[tokio::test]
async fn refuses_a_tampered_response() {
    assert!(matches!(
        verify_xml(TAMPERED, &strict_settings(), Some(REQUEST_ID)).await,
        Err(SamlVerificationError::Signature(_))
    ));
}

#[tokio::test]
async fn refuses_a_response_signed_with_sha1() {
    assert!(matches!(
        verify_xml(SIGNED_SHA1, &strict_settings(), Some(REQUEST_ID)).await,
        Err(SamlVerificationError::Rejected(
            ResponseRejection::DeprecatedAlgorithm
        ))
    ));
}

#[tokio::test]
async fn refuses_a_response_for_another_audience() {
    assert!(matches!(
        verify_xml(WRONG_AUDIENCE, &strict_settings(), Some(REQUEST_ID)).await,
        Err(SamlVerificationError::Rejected(
            ResponseRejection::WrongAudience
        ))
    ));
}

#[tokio::test]
async fn refuses_a_response_for_another_destination() {
    assert!(matches!(
        verify_xml(WRONG_DESTINATION, &strict_settings(), Some(REQUEST_ID)).await,
        Err(SamlVerificationError::Rejected(
            ResponseRejection::WrongDestination
        ))
    ));
}

#[tokio::test]
async fn refuses_an_expired_response() {
    assert!(matches!(
        verify_xml(EXPIRED, &strict_settings(), Some(REQUEST_ID)).await,
        Err(SamlVerificationError::Rejected(
            ResponseRejection::AssertionExpired
        ))
    ));
}

#[tokio::test]
async fn refuses_a_wrapped_response() {
    assert!(matches!(
        verify_xml(WRAPPED, &strict_settings(), Some(REQUEST_ID)).await,
        Err(SamlVerificationError::Rejected(
            ResponseRejection::WrongNumberOfAssertions
        ))
    ));
}

#[tokio::test]
async fn refuses_a_document_type() {
    assert!(matches!(
        verify_xml(DOCTYPE, &strict_settings(), Some(REQUEST_ID)).await,
        Err(SamlVerificationError::Xml(IdpMetadataError::DocumentType))
    ));
}

#[tokio::test]
async fn refuses_a_setup_without_a_signing_certificate() {
    assert!(matches!(
        verify_xml(
            SIGNED_BOTH,
            &settings_without_certificate(),
            Some(REQUEST_ID)
        )
        .await,
        Err(SamlVerificationError::Rejected(
            ResponseRejection::NoSigningCertificate
        ))
    ));
}

#[tokio::test]
async fn refuses_a_response_for_another_login_request() {
    assert!(matches!(
        verify_xml(SIGNED_ASSERTION, &strict_settings(), Some("other")).await,
        Err(SamlVerificationError::Rejected(
            ResponseRejection::WrongInResponseTo
        ))
    ));
}
