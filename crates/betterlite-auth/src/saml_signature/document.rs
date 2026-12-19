use crate::saml_provider::SAML_PROTOCOL_NAMESPACE;
use crate::saml_provider::idp_metadata::IdpMetadataError;
use crate::saml_provider::idp_metadata::parse::decode_document;

use self::model::{
    ASSERTION, ENCRYPTED_ASSERTION, ENCRYPTED_ID, NodePlace, RESPONSE, assertion_document,
    collect_signatures, issuer_documents, status_document,
};

pub const SAML_NAMESPACE: &str = "urn:oasis:names:tc:SAML:2.0:assertion";
pub const XML_SIGNATURE_NAMESPACE: &str = "http://www.w3.org/2000/09/xmldsig#";

mod model;
mod tests;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResponseDocument {
    pub id: Option<String>,
    pub version: Option<String>,
    pub destination: Option<String>,
    pub in_response_to: Option<String>,
    pub status: StatusDocument,
    pub issuers: Vec<IssuerDocument>,
    pub assertion: Option<AssertionDocument>,
    pub assertions: usize,
    pub encrypted_assertions: usize,
    pub encrypted_ids: usize,
    pub signatures: Vec<SignatureDocument>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusDocument {
    pub count: usize,
    pub code_count: usize,
    pub code: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssuerDocument {
    pub value: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssertionDocument {
    pub id: Option<String>,
    pub issuers: Vec<IssuerDocument>,
    pub conditions: Vec<ConditionsDocument>,
    pub authn_statements: Vec<AuthnStatementDocument>,
    pub attribute_statements: usize,
    pub encrypted_attributes: usize,
    pub attributes: Vec<AttributeDocument>,
    pub name_ids: Vec<NameIdDocument>,
    pub confirmations: Vec<SubjectConfirmationDocument>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConditionsDocument {
    pub not_before: Option<String>,
    pub not_on_or_after: Option<String>,
    pub audiences: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthnStatementDocument {
    pub session_not_on_or_after: Option<String>,
    pub session_index: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttributeDocument {
    pub name: Option<String>,
    pub values: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NameIdDocument {
    pub value: Option<String>,
    pub format: Option<String>,
    pub sp_name_qualifier: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubjectConfirmationDocument {
    pub method: Option<String>,
    pub data: Option<ConfirmationDataDocument>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfirmationDataDocument {
    pub in_response_to: Option<String>,
    pub recipient: Option<String>,
    pub not_on_or_after: Option<String>,
    pub not_before: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignedElement {
    Response,
    Assertion,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureDocument {
    pub parent: SignedElement,
    pub on_response: bool,
    pub on_assertion: bool,
    pub parent_id: Option<String>,
    pub reference_uri: Option<String>,
    pub signature_method: Option<String>,
    pub digest_method: Option<String>,
}

pub fn parse(xml: &[u8]) -> Result<ResponseDocument, IdpMetadataError> {
    let root = decode_document(xml)?;
    let is_response = root.namespace.as_deref() == Some(SAML_PROTOCOL_NAMESPACE.as_bytes())
        && root.local.as_slice() == RESPONSE;
    let direct_assertion = is_response
        .then(|| root.children_named(SAML_NAMESPACE, ASSERTION).next())
        .flatten();
    let mut signatures = Vec::new();
    collect_signatures(&root, NodePlace::Root, &mut signatures);
    Ok(ResponseDocument {
        id: root.attribute(b"ID").map(str::to_owned),
        version: root.attribute(b"Version").map(str::to_owned),
        destination: root.attribute(b"Destination").map(str::to_owned),
        in_response_to: root.attribute(b"InResponseTo").map(str::to_owned),
        status: status_document(&root),
        issuers: issuer_documents(&root),
        assertion: direct_assertion.map(assertion_document),
        assertions: root.count_descendants(SAML_NAMESPACE, ASSERTION),
        encrypted_assertions: root.count_descendants(SAML_NAMESPACE, ENCRYPTED_ASSERTION),
        encrypted_ids: root.count_descendants(SAML_NAMESPACE, ENCRYPTED_ID),
        signatures,
    })
}

pub fn parse_assertion(xml: &[u8]) -> Result<Option<AssertionDocument>, IdpMetadataError> {
    let root = decode_document(xml)?;
    if root.namespace.as_deref() == Some(SAML_NAMESPACE.as_bytes())
        && root.local.as_slice() == ASSERTION
    {
        return Ok(Some(assertion_document(&root)));
    }
    Ok(root
        .children_named(SAML_NAMESPACE, ASSERTION)
        .next()
        .map(assertion_document))
}
