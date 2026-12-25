use betterlite_env::EnvError;

use crate::loader::EnvironmentLookup;
use crate::saml_provider::env_flag;

mod tests;

pub const SAML_ATTRIBUTE_EMAIL_ENV: &str = "SAML_ATTRIBUTE_EMAIL";
pub const SAML_ATTRIBUTE_USER_ID_ENV: &str = "SAML_ATTRIBUTE_USER_ID";
pub const SAML_ATTRIBUTE_FIRST_NAME_ENV: &str = "SAML_ATTRIBUTE_FIRST_NAME";
pub const SAML_ATTRIBUTE_LAST_NAME_ENV: &str = "SAML_ATTRIBUTE_LAST_NAME";
pub const SAML_ATTRIBUTE_ROLE_ENV: &str = "SAML_ATTRIBUTE_ROLE";
pub const SAML_ATTRIBUTE_TEAM_IDS_ENV: &str = "SAML_ATTRIBUTE_TEAM_IDS";
pub const SAML_ALLOW_UNSOLICITED_ENV: &str = "SAML_ALLOW_UNSOLICITED";
pub const ALLOWED_EMAIL_DOMAINS_ENV: &str = "ALLOWED_EMAIL_DOMAINS";

// the attribute names an operator puts ahead of the built-in candidates; an empty one counts as unset
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SamlAttributeOverrides {
    pub email: Option<String>,
    pub user_id: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub role: Option<String>,
    pub team_ids: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SamlAssertionPolicy {
    pub attributes: SamlAttributeOverrides,
    pub allow_unsolicited: bool,
    // SAMLAuthHandler._env("ALLOWED_EMAIL_DOMAINS") is not None, so an empty value still requires an email
    pub email_required: bool,
}

pub fn load_saml_assertion_policy<L>(lookup: &L) -> Result<SamlAssertionPolicy, EnvError>
where
    L: EnvironmentLookup,
{
    let name = |variable: &str| lookup.lookup(variable).filter(|text| !text.is_empty());
    Ok(SamlAssertionPolicy {
        attributes: SamlAttributeOverrides {
            email: name(SAML_ATTRIBUTE_EMAIL_ENV),
            user_id: name(SAML_ATTRIBUTE_USER_ID_ENV),
            first_name: name(SAML_ATTRIBUTE_FIRST_NAME_ENV),
            last_name: name(SAML_ATTRIBUTE_LAST_NAME_ENV),
            role: name(SAML_ATTRIBUTE_ROLE_ENV),
            team_ids: name(SAML_ATTRIBUTE_TEAM_IDS_ENV),
        },
        allow_unsolicited: env_flag(lookup, SAML_ALLOW_UNSOLICITED_ENV, false)?,
        email_required: lookup.lookup(ALLOWED_EMAIL_DOMAINS_ENV).is_some(),
    })
}
