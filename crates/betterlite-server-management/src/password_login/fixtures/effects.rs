use super::{Effect, Fixture};
use crate::key_patch_fields::Row;
use crate::password_login::error::LoginError;
use crate::password_login::experimental::ExperimentalIssuer;
use crate::password_login::maintenance::LoginBreachCheck;
use crate::password_login::ports::{LoginRows, SessionIssuer, SessionRequest};
use crate::user_update::effects::{UserSelector, UserUpdateAudit, UserUpdateEffects};
use crate::user_update::error::UserUpdateError;
use async_trait::async_trait;
use betterlite_auth::session_token_codec::builders::SessionTokenCodec;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use secrecy::SecretString;

#[cfg_attr(test, mutants::skip)]
impl Fixture {
    fn fail(&self, name: &str) -> Result<(), LoginError> {
        if self.failure.as_deref() == Some(name) {
            return Err(LoginError::User(UserUpdateError::Plain(name.to_owned())));
        }
        Ok(())
    }
}

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl LoginRows for Fixture {
    async fn find_email(&self, email: &str) -> Result<Option<LiteLLMUserTable>, LoginError> {
        self.record(Effect::Email {
            email: email.to_owned(),
        });
        self.fail("email")?;
        Ok(self.row.clone())
    }
    async fn rehash(&self, user_id: &str, _password: &SecretString) -> Result<(), LoginError> {
        self.record(Effect::Rehash {
            user_id: user_id.to_owned(),
        });
        self.fail("rehash")
    }
    async fn stamp(
        &self,
        user_id: &str,
        now: DateTime<Utc>,
        breached: bool,
    ) -> Result<(), LoginError> {
        self.record(Effect::Stamp {
            user_id: user_id.to_owned(),
            breached,
            at: now.to_rfc3339(),
        });
        self.fail("stamp")
    }
}

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl SessionIssuer for Fixture {
    async fn create(&self, request: &SessionRequest) -> Result<SecretString, LoginError> {
        self.record(Effect::Key {
            request: request.clone(),
        });
        self.fail("key")?;
        Ok(SecretString::from("sk-fixture"))
    }
}

#[cfg_attr(test, mutants::skip)]
impl ExperimentalIssuer for Fixture {
    fn mint(
        &self,
        user: &LiteLLMUserTable,
        now: DateTime<Utc>,
    ) -> Result<SecretString, LoginError> {
        self.record(Effect::Experimental {
            user_id: user.user_id.clone(),
        });
        self.fail("experimental")?;
        let codec = SessionTokenCodec {
            cipher: StoredCipher {
                settings: CipherSettings {
                    signing_key: Some(SecretString::from("fixture-master")),
                    algorithm: Algorithm::Aes256Gcm,
                },
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
            max_ui_session_budget: Some(Decimal::ONE),
            cli_expiration_hours: 24,
        };
        codec.mint(user, now)
    }
}

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl LoginBreachCheck for Fixture {
    fn enabled(&self) -> bool {
        self.check_enabled
    }
    async fn is_breached(&self, _password: &SecretString) -> bool {
        self.record(Effect::Screen);
        self.breached
    }
}

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl UserUpdateEffects for Fixture {
    fn database_connected(&self) -> bool {
        true
    }
    fn new_user_id(&self) -> String {
        "fixture".to_owned()
    }
    async fn find_first(
        &self,
        _selector: UserSelector<'_>,
    ) -> Result<Option<LiteLLMUserTable>, UserUpdateError> {
        Ok(None)
    }
    async fn email_matches(&self, _email: &str) -> Result<Vec<LiteLLMUserTable>, UserUpdateError> {
        Ok(Vec::new())
    }
    async fn hash_password(
        &self,
        _values: &mut Row,
        _prevalidated: bool,
    ) -> Result<(), UserUpdateError> {
        Ok(())
    }
    async fn prepare_metadata(
        &self,
        _request: &Row,
        _values: &mut Row,
        _existing: &Row,
    ) -> Result<(), UserUpdateError> {
        Ok(())
    }
    async fn upsert_object_permission(
        &self,
        _values: &mut Row,
        _existing_id: Option<&str>,
    ) -> Result<Option<String>, UserUpdateError> {
        Ok(None)
    }
    async fn update_user(
        &self,
        user_id: &str,
        _values: &Row,
    ) -> Result<Option<JsonData>, UserUpdateError> {
        self.record(Effect::Admin {
            user_id: user_id.to_owned(),
        });
        if self.failure.as_deref() == Some("admin") {
            return Err(UserUpdateError::Plain("admin".to_owned()));
        }
        Ok(Some(Self::response(user_id)))
    }
    async fn insert_user(&self, _values: &Row) -> Result<Option<JsonData>, UserUpdateError> {
        Ok(None)
    }
    async fn reread_user(
        &self,
        _user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserUpdateError> {
        Ok(None)
    }
    async fn revoke_ui_sessions(&self, _user_id: &str) -> Result<usize, UserUpdateError> {
        Ok(0)
    }
    fn schedule_audit(&self, _audit: UserUpdateAudit) -> Result<(), UserUpdateError> {
        Ok(())
    }
    async fn invalidate_spend(&self, _user_id: &str) -> Result<(), UserUpdateError> {
        Ok(())
    }
    async fn evict_user(&self, _user_id: &str) -> Result<(), UserUpdateError> {
        Ok(())
    }
    async fn delete_cache_key(&self, _key: &str) -> Result<(), UserUpdateError> {
        Ok(())
    }
}
