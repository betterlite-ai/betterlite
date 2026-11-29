#![cfg(test)]

use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::saml_provider::idp_metadata::IdpMetadataError;

use super::{
    AttributeDocument, AuthnStatementDocument, ConditionsDocument, ConfirmationDataDocument,
    IssuerDocument, NameIdDocument, ResponseDocument, SignatureDocument, SignedElement,
    StatusDocument, SubjectConfirmationDocument, parse, parse_assertion,
};

const SP_ENTITY_ID: &str = "https://proxy.example.test/sso/saml/metadata";
const IDP_ENTITY_ID: &str = "https://idp.example.test/metadata";
const CALLBACK: &str = "https://proxy.example.test/sso/saml/callback";
const REQUEST_ID: &str = "ONELOGIN_request_1";
const NAME_ID_FORMAT: &str = "urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress";
const BEARER: &str = "urn:oasis:names:tc:SAML:2.0:cm:bearer";
const STATUS_SUCCESS: &str = "urn:oasis:names:tc:SAML:2.0:status:Success";

const RESPONSE_HEAD: &str = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ds="http://www.w3.org/2000/09/xmldsig#" ID="_r" Version="2.0" Destination="https://proxy.example.test/sso/saml/callback" InResponseTo="ONELOGIN_request_1">"#;
const RESPONSE_CLOSE: &str = "</samlp:Response>";

const STATUS: &str = r#"<samlp:Status><samlp:StatusCode Value="urn:oasis:names:tc:SAML:2.0:status:Success"/></samlp:Status>"#;

const ASSERTION: &str = r#"<saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_a" Version="2.0"><saml:Issuer>https://idp.example.test/metadata</saml:Issuer><saml:Subject><saml:NameID Format="urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress" SPNameQualifier="https://proxy.example.test/sso/saml/metadata">alice@example.test</saml:NameID><saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer"><saml:SubjectConfirmationData InResponseTo="ONELOGIN_request_1" Recipient="https://proxy.example.test/sso/saml/callback" NotOnOrAfter="2026-01-01T01:00:00Z" NotBefore="2026-01-01T00:00:00Z"/></saml:SubjectConfirmation></saml:Subject><saml:Conditions NotBefore="2026-01-01T00:00:00Z" NotOnOrAfter="2026-01-01T01:00:00Z"><saml:AudienceRestriction><saml:Audience>https://proxy.example.test/sso/saml/metadata</saml:Audience></saml:AudienceRestriction></saml:Conditions><saml:AuthnStatement SessionIndex="session-1" SessionNotOnOrAfter="2026-01-01T02:00:00Z"/><saml:AttributeStatement><saml:Attribute Name="email"><saml:AttributeValue> alice@example.test </saml:AttributeValue></saml:Attribute><saml:Attribute><saml:AttributeValue>nameless</saml:AttributeValue></saml:Attribute><saml:Attribute Name="nested"><saml:AttributeValue><saml:NameID>nested-value</saml:NameID></saml:AttributeValue></saml:Attribute></saml:AttributeStatement></saml:Assertion>"#;

fn signature(uri: &str) -> String {
    format!(
        r#"<ds:Signature><ds:SignedInfo><ds:SignatureMethod Algorithm="http://www.w3.org/2001/04/xmldsig-more#rsa-sha256"/><ds:Reference URI="{uri}"><ds:DigestMethod Algorithm="http://www.w3.org/2001/04/xmlenc#sha256"/></ds:Reference></ds:SignedInfo></ds:Signature>"#
    )
}

fn response_xml() -> String {
    format!(
        "{RESPONSE_HEAD}{STATUS}{}{ASSERTION}{RESPONSE_CLOSE}",
        signature("#_r")
    )
}

fn parsed_response() -> ResponseDocument {
    parse(response_xml().as_bytes()).unwrap()
}

#[test]
fn reads_the_response_fields() {
    let document = parsed_response();
    assert_eq!(document.id.as_deref(), Some("_r"));
    assert_eq!(document.version.as_deref(), Some("2.0"));
    assert_eq!(document.destination.as_deref(), Some(CALLBACK));
    assert_eq!(document.in_response_to.as_deref(), Some(REQUEST_ID));
    assert_eq!(
        document.status,
        StatusDocument {
            count: 1,
            code_count: 1,
            code: Some(STATUS_SUCCESS.to_owned()),
        }
    );
    assert!(document.issuers.is_empty());
    assert_eq!(document.assertions, 1);
    assert_eq!(document.encrypted_assertions, 0);
    assert_eq!(document.encrypted_ids, 0);
    assert_eq!(
        document.signatures,
        vec![SignatureDocument {
            parent: SignedElement::Response,
            on_response: true,
            on_assertion: false,
            parent_id: Some("_r".to_owned()),
            reference_uri: Some("#_r".to_owned()),
            signature_method: Some("http://www.w3.org/2001/04/xmldsig-more#rsa-sha256".to_owned()),
            digest_method: Some("http://www.w3.org/2001/04/xmlenc#sha256".to_owned()),
        }]
    );
}

#[test]
fn reads_the_assertion_fields() {
    let document = parsed_response();
    let assertion = document.assertion.unwrap();
    assert_eq!(assertion.id.as_deref(), Some("_a"));
    assert_eq!(
        assertion.issuers,
        vec![IssuerDocument {
            value: Some(IDP_ENTITY_ID.to_owned()),
        }]
    );
    assert_eq!(
        assertion.conditions,
        vec![ConditionsDocument {
            not_before: Some("2026-01-01T00:00:00Z".to_owned()),
            not_on_or_after: Some("2026-01-01T01:00:00Z".to_owned()),
            audiences: vec![SP_ENTITY_ID.to_owned()],
        }]
    );
    assert_eq!(
        assertion.authn_statements,
        vec![AuthnStatementDocument {
            session_not_on_or_after: Some("2026-01-01T02:00:00Z".to_owned()),
            session_index: Some("session-1".to_owned()),
        }]
    );
    assert_eq!(assertion.attribute_statements, 1);
    assert_eq!(assertion.encrypted_attributes, 0);
}

#[test]
fn reads_the_assertion_attributes() {
    let document = parsed_response();
    let assertion = document.assertion.unwrap();
    assert_eq!(
        assertion.attributes,
        vec![
            AttributeDocument {
                name: Some("email".to_owned()),
                values: vec!["alice@example.test".to_owned()],
            },
            AttributeDocument {
                name: None,
                values: vec!["nameless".to_owned()],
            },
            AttributeDocument {
                name: Some("nested".to_owned()),
                values: vec!["nested-value".to_owned()],
            },
        ]
    );
}

#[test]
fn reads_the_assertion_subject() {
    let document = parsed_response();
    let assertion = document.assertion.unwrap();
    assert_eq!(
        assertion.name_ids,
        vec![NameIdDocument {
            value: Some("alice@example.test".to_owned()),
            format: Some(NAME_ID_FORMAT.to_owned()),
            sp_name_qualifier: Some(SP_ENTITY_ID.to_owned()),
        }]
    );
    assert_eq!(
        assertion.confirmations,
        vec![SubjectConfirmationDocument {
            method: Some(BEARER.to_owned()),
            data: Some(ConfirmationDataDocument {
                in_response_to: Some(REQUEST_ID.to_owned()),
                recipient: Some(CALLBACK.to_owned()),
                not_on_or_after: Some("2026-01-01T01:00:00Z".to_owned()),
                not_before: Some("2026-01-01T00:00:00Z".to_owned()),
            }),
        }]
    );
}

#[test]
fn places_signatures_by_the_element_they_cover() {
    let nested = format!("<saml:Subject>{}</saml:Subject>", signature("#_a"));
    let assertion = format!(
        r#"<saml:Assertion ID="_a">{}{nested}<saml:Issuer>{IDP_ENTITY_ID}</saml:Issuer></saml:Assertion>"#,
        signature("#_a")
    );
    let xml = format!(
        "{RESPONSE_HEAD}{STATUS}{}{assertion}{RESPONSE_CLOSE}",
        signature("#_r")
    );
    let document = parse(xml.as_bytes()).unwrap();
    let parents: Vec<(SignedElement, bool, bool)> = document
        .signatures
        .iter()
        .map(|signature| {
            (
                signature.parent,
                signature.on_response,
                signature.on_assertion,
            )
        })
        .collect();
    assert_eq!(
        parents,
        vec![
            (SignedElement::Response, true, false),
            (SignedElement::Assertion, false, true),
            (SignedElement::Other, false, false),
        ]
    );
}

#[test]
fn places_a_signature_under_a_protocol_element_that_is_not_the_response() {
    let xml = format!(
        "{RESPONSE_HEAD}<samlp:Status>{}<samlp:StatusCode Value=\"{STATUS_SUCCESS}\"/></samlp:Status>{ASSERTION}{RESPONSE_CLOSE}",
        signature("#_s")
    );
    let document = parse(xml.as_bytes()).unwrap();
    assert_eq!(
        document.signatures,
        vec![SignatureDocument {
            parent: SignedElement::Other,
            on_response: false,
            on_assertion: false,
            parent_id: None,
            reference_uri: Some("#_s".to_owned()),
            signature_method: Some("http://www.w3.org/2001/04/xmldsig-more#rsa-sha256".to_owned()),
            digest_method: Some("http://www.w3.org/2001/04/xmlenc#sha256".to_owned()),
        }]
    );
}

#[test]
fn finds_no_assertion_under_a_foreign_response_root() {
    let xml = br#"<other:Response xmlns:other="urn:example:other" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion"><saml:Assertion ID="_a"/></other:Response>"#;
    assert!(parse(xml).unwrap().assertion.is_none());
}

#[test]
fn reads_a_standalone_assertion() {
    let assertion = parse_assertion(ASSERTION.as_bytes()).unwrap().unwrap();
    assert_eq!(assertion.id.as_deref(), Some("_a"));
    assert_eq!(assertion.attribute_statements, 1);
}

#[test]
fn reads_the_direct_assertion_of_a_response() {
    let assertion = parse_assertion(response_xml().as_bytes()).unwrap().unwrap();
    assert_eq!(assertion.id.as_deref(), Some("_a"));
    assert_eq!(
        assertion.conditions,
        vec![ConditionsDocument {
            not_before: Some("2026-01-01T00:00:00Z".to_owned()),
            not_on_or_after: Some("2026-01-01T01:00:00Z".to_owned()),
            audiences: vec![SP_ENTITY_ID.to_owned()],
        }]
    );
}

#[test]
fn finds_no_assertion_under_another_root() {
    let xml =
        br#"<saml:Issuer xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion">idp</saml:Issuer>"#;
    assert!(parse_assertion(xml).unwrap().is_none());
}

#[test]
fn refuses_a_document_type() {
    let xml = br#"<?xml version="1.0"?><!DOCTYPE samlp:Response><samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol"/>"#;
    assert!(matches!(parse(xml), Err(IdpMetadataError::DocumentType)));
}

#[test]
fn refuses_an_undefined_entity() {
    let xml = br#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol">&e;</samlp:Response>"#;
    match parse(xml) {
        Err(IdpMetadataError::Entity { name }) => assert_eq!(name, "e"),
        other => panic!("expected an undefined entity refusal, got {other:?}"),
    }
}

#[test]
fn refuses_an_undeclared_prefix() {
    let xml = b"<samlp:Response/>";
    match parse(xml) {
        Err(IdpMetadataError::UnboundPrefix { prefix }) => assert_eq!(prefix, "samlp"),
        other => panic!("expected an undeclared prefix refusal, got {other:?}"),
    }
}

#[rstest]
fn replays_the_saml_response_corpus(#[files("fuzz/corpus/saml_response/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    drop(parse(&bytes));
    drop(parse_assertion(&bytes));
}
