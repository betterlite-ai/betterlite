use betterlite_config::saml_assertion::SamlAttributeOverrides;

use super::error::SamlAssertionError;
use crate::saml_provider::verify::{VerifiedAssertion, VerifiedAttribute};
use crate::sso_types::identity::OpenIdIdentity;
use crate::sso_types::roles::{highest_privilege_role, role_from_name};

pub const EMAIL_CANDIDATES: [&str; 6] = [
    "urn:oid:0.9.2342.19200300.100.1.3",
    "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/emailaddress",
    "email",
    "emailAddress",
    "mail",
    "Email",
];
pub const FIRST_NAME_CANDIDATES: [&str; 5] = [
    "urn:oid:2.5.4.42",
    "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/givenname",
    "givenName",
    "first_name",
    "firstName",
];
pub const LAST_NAME_CANDIDATES: [&str; 6] = [
    "urn:oid:2.5.4.4",
    "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/surname",
    "sn",
    "surname",
    "last_name",
    "lastName",
];
pub const ROLE_CANDIDATES: [&str; 3] = ["role", "roles", "litellm_role"];
pub const TEAM_IDS_CANDIDATES: [&str; 3] = ["teams", "team_ids", "groups"];
pub const SAML_PROVIDER: &str = "saml";

// SAMLAuthHandler._attribute_values: the first name with a non-empty list decides, even when every member is empty
#[must_use]
pub fn attribute_values(
    attributes: &[VerifiedAttribute],
    override_name: Option<&str>,
    candidates: &[&str],
) -> Vec<String> {
    for name in override_name.into_iter().chain(candidates.iter().copied()) {
        let Some(attribute) = attributes
            .iter()
            .find(|attribute| attribute.name == name && !attribute.values.is_empty())
        else {
            continue;
        };
        return attribute
            .values
            .iter()
            .filter(|value| !value.is_empty())
            .cloned()
            .collect();
    }
    Vec::new()
}

// SAMLAuthHandler._result_from_auth, up to the CustomOpenID whose email the caller still validates
pub fn identity_from_assertion(
    assertion: &VerifiedAssertion,
    overrides: &SamlAttributeOverrides,
    email_required: bool,
) -> Result<OpenIdIdentity, SamlAssertionError> {
    let attributes = &assertion.attributes;
    let (email, user_id) = subject(assertion, overrides, email_required)?;
    let first_name = attribute_values(
        attributes,
        overrides.first_name.as_deref(),
        &FIRST_NAME_CANDIDATES,
    )
    .into_iter()
    .next();
    let last_name = attribute_values(
        attributes,
        overrides.last_name.as_deref(),
        &LAST_NAME_CANDIDATES,
    )
    .into_iter()
    .next();
    let roles = attribute_values(attributes, overrides.role.as_deref(), &ROLE_CANDIDATES);
    let team_ids = overrides.team_ids.as_deref();
    Ok(OpenIdIdentity {
        id: Some(user_id),
        display_name: display_name(
            first_name.as_deref(),
            last_name.as_deref(),
            email.as_deref(),
        ),
        email,
        first_name,
        last_name,
        picture: None,
        provider: Some(SAML_PROVIDER.to_owned()),
        team_ids: attribute_values(attributes, team_ids, &TEAM_IDS_CANDIDATES),
        user_role: highest_privilege_role(
            roles
                .iter()
                .filter_map(|role| role_from_name(role.as_str())),
        ),
        extra_fields: None,
    })
}

// the email falls back to a NameID holding an @, and the user id to the NameID and then the email
fn subject(
    assertion: &VerifiedAssertion,
    overrides: &SamlAttributeOverrides,
    email_required: bool,
) -> Result<(Option<String>, String), SamlAssertionError> {
    let attributes = &assertion.attributes;
    let name_id = assertion.subject.as_deref();
    let email = attribute_values(attributes, overrides.email.as_deref(), &EMAIL_CANDIDATES)
        .into_iter()
        .next()
        .or_else(|| name_id.filter(|text| text.contains('@')).map(str::to_owned));
    if email.is_none() && email_required {
        return Err(SamlAssertionError::MissingEmail);
    }
    let user_id = attribute_values(attributes, overrides.user_id.as_deref(), &[])
        .into_iter()
        .next()
        .or_else(|| name_id.filter(|text| !text.is_empty()).map(str::to_owned))
        .or_else(|| email.clone())
        .ok_or(SamlAssertionError::MissingSubject)?;
    Ok((email, user_id))
}

// " ".join(part for part in (first_name, last_name) if part) or email
fn display_name(
    first_name: Option<&str>,
    last_name: Option<&str>,
    email: Option<&str>,
) -> Option<String> {
    let parts: Vec<&str> = [first_name, last_name].into_iter().flatten().collect();
    if parts.is_empty() {
        return email.map(str::to_owned);
    }
    Some(parts.join(" "))
}
