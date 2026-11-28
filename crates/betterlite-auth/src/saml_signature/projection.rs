use crate::saml_provider::settings::MergedSettings;
use crate::saml_provider::verify::{VerifiedAssertion, VerifiedAttribute, VerifiedResponse};

use super::checks::SignatureCoverage;
use super::document::{AssertionDocument, NameIdDocument, ResponseDocument};
use super::rejection::ResponseRejection;

// the facts B1626 reads, taken from the verified assertion only
pub fn verified_response(
    original: &ResponseDocument,
    verified: Option<&AssertionDocument>,
    settings: &MergedSettings,
    coverage: SignatureCoverage,
    not_on_or_after: Option<i64>,
) -> Result<VerifiedResponse, ResponseRejection> {
    let original_assertion = original
        .assertion
        .as_ref()
        .ok_or(ResponseRejection::AssertionNotOnResponse)?;
    let verified_assertion = verified.ok_or(ResponseRejection::AssertionNotVerified)?;
    if original_assertion.id.is_some() && verified_assertion.id != original_assertion.id {
        return Err(ResponseRejection::AssertionNotVerified);
    }
    let assertion = assertion_facts(verified_assertion, settings, coverage, not_on_or_after)?;
    Ok(VerifiedResponse {
        in_response_to: original.in_response_to.clone(),
        issuer: first_issuer(original),
        destination: original.destination.clone(),
        assertions: vec![assertion],
        signed_response: coverage.signed_response,
    })
}

fn assertion_facts(
    assertion: &AssertionDocument,
    settings: &MergedSettings,
    coverage: SignatureCoverage,
    not_on_or_after: Option<i64>,
) -> Result<VerifiedAssertion, ResponseRejection> {
    let attributes = attribute_facts(assertion)?;
    let name_id = name_id_facts(assertion, settings)?;
    Ok(VerifiedAssertion {
        assertion_id: assertion.id.clone(),
        subject: name_id.and_then(|name_id| name_id.value.clone()),
        name_id_format: name_id
            .and_then(|name_id| name_id.format.clone())
            .filter(|format| !format.is_empty()),
        session_index: session_index(assertion),
        issuer: assertion_issuer(assertion),
        audience: audiences(assertion),
        in_response_to: confirmation_in_response_to(assertion),
        not_on_or_after,
        attributes,
        signed_assertion: coverage.signed_assertion,
        signed_response: coverage.signed_response,
    })
}

fn attribute_facts(
    assertion: &AssertionDocument,
) -> Result<Vec<VerifiedAttribute>, ResponseRejection> {
    let mut attributes: Vec<VerifiedAttribute> = Vec::new();
    for attribute in &assertion.attributes {
        let Some(name) = attribute.name.as_deref().filter(|name| !name.is_empty()) else {
            continue;
        };
        if attributes.iter().any(|existing| existing.name == name) {
            return Err(ResponseRejection::DuplicatedAttributeName);
        }
        attributes.push(VerifiedAttribute {
            name: name.to_owned(),
            values: attribute.values.clone(),
        });
    }
    Ok(attributes)
}

fn name_id_facts<'assertion>(
    assertion: &'assertion AssertionDocument,
    settings: &MergedSettings,
) -> Result<Option<&'assertion NameIdDocument>, ResponseRejection> {
    let Some(name_id) = assertion.name_ids.first() else {
        if settings.strict.0 {
            return Err(ResponseRejection::MissingNameId);
        }
        return Ok(None);
    };
    if settings.strict.0 && name_id.value.as_deref().is_none_or(str::is_empty) {
        return Err(ResponseRejection::EmptyNameId);
    }
    if let Some(qualifier) = name_id
        .sp_name_qualifier
        .as_deref()
        .filter(|qualifier| !qualifier.is_empty())
        && settings.strict.0
        && qualifier != settings.sp_entity_id
    {
        return Err(ResponseRejection::SpNameQualifierMismatch);
    }
    Ok(Some(name_id))
}

fn session_index(assertion: &AssertionDocument) -> Option<String> {
    assertion
        .authn_statements
        .iter()
        .find_map(|statement| statement.session_index.clone())
}

fn assertion_issuer(assertion: &AssertionDocument) -> Option<String> {
    assertion.issuers.iter().find_map(|issuer| {
        issuer
            .value
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

fn audiences(assertion: &AssertionDocument) -> Vec<String> {
    assertion
        .conditions
        .iter()
        .flat_map(|conditions| conditions.audiences.iter().cloned())
        .collect()
}

fn confirmation_in_response_to(assertion: &AssertionDocument) -> Option<String> {
    assertion
        .confirmations
        .iter()
        .filter_map(|confirmation| confirmation.data.as_ref())
        .find_map(|data| {
            data.in_response_to
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
}

fn first_issuer(document: &ResponseDocument) -> Option<String> {
    document.issuers.iter().find_map(|issuer| {
        issuer
            .value
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

mod tests;
