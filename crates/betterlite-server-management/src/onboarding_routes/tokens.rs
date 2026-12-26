use axum::http::HeaderMap;
use betterlite_auth::sso_types::identity::LoginMethod;
use betterlite_config::sections::Sections;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use chrono::{DateTime, TimeDelta, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};

use super::error::OnboardingError;
use crate::password_login::LoginResult;
use crate::password_login::projection::create_ui_token_object;
use crate::user_invitation::InvitationRecord;

const KIND: &str = "litellm_onboarding";

#[derive(Serialize, Deserialize)]
struct Session {
    token_type: String,
    invitation_link: String,
    user_id: String,
    exp: i64,
    #[serde(skip_serializing)]
    iat: Option<i64>,
    #[serde(skip_serializing)]
    nbf: Option<i64>,
}

pub(super) struct Tokens<'state> {
    pub(super) master: &'state SecretString,
    pub(super) sections: &'state Sections,
    pub(super) premium: bool,
}

impl Tokens<'_> {
    fn sign<T>(&self, claims: &T) -> Result<SecretString, OnboardingError>
    where
        T: Serialize,
    {
        let key = EncodingKey::from_secret(self.master.expose_secret().as_bytes());
        encode(&Header::new(Algorithm::HS256), claims, &key)
            .map(SecretString::from)
            .map_err(OnboardingError::Sign)
    }

    pub(super) fn invite(
        &self,
        link: InvitationRecord,
        now: DateTime<Utc>,
    ) -> Result<SecretString, OnboardingError> {
        let expiry = now
            .checked_add_signed(TimeDelta::minutes(15))
            .ok_or(OnboardingError::Overflow)?;
        self.sign(&Session {
            token_type: KIND.to_owned(),
            invitation_link: link.id,
            user_id: link.user_id,
            exp: expiry.timestamp(),
            iat: None,
            nbf: None,
        })
    }

    pub(super) fn wrap(
        &self,
        user: &LiteLLMUserTable,
        key: SecretString,
    ) -> Result<SecretString, OnboardingError> {
        let result = LoginResult {
            user_id: user.user_id.clone(),
            key,
            user_email: user.user_email.clone(),
            user_role: user.user_role.clone(),
            login_method: LoginMethod::UsernamePassword,
            password_reset_required: false,
        };
        // The usual login encoder appends an expiry, but neither onboarding wrapper carries one.
        let mut claims = create_ui_token_object(&result, self.sections, self.premium);
        claims.auth_header_name = Some(claims.auth_header_name.unwrap_or("Authorization"));
        self.sign(&claims)
    }

    pub(super) fn verify(
        &self,
        headers: &HeaderMap,
        link: &InvitationRecord,
        now: DateTime<Utc>,
    ) -> Result<(), OnboardingError> {
        let name = self
            .sections
            .password_login
            .auth_header
            .as_deref()
            .unwrap_or("Authorization");
        let value = headers
            .get(name)
            .ok_or(OnboardingError::Missing)?
            .to_str()
            .map_err(|_invalid| OnboardingError::Invalid)?;
        let raw = match value.split_once(' ') {
            Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => token,
            _ => value,
        };
        let key = DecodingKey::from_secret(self.master.expose_secret().as_bytes());
        let mut validation = Validation::new(Algorithm::HS256);
        // Compare with the injected clock, with no grace period at the expiry second.
        validation.validate_exp = false;
        let claims = decode::<Session>(raw, &key, &validation)
            .map_err(OnboardingError::Verify)?
            .claims;
        let second = now.timestamp();
        if claims.token_type != KIND
            || claims.invitation_link != link.id
            || claims.user_id != link.user_id
            || claims.exp <= second
            || claims.iat.is_some_and(|iat| iat > second)
            || claims.nbf.is_some_and(|nbf| nbf > second)
        {
            return Err(OnboardingError::Invalid);
        }
        Ok(())
    }
}
