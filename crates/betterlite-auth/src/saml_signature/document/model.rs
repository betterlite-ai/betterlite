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
const CONDITIONS: &[u8] = b"Conditions";
const AUDIENCE_RESTRICTION: &[u8] = b"AudienceRestriction";
const AUDIENCE: &[u8] = b"Audience";
const AUTHN_STATEMENT: &[u8] = b"AuthnStatement";
const ATTRIBUTE_STATEMENT: &[u8] = b"AttributeStatement";
const ENCRYPTED_ATTRIBUTE: &[u8] = b"EncryptedAttribute";
const ATTRIBUTE: &[u8] = b"Attribute";
const ATTRIBUTE_VALUE: &[u8] = b"AttributeValue";
const SUBJECT: &[u8] = b"Subject";
const NAME_ID: &[u8] = b"NameID";
pub(super) const ENCRYPTED_ID: &[u8] = b"EncryptedID";
const SUBJECT_CONFIRMATION: &[u8] = b"SubjectConfirmation";
const SUBJECT_CONFIRMATION_DATA: &[u8] = b"SubjectConfirmationData";

pub(super) fn is_named(element: &Element, namespace: &str, local: &[u8]) -> bool {
    element.namespace.as_deref() == Some(namespace.as_bytes()) && element.local.as_slice() == local
}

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

fn conditions_documents(assertion: &Element) -> Vec<ConditionsDocument> {
    assertion
        .children_named(SAML_NAMESPACE, CONDITIONS)
        .map(|conditions| ConditionsDocument {
            not_before: conditions.attribute(b"NotBefore").map(str::to_owned),
            not_on_or_after: conditions.attribute(b"NotOnOrAfter").map(str::to_owned),
            audiences: conditions
                .children_named(SAML_NAMESPACE, AUDIENCE_RESTRICTION)
                .flat_map(|restriction| restriction.children_named(SAML_NAMESPACE, AUDIENCE))
                .filter_map(|audience| audience.text.clone())
                .collect(),
        })
        .collect()
}

fn authn_statement_documents(assertion: &Element) -> Vec<AuthnStatementDocument> {
    assertion
        .children_named(SAML_NAMESPACE, AUTHN_STATEMENT)
        .map(|statement| AuthnStatementDocument {
            session_not_on_or_after: statement
                .attribute(b"SessionNotOnOrAfter")
                .map(str::to_owned),
            session_index: statement.attribute(b"SessionIndex").map(str::to_owned),
        })
        .collect()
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

fn attribute_documents(assertion: &Element) -> Vec<AttributeDocument> {
    assertion
        .children_named(SAML_NAMESPACE, ATTRIBUTE_STATEMENT)
        .flat_map(|statement| statement.children_named(SAML_NAMESPACE, ATTRIBUTE))
        .map(|attribute| AttributeDocument {
            name: attribute.attribute(b"Name").map(str::to_owned),
            values: attribute_value_texts(attribute),
        })
        .collect()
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

fn name_id_documents(assertion: &Element) -> Vec<NameIdDocument> {
    assertion
        .children_named(SAML_NAMESPACE, SUBJECT)
        .flat_map(|subject| subject.children_named(SAML_NAMESPACE, NAME_ID))
        .map(|name_id| NameIdDocument {
            value: name_id.text.clone(),
            format: name_id.attribute(b"Format").map(str::to_owned),
            sp_name_qualifier: name_id.attribute(b"SPNameQualifier").map(str::to_owned),
        })
        .collect()
}

fn confirmation_documents(assertion: &Element) -> Vec<SubjectConfirmationDocument> {
    assertion
        .children_named(SAML_NAMESPACE, SUBJECT)
        .flat_map(|subject| subject.children_named(SAML_NAMESPACE, SUBJECT_CONFIRMATION))
        .map(|confirmation| SubjectConfirmationDocument {
            method: confirmation.attribute(b"Method").map(str::to_owned),
            data: confirmation
                .children_named(SAML_NAMESPACE, SUBJECT_CONFIRMATION_DATA)
                .next()
                .map(|data| ConfirmationDataDocument {
                    in_response_to: data.attribute(b"InResponseTo").map(str::to_owned),
                    recipient: data.attribute(b"Recipient").map(str::to_owned),
                    not_on_or_after: data.attribute(b"NotOnOrAfter").map(str::to_owned),
                    not_before: data.attribute(b"NotBefore").map(str::to_owned),
                }),
        })
        .collect()
}

pub(super) fn assertion_document(assertion: &Element) -> AssertionDocument {
    AssertionDocument {
        id: assertion.attribute(b"ID").map(str::to_owned),
        issuers: issuer_documents(assertion),
        conditions: conditions_documents(assertion),
        authn_statements: authn_statement_documents(assertion),
        attribute_statements: assertion
            .children_named(SAML_NAMESPACE, ATTRIBUTE_STATEMENT)
            .count(),
        encrypted_attributes: count_under(
            assertion,
            &[ATTRIBUTE_STATEMENT, ENCRYPTED_ATTRIBUTE],
            SAML_NAMESPACE,
        ),
        attributes: attribute_documents(assertion),
        name_ids: name_id_documents(assertion),
        confirmations: confirmation_documents(assertion),
    }
}

fn first_descendant<'tree>(
    node: &'tree Element,
    namespace: &str,
    local: &[u8],
) -> Option<&'tree Element> {
    for child in &node.children {
        if is_named(child, namespace, local) {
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
    let parent_kind = if is_named(parent, SAML_PROTOCOL_NAMESPACE, RESPONSE) {
        SignedElement::Response
    } else if is_named(parent, SAML_NAMESPACE, ASSERTION) {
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
        if is_named(child, XML_SIGNATURE_NAMESPACE, SIGNATURE) {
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
