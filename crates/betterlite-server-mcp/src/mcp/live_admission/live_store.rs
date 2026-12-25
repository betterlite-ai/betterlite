use super::{AdmittedKeyStore, KeyReadFailure};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_invalidation::clock::InvalidationClock;
use betterlite_auth::auth_key_lookup::{
    KeyLookups,
    error::KeyLookupError,
    key_object::{KeyRequest, get_key_object},
};
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_user_lookup::{
    error::UserLookupError,
    lookup::{UserLookup, UserLookupRequest},
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::combined_key_read::error::{DatabaseFailure, KeyReadError};
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::database_availability::{
    chain::{Chain, Failure, MAX_CHAIN_DEPTH, Origin},
    message::database_unavailable_message,
};
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::{
    DbError,
    native::{NativeFault, classify_sqlstate},
};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::{DateTime, Utc};
use std::error::Error;
use std::io::Error as IoError;
mod tests;

pub struct LiveAdmittedKeyStore<'deps, Clock> {
    pub keys: &'deps KeyLookups,
    pub users: &'deps UserLookup,
    pub database: Option<&'deps PostgresStore>,
    pub clock: Clock,
}
impl<Clock: InvalidationClock> AdmittedKeyStore for LiveAdmittedKeyStore<'_, Clock> {
    type KeyFault = KeyLookupError;
    type UserFault = UserLookupError;
    fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }
    fn has_database(&self) -> bool {
        self.database.is_some()
    }
    async fn key_by_hash(
        &self,
        key_hash: &str,
        check_db_only: bool,
    ) -> Result<UserAPIKeyAuth, KeyReadFailure<KeyLookupError>> {
        let request = KeyRequest {
            hashed_token: key_hash,
            parent_otel_span: None,
            check_cache_only: None,
            check_db_only,
        };
        get_key_object(self.keys, &request)
            .await
            .map_err(map_key_failure)
    }
    async fn user_by_id(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
        self.users
            .get_user_object(UserLookupRequest {
                user_id: Some(user_id),
                sso_user_id: None,
                user_email: None,
                user_id_upsert: false,
                check_db_only: Some(false),
            })
            .await
    }
}

#[must_use]
pub fn map_key_failure(error: KeyLookupError) -> KeyReadFailure<KeyLookupError> {
    if let KeyLookupError::Read(KeyReadError::Database(DatabaseFailure::Driver(driver))) = &error {
        return driver_outage(&driver.driver).map_or(KeyReadFailure::Other(error), |message| {
            KeyReadFailure::DatabaseUnavailable { message }
        });
    }
    if matches!(
        &error,
        KeyLookupError::Lookup(DbLookupError::Task(_))
            | KeyLookupError::Permission(PermissionError::Lookup(DbLookupError::Task(_)))
    ) {
        return KeyReadFailure::Other(error);
    }
    let classified = error.failure();
    match classified {
        AuthFailure::Http { .. }
        | AuthFailure::Proxy { .. }
        | AuthFailure::ModelAccessDenied { .. } => KeyReadFailure::Refused,
        AuthFailure::Database(fault) => {
            let chain = Chain::from_error(&fault);
            if chain.find_outage().is_some() {
                KeyReadFailure::DatabaseUnavailable {
                    message: database_unavailable_message(&chain),
                }
            } else {
                KeyReadFailure::Other(error)
            }
        }
        AuthFailure::BudgetExceeded { .. } | AuthFailure::Other { .. } => outage_message(&error)
            .map_or(KeyReadFailure::Other(error), |message| {
                KeyReadFailure::DatabaseUnavailable { message }
            }),
    }
}

// _raise_503_if_db_unavailable: the outage anywhere on the cause chain, as the 503 text
#[must_use]
pub fn outage_message(error: &(dyn Error + 'static)) -> Option<String> {
    let mut chain = Chain::default();
    let mut current = Some(error);
    for _ in 0..MAX_CHAIN_DEPTH {
        let Some(link) = current else {
            break;
        };
        let origin = link.downcast_ref::<DbError>().map_or_else(
            || {
                if link.is::<IoError>() {
                    Origin::Os
                } else {
                    Origin::Other
                }
            },
            |fault| Origin::Database(fault.clone()),
        );
        let next = chain.failures.len().checked_add(1);
        chain.failures.push(Failure {
            origin,
            message: link.to_string(),
            cause: next,
            context: None,
        });
        current = link.source();
    }
    chain
        .find_outage()
        .map(|_| database_unavailable_message(&chain))
}

fn driver_outage(driver: &tokio_postgres::Error) -> Option<String> {
    if driver.is_closed()
        || driver
            .code()
            .is_some_and(|code| classify_sqlstate(code) == NativeFault::ConnectionUnavailable)
    {
        return Some(TRANSIENT_MESSAGE.to_owned());
    }
    outage_message(driver)
}
