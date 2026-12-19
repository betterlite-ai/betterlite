use crate::password_login::error::rejection;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::sso_types::identity::{OpenIdIdentity, ParsedOpenIdResult};
use betterlite_config::sso_browser_session::{Access, Policy};
use betterlite_error::proxy_exception::ProxyException;

#[derive(Clone, Copy)]
pub enum ProviderResult<'login> {
    Absent,
    Mapping(&'login TypedValue),
    Plain(&'login OpenIdIdentity),
    Custom(&'login OpenIdIdentity),
}

impl<'login> ProviderResult<'login> {
    #[must_use]
    pub const fn attributes(self) -> Option<&'login OpenIdIdentity> {
        match self {
            Self::Plain(identity) | Self::Custom(identity) => Some(identity),
            Self::Mapping(_) | Self::Absent => None,
        }
    }
}

pub fn extract(
    result: ProviderResult<'_>,
    policy: &Policy,
    generic_client_id: Option<&str>,
) -> Result<ParsedOpenIdResult, Box<ProxyException>> {
    let Some(identity) = result.attributes() else {
        return Ok(ParsedOpenIdResult {
            user_id: matches!(result, ProviderResult::Mapping(_)).then(String::new),
            user_email: None,
            user_role: None,
        });
    };
    let user_email = identity.email.as_deref().map(str::to_lowercase);
    check_domain(user_email.as_deref(), policy)?;
    let id = identity.id.clone().unwrap_or_else(|| {
        let mut name = identity.first_name.clone().unwrap_or_default();
        name.push_str(identity.last_name.as_deref().unwrap_or_default());
        name
    });
    let user_id = if id.is_empty() {
        user_email.clone().unwrap_or(id)
    } else {
        id
    };
    let user_role = identity.user_role.map(|role| role.to_string()).or_else(|| {
        generic_client_id?;
        role_attribute(identity, &policy.role_attribute)
    });
    Ok(ParsedOpenIdResult {
        user_email,
        user_id: Some(user_id),
        user_role,
    })
}

fn check_domain(user_email: Option<&str>, policy: &Policy) -> Result<(), Box<ProxyException>> {
    if let (Some(email), Some(domains)) = (user_email, &policy.domains) {
        let domain = email.split('@').nth(1);
        if !domains
            .iter()
            .any(|allowed| Some(allowed.as_str()) == domain)
        {
            return Err(Box::new(rejection(
                401,
                "None",
                "The email domain is not allowed.",
            )));
        }
    }
    Ok(())
}

fn role_attribute(identity: &OpenIdIdentity, name: &str) -> Option<String> {
    // Don't turn an arbitrary extra_fields mapping into trusted top-level role attributes.
    match name {
        "id" => identity.id.clone(),
        "email" => identity.email.clone(),
        "first_name" => identity.first_name.clone(),
        "last_name" => identity.last_name.clone(),
        "display_name" => identity.display_name.clone(),
        "provider" => identity.provider.clone(),
        "picture" => identity.picture.clone(),
        _ => None,
    }
}

pub fn verify_group(
    result: ProviderResult<'_>,
    access: &Access,
) -> Result<(), Box<ProxyException>> {
    if let Access::Group(group) = access {
        let teams = result
            .attributes()
            .map(|identity| identity.team_ids.as_slice())
            .unwrap_or_default();
        if !group
            .as_ref()
            .is_some_and(|required| teams.contains(required))
        {
            return Err(Box::new(rejection(
                403,
                "restricted_sso_group",
                "Membership in the configured SSO group is required.",
            )));
        }
    }
    Ok(())
}
