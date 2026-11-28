use crate::saml_provider::settings::MergedSettings;

use super::document::{ResponseDocument, SignatureDocument, SignedElement, StatusDocument};
use super::rejection::ResponseRejection;

use self::strict::check_strict;

pub const STATUS_SUCCESS: &str = "urn:oasis:names:tc:SAML:2.0:status:Success";
pub const BEARER_CONFIRMATION: &str = "urn:oasis:names:tc:SAML:2.0:cm:bearer";
const DEPRECATED_ALGORITHMS: [&str; 3] = [
    "http://www.w3.org/2000/09/xmldsig#rsa-sha1",
    "http://www.w3.org/2000/09/xmldsig#dsa-sha1",
    "http://www.w3.org/2000/09/xmldsig#sha1",
];

mod strict;
mod tests;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SignatureCoverage {
    pub signed_response: bool,
    pub signed_assertion: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedResponse {
    pub coverage: SignatureCoverage,
    pub not_on_or_after: Option<i64>,
}

// python3-saml's Response construction and is_valid, without the signature cryptography itself
pub fn check(
    document: &ResponseDocument,
    settings: &MergedSettings,
    expected_request_id: Option<&str>,
    now: i64,
) -> Result<CheckedResponse, ResponseRejection> {
    check_framing(document)?;
    let coverage = check_signed_elements(document)?;
    let not_on_or_after = if settings.strict.0 {
        check_strict(document, settings, expected_request_id, now, coverage)?
    } else {
        None
    };
    if !coverage.signed_response && !coverage.signed_assertion {
        return Err(ResponseRejection::NoSignature);
    }
    Ok(CheckedResponse {
        coverage,
        not_on_or_after,
    })
}

fn check_framing(document: &ResponseDocument) -> Result<(), ResponseRejection> {
    if document.encrypted_assertions > 0 || document.encrypted_ids > 0 {
        return Err(ResponseRejection::EncryptedElement);
    }
    if document.version.as_deref() != Some("2.0") {
        return Err(ResponseRejection::UnsupportedVersion);
    }
    if document.id.is_none() {
        return Err(ResponseRejection::MissingId);
    }
    check_status(&document.status)?;
    if document.assertions != 1 {
        return Err(ResponseRejection::WrongNumberOfAssertions);
    }
    Ok(())
}

fn check_status(status: &StatusDocument) -> Result<(), ResponseRejection> {
    if status.count != 1 {
        return Err(ResponseRejection::MissingStatus);
    }
    if status.code_count != 1 {
        return Err(ResponseRejection::MissingStatusCode);
    }
    let Some(code) = status.code.as_deref() else {
        return Err(ResponseRejection::UnsuccessfulStatus);
    };
    if !code.is_empty() && code != STATUS_SUCCESS {
        return Err(ResponseRejection::UnsuccessfulStatus);
    }
    Ok(())
}

fn check_signed_elements(
    document: &ResponseDocument,
) -> Result<SignatureCoverage, ResponseRejection> {
    let mut parent_ids: Vec<&str> = Vec::new();
    for signature in &document.signatures {
        check_signature_parent(signature)?;
        let Some(parent_id) = signature
            .parent_id
            .as_deref()
            .filter(|parent_id| !parent_id.is_empty())
        else {
            return Err(ResponseRejection::SignedElementWithoutId);
        };
        if parent_ids.contains(&parent_id) {
            return Err(ResponseRejection::DuplicatedSignedElement);
        }
        parent_ids.push(parent_id);
        check_reference(signature, parent_id)?;
        check_algorithm(signature)?;
    }
    check_signature_distribution(document)
}

fn check_signature_parent(signature: &SignatureDocument) -> Result<(), ResponseRejection> {
    match signature.parent {
        SignedElement::Response | SignedElement::Assertion => Ok(()),
        SignedElement::Other => Err(ResponseRejection::WrongSignedElement),
    }
}

fn check_reference(
    signature: &SignatureDocument,
    parent_id: &str,
) -> Result<(), ResponseRejection> {
    let Some(uri) = signature
        .reference_uri
        .as_deref()
        .filter(|uri| !uri.is_empty())
    else {
        return Ok(());
    };
    if uri.strip_prefix('#') != Some(parent_id) {
        return Err(ResponseRejection::InvalidSignedReference);
    }
    Ok(())
}

fn check_algorithm(signature: &SignatureDocument) -> Result<(), ResponseRejection> {
    let methods = [&signature.signature_method, &signature.digest_method];
    if methods
        .into_iter()
        .flatten()
        .any(|algorithm| DEPRECATED_ALGORITHMS.contains(&algorithm.as_str()))
    {
        return Err(ResponseRejection::DeprecatedAlgorithm);
    }
    Ok(())
}

fn check_signature_distribution(
    document: &ResponseDocument,
) -> Result<SignatureCoverage, ResponseRejection> {
    let response_count = document
        .signatures
        .iter()
        .filter(|signature| signature.parent == SignedElement::Response)
        .count();
    let assertion_count = document
        .signatures
        .iter()
        .filter(|signature| signature.parent == SignedElement::Assertion)
        .count();
    if document.signatures.len() > 2 || response_count > 1 || assertion_count > 1 {
        return Err(ResponseRejection::UnexpectedSignedElements);
    }
    let response_placed = document
        .signatures
        .iter()
        .filter(|signature| signature.parent == SignedElement::Response)
        .any(|signature| signature.on_response);
    if response_count == 1 && !response_placed {
        return Err(ResponseRejection::WrongNumberOfResponseSignatures);
    }
    let assertion_placed = document
        .signatures
        .iter()
        .filter(|signature| signature.parent == SignedElement::Assertion)
        .any(|signature| signature.on_assertion);
    if assertion_count == 1 && !assertion_placed {
        return Err(ResponseRejection::WrongNumberOfAssertionSignatures);
    }
    Ok(SignatureCoverage {
        signed_response: response_count == 1,
        signed_assertion: assertion_count == 1,
    })
}
