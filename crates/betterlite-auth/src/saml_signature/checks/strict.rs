use crate::saml_provider::settings::MergedSettings;
use crate::saml_signature::destination::{ReceivingUrl, normalize_url, receiving_url};
use crate::saml_signature::document::{
    AssertionDocument, AuthnStatementDocument, ConditionsDocument, ConfirmationDataDocument,
    ResponseDocument, SubjectConfirmationDocument,
};
use crate::saml_signature::rejection::ResponseRejection;
use crate::saml_signature::timestamp::{ALLOWED_CLOCK_DRIFT, parse_saml_time};

use super::BEARER_CONFIRMATION;
use super::SignatureCoverage;

pub(super) fn check_strict(
    document: &ResponseDocument,
    settings: &MergedSettings,
    expected_request_id: Option<&str>,
    now: i64,
    coverage: SignatureCoverage,
) -> Result<Option<i64>, ResponseRejection> {
    check_in_response_to(document, expected_request_id)?;
    let Some(assertion) = document.assertion.as_ref() else {
        return Err(ResponseRejection::WrongNumberOfConditions);
    };
    let [conditions] = assertion.conditions.as_slice() else {
        return Err(ResponseRejection::WrongNumberOfConditions);
    };
    check_conditions_times(conditions, now)?;
    let [authn_statement] = assertion.authn_statements.as_slice() else {
        return Err(ResponseRejection::WrongNumberOfAuthnStatements);
    };
    if assertion.attribute_statements == 0 {
        return Err(ResponseRejection::MissingAttributeStatement);
    }
    if assertion.encrypted_attributes > 0 {
        return Err(ResponseRejection::EncryptedAttribute);
    }
    let receiving = receiving_url(&settings.acs_url)?;
    check_destination(document.destination.as_deref(), &receiving)?;
    check_audience(conditions, settings)?;
    check_issuers(document, assertion, settings)?;
    check_session(authn_statement, now)?;
    let not_on_or_after = check_subject_confirmations(
        assertion,
        document.in_response_to.as_deref(),
        &receiving,
        now,
    )?;
    check_signature_flags(settings, coverage)?;
    Ok(not_on_or_after)
}

fn check_in_response_to(
    document: &ResponseDocument,
    expected_request_id: Option<&str>,
) -> Result<(), ResponseRejection> {
    if let (Some(in_response_to), Some(expected)) =
        (document.in_response_to.as_deref(), expected_request_id)
        && in_response_to != expected
    {
        return Err(ResponseRejection::WrongInResponseTo);
    }
    Ok(())
}

fn check_conditions_times(
    conditions: &ConditionsDocument,
    now: i64,
) -> Result<(), ResponseRejection> {
    if let Some(not_before) = conditions
        .not_before
        .as_deref()
        .filter(|not_before| !not_before.is_empty())
    {
        let parsed = parse_saml_time(not_before).ok_or(ResponseRejection::InvalidTimestamp)?;
        if parsed > now.saturating_add(ALLOWED_CLOCK_DRIFT) {
            return Err(ResponseRejection::AssertionNotYetValid);
        }
    }
    if let Some(not_on_or_after) = conditions
        .not_on_or_after
        .as_deref()
        .filter(|not_on_or_after| !not_on_or_after.is_empty())
    {
        let parsed = parse_saml_time(not_on_or_after).ok_or(ResponseRejection::InvalidTimestamp)?;
        if parsed.saturating_add(ALLOWED_CLOCK_DRIFT) <= now {
            return Err(ResponseRejection::AssertionExpired);
        }
    }
    Ok(())
}

fn check_destination(
    destination: Option<&str>,
    receiving: &ReceivingUrl,
) -> Result<(), ResponseRejection> {
    let Some(destination) = destination else {
        return Ok(());
    };
    if destination.is_empty() {
        return Err(ResponseRejection::EmptyDestination);
    }
    if !normalize_url(destination).starts_with(receiving.normalized.as_str()) {
        return Err(ResponseRejection::WrongDestination);
    }
    Ok(())
}

fn check_audience(
    conditions: &ConditionsDocument,
    settings: &MergedSettings,
) -> Result<(), ResponseRejection> {
    if !conditions.audiences.is_empty()
        && !conditions
            .audiences
            .iter()
            .any(|audience| audience == &settings.sp_entity_id)
    {
        return Err(ResponseRejection::WrongAudience);
    }
    Ok(())
}

fn check_issuers(
    document: &ResponseDocument,
    assertion: &AssertionDocument,
    settings: &MergedSettings,
) -> Result<(), ResponseRejection> {
    if document.issuers.len() > 1 {
        return Err(ResponseRejection::IssuerRepeated);
    }
    let [assertion_issuer] = assertion.issuers.as_slice() else {
        return Err(ResponseRejection::AssertionIssuerMissing);
    };
    let idp_entity_id = settings.idp.entity_id.as_deref().unwrap_or_default();
    let message_issuer = document
        .issuers
        .first()
        .and_then(|issuer| issuer.value.as_deref());
    let values = [message_issuer, assertion_issuer.value.as_deref()];
    for issuer in values.into_iter().flatten() {
        if !issuer.is_empty() && issuer != idp_entity_id {
            return Err(ResponseRejection::WrongIssuer);
        }
    }
    Ok(())
}

fn check_session(
    authn_statement: &AuthnStatementDocument,
    now: i64,
) -> Result<(), ResponseRejection> {
    let Some(session_not_on_or_after) = authn_statement.session_not_on_or_after.as_deref() else {
        return Ok(());
    };
    let expires =
        parse_saml_time(session_not_on_or_after).ok_or(ResponseRejection::InvalidTimestamp)?;
    if expires <= now {
        return Err(ResponseRejection::SessionExpired);
    }
    Ok(())
}

enum ConfirmationOutcome {
    Rejected,
    Accepted(Option<i64>),
}

fn check_subject_confirmations(
    assertion: &AssertionDocument,
    response_in_response_to: Option<&str>,
    receiving: &ReceivingUrl,
    now: i64,
) -> Result<Option<i64>, ResponseRejection> {
    for confirmation in &assertion.confirmations {
        if !uses_bearer_confirmation(confirmation) {
            continue;
        }
        let Some(data) = confirmation.data.as_ref() else {
            continue;
        };
        if let ConfirmationOutcome::Accepted(expiry) =
            confirmation_outcome(data, response_in_response_to, receiving, now)?
        {
            return Ok(expiry);
        }
    }
    Err(ResponseRejection::NoSubjectConfirmation)
}

fn confirmation_outcome(
    data: &ConfirmationDataDocument,
    response_in_response_to: Option<&str>,
    receiving: &ReceivingUrl,
    now: i64,
) -> Result<ConfirmationOutcome, ResponseRejection> {
    if !in_response_to_matches(response_in_response_to, data.in_response_to.as_deref()) {
        return Ok(ConfirmationOutcome::Rejected);
    }
    if !recipient_allows(data.recipient.as_deref(), receiving) {
        return Ok(ConfirmationOutcome::Rejected);
    }
    let Some(value) = data
        .not_on_or_after
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        if !not_before_allows(data.not_before.as_deref(), now)? {
            return Ok(ConfirmationOutcome::Rejected);
        }
        return Ok(ConfirmationOutcome::Accepted(None));
    };
    let parsed = parse_saml_time(value).ok_or(ResponseRejection::InvalidTimestamp)?;
    if parsed <= now || !not_before_allows(data.not_before.as_deref(), now)? {
        return Ok(ConfirmationOutcome::Rejected);
    }
    Ok(ConfirmationOutcome::Accepted(Some(parsed)))
}

fn uses_bearer_confirmation(confirmation: &SubjectConfirmationDocument) -> bool {
    match confirmation.method.as_deref() {
        None => true,
        Some(method) => method.is_empty() || method == BEARER_CONFIRMATION,
    }
}

fn recipient_allows(recipient: Option<&str>, receiving: &ReceivingUrl) -> bool {
    let Some(recipient) = recipient.filter(|recipient| !recipient.is_empty()) else {
        return true;
    };
    recipient.contains(receiving.raw.as_str())
}

fn in_response_to_matches(response: Option<&str>, data: Option<&str>) -> bool {
    match (
        response.filter(|value| !value.is_empty()),
        data.filter(|value| !value.is_empty()),
    ) {
        (Some(expected), Some(actual)) => expected == actual,
        (None, None) | (None, Some(_actual)) | (Some(_expected), None) => true,
    }
}

fn not_before_allows(not_before: Option<&str>, now: i64) -> Result<bool, ResponseRejection> {
    let Some(value) = not_before.filter(|value| !value.is_empty()) else {
        return Ok(true);
    };
    let parsed = parse_saml_time(value).ok_or(ResponseRejection::InvalidTimestamp)?;
    Ok(parsed <= now)
}

fn check_signature_flags(
    settings: &MergedSettings,
    coverage: SignatureCoverage,
) -> Result<(), ResponseRejection> {
    if settings.want_assertions_signed.0 && !coverage.signed_assertion {
        return Err(ResponseRejection::AssertionNotSigned);
    }
    if settings.want_messages_signed.0 && !coverage.signed_response {
        return Err(ResponseRejection::ResponseNotSigned);
    }
    Ok(())
}
