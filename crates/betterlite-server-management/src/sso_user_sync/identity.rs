use betterlite_auth::sso_types::identity::OpenIdIdentity;
use betterlite_auth::sso_types::roles::is_valid_litellm_user_role;
use serde::{Deserialize, Serialize};

// get_user_info_from_db's result: absent when the login carried no identity, custom for CustomOpenID, plain for OpenID or a mapping.
#[derive(Clone, Copy)]
pub enum SsoUserIdentity<'identity> {
    Absent,
    Custom(&'identity OpenIdIdentity),
    Plain(&'identity OpenIdIdentity),
}

impl<'identity> SsoUserIdentity<'identity> {
    #[must_use]
    pub fn openid(self) -> Option<&'identity OpenIdIdentity> {
        match self {
            Self::Absent => None,
            Self::Custom(identity) | Self::Plain(identity) => Some(identity),
        }
    }

    #[must_use]
    pub fn id(self) -> Option<&'identity str> {
        self.openid().and_then(|identity| identity.id.as_deref())
    }

    #[must_use]
    pub fn email(self) -> Option<&'identity str> {
        self.openid().and_then(|identity| identity.email.as_deref())
    }

    #[must_use]
    pub fn provider(self) -> Option<&'identity str> {
        self.openid()
            .and_then(|identity| identity.provider.as_deref())
    }

    // only a CustomOpenID carries the teams litellm computed for this SSO login
    #[must_use]
    pub fn team_ids(self) -> &'identity [String] {
        match self {
            Self::Absent | Self::Plain(_) => &[],
            Self::Custom(identity) => &identity.team_ids,
        }
    }
}

// _should_use_role_from_sso_response
#[must_use]
pub fn use_role_from_sso_response(role: Option<&str>) -> bool {
    role.is_some_and(is_valid_litellm_user_role)
}

// _build_sso_user_update_data's dict, where an absent field and a null field are different writes
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct SsoUserUpdateData {
    #[serde(
        with = "serde_with::rust::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub user_email: Option<Option<String>>,
    #[serde(
        with = "serde_with::rust::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub user_alias: Option<Option<String>>,
    #[serde(
        with = "serde_with::rust::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub user_role: Option<Option<String>>,
}

#[must_use]
pub fn role_update(role: &str) -> SsoUserUpdateData {
    SsoUserUpdateData {
        user_email: None,
        user_alias: None,
        user_role: Some(Some(role.to_owned())),
    }
}

// normalize_email: None stays None and text is lowercased
#[must_use]
pub fn normalize_email(email: Option<&str>) -> Option<String> {
    email.map(str::to_lowercase)
}

// _build_sso_user_update_data: the email is recomputed from the identity, an established alias is kept, and only CustomOpenID has a role.
#[must_use]
pub fn build_sso_user_update_data(
    identity: SsoUserIdentity<'_>,
    user_email: Option<&str>,
    existing_user_alias: Option<&str>,
) -> SsoUserUpdateData {
    let keep_alias = existing_user_alias.is_some_and(|alias| !alias.is_empty());
    let alias = if keep_alias {
        None
    } else {
        sso_user_alias(identity)
    };
    let role = sso_role(identity).filter(|role| is_valid_litellm_user_role(role));
    SsoUserUpdateData {
        user_email: Some(normalize_email(user_email)),
        user_alias: alias.map(Some),
        user_role: role.map(Some),
    }
}

// _get_sso_user_alias: the trimmed display name unless it repeats the id, then the joined first and last name.
#[must_use]
pub fn sso_user_alias(identity: SsoUserIdentity<'_>) -> Option<String> {
    let Some(openid) = identity.openid() else {
        return None;
    };
    let user_id = trimmed(openid.id.as_deref());
    let display_name = trimmed(openid.display_name.as_deref());
    if let Some(name) = display_name
        && Some(&name) != user_id.as_ref()
    {
        return Some(name);
    }
    joined_names(openid)
}

fn joined_names(openid: &OpenIdIdentity) -> Option<String> {
    let first = trimmed(openid.first_name.as_deref());
    let last = trimmed(openid.last_name.as_deref());
    match (first, last) {
        (Some(first), Some(last)) => Some(format!("{first} {last}")),
        (Some(name), None) | (None, Some(name)) => Some(name),
        (None, None) => None,
    }
}

fn sso_role(identity: SsoUserIdentity<'_>) -> Option<String> {
    match identity {
        SsoUserIdentity::Custom(openid) => openid.user_role.map(|role| role.to_string()),
        SsoUserIdentity::Plain(_) | SsoUserIdentity::Absent => None,
    }
}

fn trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}
