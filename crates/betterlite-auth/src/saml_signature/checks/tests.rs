#![cfg(test)]

use betterlite_config::saml_provider::SamlFlag;
use rstest::rstest;

use crate::saml_provider::idp_metadata::IdpSettings;
use crate::saml_provider::settings::MergedSettings;
use crate::saml_signature::document::{ResponseDocument, parse};
use crate::saml_signature::rejection::ResponseRejection;

use super::{CheckedResponse, SignatureCoverage, check};

const SP_ENTITY_ID: &str = "https://proxy.example.test/sso/saml/metadata";
const IDP_ENTITY_ID: &str = "https://idp.example.test/metadata";
const CALLBACK: &str = "https://proxy.example.test/sso/saml/callback";
const REQUEST_ID: &str = "ONELOGIN_request_1";
const BEARER: &str = "urn:oasis:names:tc:SAML:2.0:cm:bearer";
const NAME_ID_FORMAT: &str = "urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress";
const NOW: i64 = 1_767_227_400;
const CONFIRMATION_EXPIRY: i64 = 1_767_229_200;

const RESPONSE_OPEN: &str = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ds="http://www.w3.org/2000/09/xmldsig#" ID="_r" Version="2.0" Destination="https://proxy.example.test/sso/saml/callback" InResponseTo="ONELOGIN_request_1">"#;
const RESPONSE_CLOSE: &str = "</samlp:Response>";
const STATUS: &str = r#"<samlp:Status><samlp:StatusCode Value="urn:oasis:names:tc:SAML:2.0:status:Success"/></samlp:Status>"#;
const ASSERTION_OPEN: &str = r#"<saml:Assertion ID="_a" Version="2.0">"#;
const ASSERTION_CLOSE: &str = "</saml:Assertion>";
const ISSUER: &str = "<saml:Issuer>https://idp.example.test/metadata</saml:Issuer>";
const NAME_ID: &str = r#"<saml:NameID Format="urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress">alice@example.test</saml:NameID>"#;
const CONDITIONS: &str = r#"<saml:Conditions NotBefore="2026-01-01T00:00:00Z" NotOnOrAfter="2026-01-01T01:00:00Z"><saml:AudienceRestriction><saml:Audience>https://proxy.example.test/sso/saml/metadata</saml:Audience></saml:AudienceRestriction></saml:Conditions>"#;
const AUTHN: &str =
    r#"<saml:AuthnStatement SessionIndex="session-1" SessionNotOnOrAfter="2026-01-01T02:00:00Z"/>"#;
const ATTRIBUTES: &str = r#"<saml:AttributeStatement><saml:Attribute Name="email"><saml:AttributeValue>alice@example.test</saml:AttributeValue></saml:Attribute></saml:AttributeStatement>"#;

fn signature(uri: &str) -> String {
    format!(
        r#"<ds:Signature><ds:SignedInfo><ds:SignatureMethod Algorithm="http://www.w3.org/2001/04/xmldsig-more#rsa-sha256"/><ds:Reference URI="{uri}"><ds:DigestMethod Algorithm="http://www.w3.org/2001/04/xmlenc#sha256"/></ds:Reference></ds:SignedInfo></ds:Signature>"#
    )
}

fn confirmation(method: &str, data: &str) -> String {
    format!(r#"<saml:SubjectConfirmation Method="{method}">{data}</saml:SubjectConfirmation>"#)
}

fn confirmation_data(in_response_to: &str, recipient: &str, not_on_or_after: &str) -> String {
    format!(
        r#"<saml:SubjectConfirmationData InResponseTo="{in_response_to}" Recipient="{recipient}" NotOnOrAfter="{not_on_or_after}"/>"#
    )
}

fn subject(confirmation: &str) -> String {
    format!("<saml:Subject>{NAME_ID}{confirmation}</saml:Subject>")
}

fn conditions(not_before: &str, not_on_or_after: &str) -> String {
    format!(
        r#"<saml:Conditions NotBefore="{not_before}" NotOnOrAfter="{not_on_or_after}"><saml:AudienceRestriction><saml:Audience>{SP_ENTITY_ID}</saml:Audience></saml:AudienceRestriction></saml:Conditions>"#
    )
}

fn bearer_confirmation() -> String {
    confirmation(
        BEARER,
        &confirmation_data(REQUEST_ID, CALLBACK, "2026-01-01T01:00:00Z"),
    )
}

fn valid_xml() -> String {
    format!(
        "{RESPONSE_OPEN}{STATUS}{}{ASSERTION_OPEN}{}{ISSUER}{}{CONDITIONS}{AUTHN}{ATTRIBUTES}{ASSERTION_CLOSE}{RESPONSE_CLOSE}",
        signature("#_r"),
        signature("#_a"),
        subject(&bearer_confirmation())
    )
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
    settings.want_assertions_signed = SamlFlag(false);
    settings.want_messages_signed = SamlFlag(false);
    settings
}

fn parse_response(xml: &str) -> ResponseDocument {
    parse(xml.as_bytes()).unwrap()
}

fn run_check(xml: &str, settings: &MergedSettings) -> Result<CheckedResponse, ResponseRejection> {
    check(&parse_response(xml), settings, Some(REQUEST_ID), NOW)
}

#[test]
fn accepts_a_valid_strict_response() {
    assert_eq!(
        run_check(&valid_xml(), &base_settings()),
        Ok(CheckedResponse {
            coverage: SignatureCoverage {
                signed_response: true,
                signed_assertion: true,
            },
            not_on_or_after: Some(CONFIRMATION_EXPIRY),
        })
    );
}

#[rstest]
#[case::a_version_other_than_2_0(
    r#"Version="2.0""#,
    r#"Version="1.1""#,
    ResponseRejection::UnsupportedVersion
)]
#[case::a_response_without_id(r#" ID="_r""#, "", ResponseRejection::MissingId)]
#[case::an_assertion_without_id(
    ASSERTION_OPEN,
    r#"<saml:Assertion Version="2.0">"#,
    ResponseRejection::SignedElementWithoutId
)]
#[case::an_encrypted_assertion(
    "</samlp:Response>",
    "<saml:EncryptedAssertion/></samlp:Response>",
    ResponseRejection::EncryptedElement
)]
#[case::an_encrypted_name_id(NAME_ID, "<saml:EncryptedID/>", ResponseRejection::EncryptedElement)]
#[case::an_unsuccessful_status(
    r#"Value="urn:oasis:names:tc:SAML:2.0:status:Success""#,
    r#"Value="urn:oasis:names:tc:SAML:2.0:status:Requester""#,
    ResponseRejection::UnsuccessfulStatus
)]
#[case::a_signature_on_another_element(
    "<saml:Subject>",
    r##"<saml:Subject><ds:Signature><ds:SignedInfo><ds:SignatureMethod Algorithm="http://www.w3.org/2001/04/xmldsig-more#rsa-sha256"/><ds:Reference URI="#_a"><ds:DigestMethod Algorithm="http://www.w3.org/2001/04/xmlenc#sha256"/></ds:Reference></ds:SignedInfo></ds:Signature>"##,
    ResponseRejection::WrongSignedElement
)]
#[case::a_reference_to_another_element(
    r##"URI="#_a""##,
    r##"URI="#other""##,
    ResponseRejection::InvalidSignedReference
)]
#[case::an_sha1_signature_method(
    "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
    "http://www.w3.org/2000/09/xmldsig#rsa-sha1",
    ResponseRejection::DeprecatedAlgorithm
)]
#[case::an_sha1_digest_method(
    "http://www.w3.org/2001/04/xmlenc#sha256",
    "http://www.w3.org/2000/09/xmldsig#sha1",
    ResponseRejection::DeprecatedAlgorithm
)]
#[case::a_response_for_another_request(
    r#"InResponseTo="ONELOGIN_request_1""#,
    r#"InResponseTo="other""#,
    ResponseRejection::WrongInResponseTo
)]
#[case::an_empty_destination(
    r#"Destination="https://proxy.example.test/sso/saml/callback""#,
    "Destination=\"\"",
    ResponseRejection::EmptyDestination
)]
#[case::another_destination(
    r#"Destination="https://proxy.example.test/sso/saml/callback""#,
    r#"Destination="https://elsewhere.test/sso/saml/callback""#,
    ResponseRejection::WrongDestination
)]
#[case::an_issuer_that_is_not_the_idp(
    ISSUER,
    "<saml:Issuer>https://other.test/metadata</saml:Issuer>",
    ResponseRejection::WrongIssuer
)]
#[case::another_audience(
    "<saml:Audience>https://proxy.example.test/sso/saml/metadata</saml:Audience>",
    "<saml:Audience>https://other.test/metadata</saml:Audience>",
    ResponseRejection::WrongAudience
)]
#[case::a_conditions_not_before_that_is_not_a_time(
    r#"NotBefore="2026-01-01T00:00:00Z""#,
    r#"NotBefore="garbage""#,
    ResponseRejection::InvalidTimestamp
)]
fn refuses_a_response_that_breaks_a_rule(
    #[case] from: &str,
    #[case] to: &str,
    #[case] expected: ResponseRejection,
) {
    let xml = valid_xml().replacen(from, to, 1);
    assert_eq!(run_check(&xml, &base_settings()), Err(expected));
}

#[test]
fn refuses_a_response_without_a_status() {
    let xml = valid_xml().replace(STATUS, "");
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::MissingStatus)
    );
}

#[test]
fn refuses_a_status_without_a_code() {
    let xml = valid_xml().replace(
        r#"<samlp:StatusCode Value="urn:oasis:names:tc:SAML:2.0:status:Success"/>"#,
        "",
    );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::MissingStatusCode)
    );
}

#[test]
fn refuses_a_status_without_a_value() {
    let xml = valid_xml().replace(
        r#"<samlp:StatusCode Value="urn:oasis:names:tc:SAML:2.0:status:Success"/>"#,
        "<samlp:StatusCode/>",
    );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::UnsuccessfulStatus)
    );
}

#[test]
fn refuses_a_response_with_two_assertions() {
    let xml = format!(
        "{RESPONSE_OPEN}{STATUS}<saml:Assertion ID=\"_x\"/><saml:Assertion ID=\"_y\"/>{RESPONSE_CLOSE}"
    );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::WrongNumberOfAssertions)
    );
}

#[test]
fn refuses_two_signatures_on_one_element() {
    let duplicate = format!("{}{}", signature("#_a"), signature("#_a"));
    let xml = valid_xml().replace(&signature("#_a"), &duplicate);
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::DuplicatedSignedElement)
    );
}

#[test]
fn refuses_a_response_signature_that_is_not_on_the_root() {
    let nested = format!(
        r#"<samlp:Response ID="_x">{}</samlp:Response>"#,
        signature("#_x")
    );
    let xml = valid_xml().replace(&signature("#_r"), "").replace(
        &bearer_confirmation(),
        &format!("{}{nested}", bearer_confirmation()),
    );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::WrongResponseSignatureCount)
    );
}

#[test]
fn refuses_an_assertion_signature_that_is_not_on_the_direct_assertion() {
    let assertion = format!(
        "{ASSERTION_OPEN}{}{ISSUER}{ASSERTION_CLOSE}",
        signature("#_a")
    );
    let xml =
        format!("{RESPONSE_OPEN}{STATUS}<saml:Advice>{assertion}</saml:Advice>{RESPONSE_CLOSE}");
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::WrongAssertionSignatureCount)
    );
}

#[test]
fn refuses_more_than_two_signatures() {
    let nested = format!(
        r#"<samlp:Response ID="_x">{}</samlp:Response><samlp:Response ID="_y">{}</samlp:Response>"#,
        signature("#_x"),
        signature("#_y")
    );
    let xml = valid_xml().replace(
        &bearer_confirmation(),
        &format!("{}{nested}", bearer_confirmation()),
    );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::UnexpectedSignedElements)
    );
}

#[test]
fn refuses_a_response_without_a_signature_whatever_strict_says() {
    let unsigned = valid_xml()
        .replace(&signature("#_r"), "")
        .replace(&signature("#_a"), "");
    assert_eq!(
        run_check(&unsigned, &loose_settings()),
        Err(ResponseRejection::NoSignature)
    );
}

#[test]
fn runs_the_strict_checks_before_demanding_a_signature() {
    let unsigned = valid_xml()
        .replace(&signature("#_r"), "")
        .replace(&signature("#_a"), "")
        .replacen(REQUEST_ID, "other", 1);
    assert_eq!(
        run_check(&unsigned, &base_settings()),
        Err(ResponseRejection::WrongInResponseTo)
    );
}

#[test]
fn refuses_a_response_without_conditions() {
    let xml = valid_xml().replace(CONDITIONS, "");
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::WrongNumberOfConditions)
    );
}

#[test]
fn refuses_a_response_with_two_condition_elements() {
    let xml = valid_xml().replace(CONDITIONS, &format!("{CONDITIONS}{CONDITIONS}"));
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::WrongNumberOfConditions)
    );
}

#[test]
fn refuses_a_not_before_beyond_the_clock_drift() {
    let xml = valid_xml().replace(
        CONDITIONS,
        &conditions("2026-01-01T00:35:01Z", "2026-01-01T01:00:00Z"),
    );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::AssertionNotYetValid)
    );
}

#[test]
fn accepts_a_not_before_at_the_clock_drift() {
    let xml = valid_xml().replace(
        CONDITIONS,
        &conditions("2026-01-01T00:35:00Z", "2026-01-01T01:00:00Z"),
    );
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn refuses_a_not_on_or_after_at_the_clock_drift() {
    let xml = valid_xml().replace(
        CONDITIONS,
        &conditions("2026-01-01T00:00:00Z", "2026-01-01T00:25:00Z"),
    );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::AssertionExpired)
    );
}

#[test]
fn accepts_a_not_on_or_after_just_past_the_clock_drift() {
    let xml = valid_xml().replace(
        CONDITIONS,
        &conditions("2026-01-01T00:00:00Z", "2026-01-01T00:25:01Z"),
    );
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn refuses_a_response_without_an_authn_statement() {
    let xml = valid_xml().replace(AUTHN, "");
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::WrongNumberOfAuthnStatements)
    );
}

#[test]
fn refuses_a_session_that_ends_now() {
    let xml = valid_xml().replace(
        AUTHN,
        r#"<saml:AuthnStatement SessionIndex="session-1" SessionNotOnOrAfter="2026-01-01T00:30:00Z"/>"#,
    );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::SessionExpired)
    );
}

#[test]
fn accepts_a_session_that_ends_a_second_later() {
    let xml = valid_xml().replace(
        AUTHN,
        r#"<saml:AuthnStatement SessionIndex="session-1" SessionNotOnOrAfter="2026-01-01T00:30:01Z"/>"#,
    );
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn refuses_a_session_end_that_is_not_a_time() {
    let empty = valid_xml().replace(
        AUTHN,
        r#"<saml:AuthnStatement SessionIndex="session-1" SessionNotOnOrAfter=""/>"#,
    );
    assert_eq!(
        run_check(&empty, &base_settings()),
        Err(ResponseRejection::InvalidTimestamp)
    );
}

#[test]
fn refuses_a_response_without_an_attribute_statement() {
    let xml = valid_xml().replace(ATTRIBUTES, "");
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::MissingAttributeStatement)
    );
}

#[test]
fn refuses_an_encrypted_attribute() {
    let statement = "<saml:AttributeStatement><saml:EncryptedAttribute/></saml:AttributeStatement>";
    let xml = valid_xml().replace(ATTRIBUTES, statement);
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::EncryptedAttribute)
    );
}

#[test]
fn refuses_a_repeated_response_issuer() {
    let issuers = format!("<saml:Issuer>a</saml:Issuer><saml:Issuer>b</saml:Issuer>{STATUS}");
    let xml = valid_xml().replace(STATUS, &issuers);
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::IssuerRepeated)
    );
}

#[test]
fn refuses_an_assertion_without_an_issuer() {
    let xml = valid_xml().replace(ISSUER, "");
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::AssertionIssuerMissing)
    );
}

#[test]
fn refuses_a_confirmation_for_another_request() {
    let xml = valid_xml().replace(
        &bearer_confirmation(),
        &confirmation(
            BEARER,
            &confirmation_data("other", CALLBACK, "2026-01-01T01:00:00Z"),
        ),
    );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::NoSubjectConfirmation)
    );
}

#[test]
fn refuses_a_confirmation_at_another_recipient() {
    let xml = valid_xml().replace(
        &bearer_confirmation(),
        &confirmation(
            BEARER,
            &confirmation_data(
                REQUEST_ID,
                "https://elsewhere.test/acs",
                "2026-01-01T01:00:00Z",
            ),
        ),
    );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::NoSubjectConfirmation)
    );
}

#[test]
fn accepts_a_recipient_that_contains_the_receiving_url() {
    let recipient = format!("https://proxy.example.test/prefix{CALLBACK}?x=1");
    let xml = valid_xml().replace(
        &bearer_confirmation(),
        &confirmation(
            BEARER,
            &confirmation_data(REQUEST_ID, &recipient, "2026-01-01T01:00:00Z"),
        ),
    );
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn refuses_a_confirmation_that_ends_now() {
    let xml = valid_xml().replace(
        &bearer_confirmation(),
        &confirmation(
            BEARER,
            &confirmation_data(REQUEST_ID, CALLBACK, "2026-01-01T00:30:00Z"),
        ),
    );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::NoSubjectConfirmation)
    );
}

#[test]
fn accepts_a_confirmation_that_ends_a_second_later() {
    let xml = valid_xml().replace(
        &bearer_confirmation(),
        &confirmation(
            BEARER,
            &confirmation_data(REQUEST_ID, CALLBACK, "2026-01-01T00:30:01Z"),
        ),
    );
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(NOW.saturating_add(1)));
}

#[test]
fn refuses_a_confirmation_that_begins_later() {
    let data = format!(
        r#"<saml:SubjectConfirmationData InResponseTo="{REQUEST_ID}" Recipient="{CALLBACK}" NotBefore="2026-01-01T00:30:01Z"/>"#
    );
    let xml = valid_xml().replace(&bearer_confirmation(), &confirmation(BEARER, &data));
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::NoSubjectConfirmation)
    );
}

#[test]
fn refuses_a_confirmation_that_is_not_bearer() {
    let xml = valid_xml().replace(
        &bearer_confirmation(),
        &confirmation(
            "urn:oasis:names:tc:SAML:2.0:cm:holder-of-key",
            &confirmation_data(REQUEST_ID, CALLBACK, "2026-01-01T01:00:00Z"),
        ),
    );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::NoSubjectConfirmation)
    );
}

#[test]
fn refuses_a_confirmation_without_data() {
    let xml = valid_xml().replace(&bearer_confirmation(), &confirmation(BEARER, ""));
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::NoSubjectConfirmation)
    );
}

#[test]
fn accepts_a_destination_that_differs_only_in_case() {
    let xml = valid_xml().replacen(
        r#"Destination="https://proxy.example.test/sso/saml/callback""#,
        r#"Destination="HTTPS://PROXY.EXAMPLE.TEST/sso/saml/callback""#,
        1,
    );
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn accepts_a_destination_with_a_query() {
    let xml = valid_xml().replacen(
        r#"Destination="https://proxy.example.test/sso/saml/callback""#,
        r#"Destination="https://proxy.example.test/sso/saml/callback?x=1""#,
        1,
    );
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn accepts_a_missing_destination() {
    let xml = valid_xml().replacen(
        r#" Destination="https://proxy.example.test/sso/saml/callback""#,
        "",
        1,
    );
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn accepts_a_response_without_audience() {
    let xml = valid_xml().replace(
        "<saml:AudienceRestriction><saml:Audience>https://proxy.example.test/sso/saml/metadata</saml:Audience></saml:AudienceRestriction>",
        "",
    );
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn ignores_an_empty_response_issuer() {
    let xml = valid_xml().replace(STATUS, &format!("<saml:Issuer></saml:Issuer>{STATUS}"));
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn accepts_a_matching_response_issuer() {
    let xml = valid_xml().replace(STATUS, &format!("{ISSUER}{STATUS}"));
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn accepts_any_request_id_when_none_is_expected() {
    let xml = valid_xml().replacen(REQUEST_ID, "another-request", 2);
    let document = parse(xml.as_bytes()).unwrap();
    let checked = check(&document, &base_settings(), None, NOW).unwrap();
    assert_eq!(
        checked.coverage,
        SignatureCoverage {
            signed_response: true,
            signed_assertion: true,
        }
    );
}

#[test]
fn loose_mode_skips_the_whole_strict_block() {
    let xml = valid_xml()
        .replacen(REQUEST_ID, "another-request", 1)
        .replace(
            "<saml:Audience>https://proxy.example.test/sso/saml/metadata</saml:Audience>",
            "<saml:Audience>https://other.test/metadata</saml:Audience>",
        )
        .replace(
            CONDITIONS,
            &conditions("2026-01-01T00:00:00Z", "2000-01-01T00:00:00Z"),
        );
    assert_eq!(
        run_check(&xml, &loose_settings()),
        Ok(CheckedResponse {
            coverage: SignatureCoverage {
                signed_response: true,
                signed_assertion: true,
            },
            not_on_or_after: None,
        })
    );
}

#[test]
fn refuses_a_response_without_the_assertion_signature() {
    let xml = valid_xml().replace(&signature("#_a"), "");
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::AssertionNotSigned)
    );
}

#[test]
fn refuses_a_response_without_the_response_signature() {
    let xml = valid_xml().replace(&signature("#_r"), "");
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::ResponseNotSigned)
    );
}

#[test]
fn accepts_an_assertion_only_signature_when_the_flags_are_off() {
    let mut settings = base_settings();
    settings.want_messages_signed = SamlFlag(false);
    let xml = valid_xml().replace(&signature("#_r"), "");
    let checked = run_check(&xml, &settings).unwrap();
    assert_eq!(
        checked.coverage,
        SignatureCoverage {
            signed_response: false,
            signed_assertion: true,
        }
    );
}

#[test]
fn accepts_a_response_only_signature_when_the_flags_are_off() {
    let mut settings = base_settings();
    settings.want_assertions_signed = SamlFlag(false);
    let xml = valid_xml().replace(&signature("#_a"), "");
    let checked = run_check(&xml, &settings).unwrap();
    assert_eq!(
        checked.coverage,
        SignatureCoverage {
            signed_response: true,
            signed_assertion: false,
        }
    );
}

#[test]
fn accepts_a_confirmation_without_expiry_and_reports_none() {
    let data = format!(
        r#"<saml:SubjectConfirmationData InResponseTo="{REQUEST_ID}" Recipient="{CALLBACK}"/>"#
    );
    let xml = valid_xml().replace(&bearer_confirmation(), &confirmation(BEARER, &data));
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, None);
}

#[test]
fn accepts_an_empty_status_code() {
    let xml = valid_xml().replace(
        r#"Value="urn:oasis:names:tc:SAML:2.0:status:Success""#,
        r#"Value="""#,
    );
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn refuses_two_response_signatures() {
    let nested = format!(
        r#"<samlp:Response ID="_x">{}</samlp:Response><samlp:Response ID="_y">{}</samlp:Response>"#,
        signature("#_x"),
        signature("#_y")
    );
    let xml = valid_xml()
        .replace(&signature("#_r"), "")
        .replace(&signature("#_a"), "")
        .replace(
            &bearer_confirmation(),
            &format!("{}{nested}", bearer_confirmation()),
        );
    assert_eq!(
        run_check(&xml, &base_settings()),
        Err(ResponseRejection::UnexpectedSignedElements)
    );
}

#[test]
fn treats_an_empty_response_request_id_as_absent_in_the_confirmation() {
    let xml = valid_xml().replacen(
        r#"InResponseTo="ONELOGIN_request_1""#,
        r#"InResponseTo="""#,
        1,
    );
    let document = parse(xml.as_bytes()).unwrap();
    let checked = check(&document, &base_settings(), None, NOW).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn treats_an_empty_confirmation_request_id_as_absent() {
    let data = confirmation_data("", CALLBACK, "2026-01-01T01:00:00Z");
    let xml = valid_xml().replace(&bearer_confirmation(), &confirmation(BEARER, &data));
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn accepts_empty_condition_times_as_absent() {
    let xml = valid_xml().replace(
        r#"NotBefore="2026-01-01T00:00:00Z" NotOnOrAfter="2026-01-01T01:00:00Z""#,
        r#"NotBefore="" NotOnOrAfter="""#,
    );
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn accepts_an_empty_confirmation_expiry_as_absent() {
    let data = confirmation_data(REQUEST_ID, CALLBACK, "");
    let xml = valid_xml().replace(&bearer_confirmation(), &confirmation(BEARER, &data));
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, None);
}

#[test]
fn accepts_an_empty_recipient_as_absent() {
    let data = confirmation_data(REQUEST_ID, "", "2026-01-01T01:00:00Z");
    let xml = valid_xml().replace(&bearer_confirmation(), &confirmation(BEARER, &data));
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn accepts_an_empty_confirmation_start_as_absent() {
    let data = format!(
        r#"<saml:SubjectConfirmationData InResponseTo="{REQUEST_ID}" Recipient="{CALLBACK}" NotOnOrAfter="2026-01-01T01:00:00Z" NotBefore=""/>"#
    );
    let xml = valid_xml().replace(&bearer_confirmation(), &confirmation(BEARER, &data));
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}

#[test]
fn accepts_a_confirmation_without_a_method() {
    let data = confirmation_data(REQUEST_ID, CALLBACK, "2026-01-01T01:00:00Z");
    let xml = valid_xml().replace(&bearer_confirmation(), &confirmation("", &data));
    let checked = run_check(&xml, &base_settings()).unwrap();
    assert_eq!(checked.not_on_or_after, Some(CONFIRMATION_EXPIRY));
}
