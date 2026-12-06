use std::convert::Infallible;
use std::error::Error;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::database_availability::chain::{Chain, Failure, Origin};
use betterlite_db::database_availability::classification::STALE_PLAN_MARKER;
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{DbError as Fault, ErrorType, is_database_transport_error};
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use deadpool_postgres::GenericClient as _;
use tokio_postgres::types::{FromSql, ToSql};

use super::error::{StoreError, UiSessionError};
use super::ports::{SessionArchive, UiSessionRows, UserPasswords};
use crate::key_archive::KeyArchiveError;
use crate::key_archive::clock::SystemArchiveClock;
use crate::key_archive::persist_deleted_verification_tokens as persist_deleted_tokens; // ast-grep-ignore: no-long-names

const USER_PASSWORD_SQL: &str =
    r#"SELECT "password" FROM "LiteLLM_UserTable" WHERE "user_id" = $1"#;
// The three update fields of LiteLLM's password write, in one row write.
const WRITE_PASSWORD_SQL: &str = r#"UPDATE "LiteLLM_UserTable" SET "password" = $2, "password_reset_required" = false, "last_breach_check_at" = NULL WHERE "user_id" = $1"#;
const USER_SESSIONS_SQL: &str = r#"SELECT row_to_json(entry)::text FROM "LiteLLM_VerificationToken" AS entry WHERE "user_id" = $1 AND "team_id" = $2"#;
const SESSION_SQL: &str = r#"SELECT row_to_json(entry)::text FROM "LiteLLM_VerificationToken" AS entry WHERE "token" = $1"#;
const DELETE_SESSIONS_SQL: &str =
    r#"DELETE FROM "LiteLLM_VerificationToken" WHERE "token" = ANY($1::text[])"#;

// The UI session tables a route owns, read and written through the writer store cli_writer_store resolves.
pub struct PostgresUiSessions {
    pub store: Arc<PostgresStore>,
}

#[async_trait]
impl UserPasswords for PostgresUiSessions {
    async fn stored_password(&self, user_id: &str) -> Result<Option<String>, UiSessionError> {
        let Some(record) = query_optional_row(&self.store, USER_PASSWORD_SQL, &[&user_id]).await
        else {
            return Ok(None);
        };
        column(&record, 0)
    }

    async fn write_password(&self, user_id: &str, hash: &str) -> Result<(), UiSessionError> {
        let client = self.store.session().await.map_err(store_failure)?;
        client
            .execute(WRITE_PASSWORD_SQL, &[&user_id, &hash])
            .await
            .map_err(|driver| store_failure(backend::<Infallible>(driver)))?;
        Ok(())
    }
}

#[async_trait]
impl UiSessionRows for PostgresUiSessions {
    async fn sessions_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UiSessionError> {
        let client = self.store.session().await.map_err(store_failure)?;
        let rows = client
            .query(USER_SESSIONS_SQL, &[&user_id, &UI_TEAM_ID])
            .await
            .map_err(|driver| store_failure(backend::<Infallible>(driver)))?;
        decode_rows(&rows)
    }

    async fn find_session(
        &self,
        hashed_token: &str,
    ) -> Result<Option<LiteLLMVerificationToken>, UiSessionError> {
        let Some(record) = query_optional_row(&self.store, SESSION_SQL, &[&hashed_token]).await
        else {
            return Ok(None);
        };
        let text: String = column(&record, 0)?;
        decode_token_record(text.as_bytes())
            .map(Some)
            .map_err(|error| UiSessionError::Store(StoreError::new(error, false)))
    }

    async fn delete_sessions(&self, hashed_tokens: &[String]) -> Result<(), UiSessionError> {
        let client = self.store.session().await.map_err(store_failure)?;
        client
            .execute(DELETE_SESSIONS_SQL, &[&hashed_tokens])
            .await
            .map_err(|driver| store_failure(backend::<Infallible>(driver)))?;
        Ok(())
    }
}

#[async_trait]
impl SessionArchive for PostgresUiSessions {
    async fn archive(
        &self,
        rows: &[LiteLLMVerificationToken],
        caller: &CallerIdentity,
        litellm_changed_by: Option<&str>,
    ) -> Result<(), UiSessionError> {
        let mut client = self.store.session().await.map_err(store_failure)?;
        let transaction = client
            .transaction()
            .await
            .map_err(|driver| store_failure(backend::<Infallible>(driver)))?;
        persist_deleted_tokens(
            &transaction,
            rows,
            caller,
            litellm_changed_by,
            &SystemArchiveClock,
        )
        .await
        .map_err(archive_failure)?;
        transaction
            .commit()
            .await
            .map_err(|driver| store_failure(backend::<Infallible>(driver)))
    }
}

// One optional row: the stored-password lookup and the single session lookup share it.
async fn query_optional_row(
    store: &PostgresStore,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Option<tokio_postgres::Row>, UiSessionError> {
    let client = store.session().await.map_err(store_failure)?;
    client
        .query_opt(sql, params)
        .await
        .map_err(|driver| store_failure(backend::<Infallible>(driver)))
}

// A row's first column, typed by the caller: the password column reads NULL as None, so an unset password stays unset instead of a store failure.
fn column<T>(row: &tokio_postgres::Row, index: usize) -> Result<T, UiSessionError>
where
    T: for<'row> FromSql<'row>,
{
    row.try_get(index)
        .map_err(|driver| store_failure(backend::<Infallible>(driver)))
}

fn decode_rows(
    rows: &[tokio_postgres::Row],
) -> Result<Vec<LiteLLMVerificationToken>, UiSessionError> {
    let mut sessions = Vec::with_capacity(rows.len());
    for row in rows {
        let text: String = column(row, 0)?;
        sessions.push(
            decode_token_record(text.as_bytes())
                .map_err(|error| UiSessionError::Store(StoreError::new(error, false)))?,
        );
    }
    Ok(sessions)
}

fn store_failure<E>(error: DbError<E>) -> UiSessionError
where
    E: Error + Send + Sync + 'static,
{
    let chain = outage_chain(&error);
    let outage = chain.is_some();
    let mut store = StoreError::new(error, outage);
    if let Some(chain) = chain {
        store = store.with_unavailable(service_unavailable_error(&chain));
    }
    UiSessionError::Store(store)
}

// A failed archive insert is the same store failure its neighbours raise, so a transport outage keeps B731's 503; the record-shape errors stay plain 500s.
fn archive_failure(error: KeyArchiveError) -> UiSessionError {
    match error {
        KeyArchiveError::Database { source } => store_failure(source),
        error @ (KeyArchiveError::InvalidTimestamp { .. }
        | KeyArchiveError::NonTextValue { .. }) => {
            UiSessionError::Store(StoreError::new(error, false))
        }
    }
}

// B731 classifies a driver failure through the shared availability chain; a pool, a native transport fault, LiteLLM's outage words or the stale prepared plan is the outage the route answers 503 for, and a data error is not.
fn outage_chain<E>(error: &DbError<E>) -> Option<Chain> {
    let fault = match error {
        DbError::NoDbConnected
        | DbError::InvalidRecord { .. }
        | DbError::CreateNull
        | DbError::UniqueViolation { .. } => return None,
        DbError::Pool { source } => fault_of(ErrorType::Connect, source.to_string()),
        DbError::Backend { source } | DbError::SqlState { source, .. } => {
            transport_fault(error, source)?
        }
    };
    let chain = Chain {
        failures: vec![Failure {
            origin: Origin::Database(fault),
            message: error.to_string(),
            cause: None,
            context: None,
        }],
    };
    chain.find_outage().is_some().then_some(chain)
}

// A driver failure is an outage when B731 sees a native transport fault or LiteLLM's outage words in the server message.
fn transport_fault<E>(error: &DbError<E>, source: &DriverError) -> Option<Fault> {
    let outage = is_native_transport_error(error) || message_marks_outage(source);
    outage.then(|| fault_of(ErrorType::Read, error.to_string()))
}

// LiteLLM's is_database_transport_error also reads its outage words out of the server message, and the stale prepared plan is one of them.
fn message_marks_outage(source: &DriverError) -> bool {
    let Some(database) = source.driver.as_db_error() else {
        return false;
    };
    let message = database.message().to_ascii_lowercase();
    message.contains(STALE_PLAN_MARKER)
        || is_database_transport_error(&fault_of(ErrorType::Prisma, message))
}

fn fault_of(error_type: ErrorType, message: String) -> Fault {
    Fault {
        error_type,
        message,
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}
