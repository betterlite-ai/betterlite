use crate::saml_provider::SAML_PROTOCOL_NAMESPACE;
use crate::saml_provider::idp_metadata::parse::Element;

use super::{
    AssertionDocument, AttributeDocument, AuthnStatementDocument, ConditionsDocument,
    ConfirmationDataDocument, IssuerDocument, NameIdDocument, SAML_NAMESPACE, SignatureDocument,
    SignedElement, StatusDocument, SubjectConfirmationDocument, XML_SIGNATURE_NAMESPACE,
};

pub(super) const RESPONSE: &[u8] = b"Response";
const STATUS: &[u8] = b"Status";
const STATUS_CODE: &[u8] = b"StatusCode";
const ISSUER: &[u8] = b"Issuer";
pub(super) const ASSERTION: &[u8] = b"Assertion";
pub(super) const ENCRYPTED_ASSERTION: &[u8] = b"EncryptedAssertion";
const SIGNATURE: &[u8] = b"Signature";
const REFERENCE: &[u8] = b"Reference";
const SIGNATURE_METHOD: &[u8] = b"SignatureMethod";
const DIGEST_METHOD: &[u8] = b"DigestMethod";
const AUDIENCE_RESTRICTION: &[u8] = b"AudienceRestriction";
const AUDIENCE: &[u8] = b"Audience";
const ENCRYPTED_ATTRIBUTE: &[u8] = b"EncryptedAttribute";
const ATTRIBUTE: &[u8] = b"Attribute";
const ATTRIBUTE_VALUE: &[u8] = b"AttributeValue";
const NAME_ID: &[u8] = b"NameID";
pub(super) const ENCRYPTED_ID: &[u8] = b"EncryptedID";
const SUBJECT_CONFIRMATION: &[u8] = b"SubjectConfirmation";
const SUBJECT_CONFIRMATION_DATA: &[u8] = b"SubjectConfirmationData";

pub(super) fn status_document(root: &Element) -> StatusDocument {
    let statuses: Vec<&Element> = root
        .children_named(SAML_PROTOCOL_NAMESPACE, STATUS)
        .collect();
    let Some(status) = statuses.first() else {
        return StatusDocument::default();
    };
    let codes: Vec<&Element> = status
        .children_named(SAML_PROTOCOL_NAMESPACE, STATUS_CODE)
        .collect();
    StatusDocument {
        count: statuses.len(),
        code_count: codes.len(),
        code: codes
            .first()
            .and_then(|code| code.attribute(b"Value"))
            .map(str::to_owned),
    }
}

pub(super) fn issuer_documents(element: &Element) -> Vec<IssuerDocument> {
    element
        .children_named(SAML_NAMESPACE, ISSUER)
        .map(|issuer| IssuerDocument {
            value: issuer.text.clone(),
        })
        .collect()
}

pub(super) fn assertion_document(assertion: &Element) -> AssertionDocument {
    let mut document = AssertionDocument {
        id: assertion.attribute(b"ID").map(str::to_owned),
        issuers: Vec::new(),
        conditions: Vec::new(),
        authn_statements: Vec::new(),
        attribute_statements: 0_usize,
        encrypted_attributes: 0_usize,
        attributes: Vec::new(),
        name_ids: Vec::new(),
        confirmations: Vec::new(),
    };
    for child in &assertion.children {
        if child.namespace.as_deref() != Some(SAML_NAMESPACE.as_bytes()) {
            continue;
        }
        match child.local.as_slice() {
            b"Issuer" => document.issuers.push(IssuerDocument {
                value: child.text.clone(),
            }),
            b"Conditions" => {
                let audiences = child
                    .children_named(SAML_NAMESPACE, AUDIENCE_RESTRICTION)
                    .flat_map(|restriction| restriction.children_named(SAML_NAMESPACE, AUDIENCE))
                    .filter_map(|audience| audience.text.clone())
                    .collect();
                document.conditions.push(ConditionsDocument {
                    not_before: child.attribute(b"NotBefore").map(str::to_owned),
                    not_on_or_after: child.attribute(b"NotOnOrAfter").map(str::to_owned),
                    audiences,
                });
            }
            b"AuthnStatement" => document.authn_statements.push(AuthnStatementDocument {
                session_not_on_or_after: child.attribute(b"SessionNotOnOrAfter").map(str::to_owned),
                session_index: child.attribute(b"SessionIndex").map(str::to_owned),
            }),
            b"AttributeStatement" => {
                document.attribute_statements = document.attribute_statements.saturating_add(1);
                document.encrypted_attributes = document
                    .encrypted_attributes
                    .saturating_add(count_under(child, &[ENCRYPTED_ATTRIBUTE], SAML_NAMESPACE));
                document
                    .attributes
                    .extend(
                        child
                            .children_named(SAML_NAMESPACE, ATTRIBUTE)
                            .map(|attribute| AttributeDocument {
                                name: attribute.attribute(b"Name").map(str::to_owned),
                                values: attribute_value_texts(attribute),
                            }),
                    );
            }
            b"Subject" => {
                document
                    .name_ids
                    .extend(
                        child
                            .children_named(SAML_NAMESPACE, NAME_ID)
                            .map(|name_id| NameIdDocument {
                                value: name_id.text.clone(),
                                format: name_id.attribute(b"Format").map(str::to_owned),
                                sp_name_qualifier: name_id
                                    .attribute(b"SPNameQualifier")
                                    .map(str::to_owned),
                            }),
                    );
                document.confirmations.extend(
                    child
                        .children_named(SAML_NAMESPACE, SUBJECT_CONFIRMATION)
                        .map(|confirmation| SubjectConfirmationDocument {
                            method: confirmation.attribute(b"Method").map(str::to_owned),
                            data: confirmation
                                .children_named(SAML_NAMESPACE, SUBJECT_CONFIRMATION_DATA)
                                .next()
                                .map(|data| ConfirmationDataDocument {
                                    in_response_to: data
                                        .attribute(b"InResponseTo")
                                        .map(str::to_owned),
                                    recipient: data.attribute(b"Recipient").map(str::to_owned),
                                    not_on_or_after: data
                                        .attribute(b"NotOnOrAfter")
                                        .map(str::to_owned),
                                    not_before: data.attribute(b"NotBefore").map(str::to_owned),
                                }),
                        }),
                );
            }
            _ => {}
        }
    }
    document
}

fn attribute_value_texts(attribute: &Element) -> Vec<String> {
    let mut values = Vec::new();
    for value in attribute.children_named(SAML_NAMESPACE, ATTRIBUTE_VALUE) {
        let texts = value.text.iter().map(String::as_str).chain(
            value
                .children_named(SAML_NAMESPACE, NAME_ID)
                .filter_map(|name_id| name_id.text.as_deref()),
        );
        for text in texts {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                values.push(trimmed.to_owned());
            }
        }
    }
    values
}

fn count_under(assertion: &Element, path: &[&[u8]], namespace: &str) -> usize {
    let Some((first, rest)) = path.split_first() else {
        return 1;
    };
    assertion
        .children_named(namespace, first)
        .map(|child| count_under(child, rest, namespace))
        .fold(0_usize, usize::saturating_add)
}

fn first_descendant<'tree>(
    node: &'tree Element,
    namespace: &str,
    local: &[u8],
) -> Option<&'tree Element> {
    for child in &node.children {
        if child.namespace.as_deref() == Some(namespace.as_bytes())
            && child.local.as_slice() == local
        {
            return Some(child);
        }
        if let Some(found) = first_descendant(child, namespace, local) {
            return Some(found);
        }
    }
    None
}

fn algorithm_attribute(signature: &Element, local: &[u8]) -> Option<String> {
    first_descendant(signature, XML_SIGNATURE_NAMESPACE, local)
        .and_then(|method| method.attribute(b"Algorithm"))
        .map(str::to_owned)
}

fn signature_document(
    signature: &Element,
    parent: &Element,
    parent_is_root: bool,
    parent_is_direct: bool,
) -> SignatureDocument {
    let parent_kind = if parent.namespace.as_deref() == Some(SAML_PROTOCOL_NAMESPACE.as_bytes())
        && parent.local.as_slice() == RESPONSE
    {
        SignedElement::Response
    } else if parent.namespace.as_deref() == Some(SAML_NAMESPACE.as_bytes())
        && parent.local.as_slice() == ASSERTION
    {
        SignedElement::Assertion
    } else {
        SignedElement::Other
    };
    SignatureDocument {
        parent: parent_kind,
        on_response: parent_kind == SignedElement::Response && parent_is_root,
        on_assertion: parent_kind == SignedElement::Assertion && parent_is_direct,
        parent_id: parent.attribute(b"ID").map(str::to_owned),
        reference_uri: first_descendant(signature, XML_SIGNATURE_NAMESPACE, REFERENCE)
            .and_then(|reference| reference.attribute(b"URI"))
            .map(str::to_owned),
        signature_method: algorithm_attribute(signature, SIGNATURE_METHOD),
        digest_method: algorithm_attribute(signature, DIGEST_METHOD),
    }
}

pub(super) fn collect_signatures(
    node: &Element,
    node_is_root: bool,
    node_is_direct: bool,
    signatures: &mut Vec<SignatureDocument>,
) {
    for child in &node.children {
        if child.namespace.as_deref() == Some(XML_SIGNATURE_NAMESPACE.as_bytes())
            && child.local.as_slice() == SIGNATURE
        {
            signatures.push(signature_document(
                child,
                node,
                node_is_root,
                node_is_direct,
            ));
        }
        collect_signatures(child, false, node_is_root, signatures);
    }
}
