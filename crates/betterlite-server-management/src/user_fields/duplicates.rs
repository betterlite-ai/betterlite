use async_trait::async_trait;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::user_repository::{RowDecodeError, UserRepository};

// _check_duplicate_user_email and _check_duplicate_user_id: the field owns its conflict label
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DuplicateField {
    Email,
    Id,
}

impl DuplicateField {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Email => "email",
            Self::Id => "id",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DuplicateQuery<'query> {
    pub field: DuplicateField,
    pub value: &'query str,
}

#[derive(Debug, thiserror::Error)]
pub enum DuplicateLookupError {
    #[error("the database session could not be opened")]
    Session(#[source] DbError),
    #[error("the user lookup failed")]
    Query(#[source] DbError<RowDecodeError>),
}

// UserRepository(...).table.find_first(where=...) over the user table
#[async_trait]
pub trait DuplicateUserLookup: Send + Sync {
    async fn existing_value(
        &self,
        query: &DuplicateQuery<'_>,
    ) -> Result<Option<String>, DuplicateLookupError>;
}

pub struct PostgresDuplicateLookup<'store> {
    pub store: &'store PostgresStore,
}

#[async_trait]
impl DuplicateUserLookup for PostgresDuplicateLookup<'_> {
    async fn existing_value(
        &self,
        query: &DuplicateQuery<'_>,
    ) -> Result<Option<String>, DuplicateLookupError> {
        let session = self
            .store
            .session()
            .await
            .map_err(DuplicateLookupError::Session)?;
        let repository = UserRepository {
            db: Some(&session),
            writer_db: None,
            use_writer: false,
        };
        let existing = match query.field {
            DuplicateField::Email => repository
                .find_by_emails(&[query.value.to_owned()])
                .await
                .map_err(DuplicateLookupError::Query)?
                .into_iter()
                .next()
                .map(|row| row.user_email.unwrap_or_else(|| query.value.to_owned())),
            DuplicateField::Id => repository
                .find_by_id(query.value)
                .await
                .map_err(DuplicateLookupError::Query)?
                .map(|user| user.user_id),
        };
        Ok(existing)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DuplicateError {
    #[error("Database not connected")]
    DatabaseNotConnected,
    #[error(transparent)]
    Conflict(#[from] DuplicateConflict),
    #[error(transparent)]
    Lookup(#[from] DuplicateLookupError),
}

#[derive(Debug, thiserror::Error)]
#[error("User with {label} {existing} already exists")]
pub struct DuplicateConflict {
    pub label: &'static str,
    pub existing: String,
}

impl DuplicateConflict {
    pub const STATUS: u16 = 409;
}

// _check_duplicate_user_field: a falsey value needs no database, and every other value is trimmed first
pub async fn check_duplicate_user_field(
    lookup: Option<&dyn DuplicateUserLookup>,
    field: DuplicateField,
    value: Option<&str>,
) -> Result<(), DuplicateError> {
    let Some(non_empty) = value.filter(|text| !text.is_empty()) else {
        return Ok(());
    };
    let Some(backend) = lookup else {
        return Err(DuplicateError::DatabaseNotConnected);
    };
    let query = DuplicateQuery {
        field,
        value: non_empty.trim(),
    };
    backend.existing_value(&query).await?.map_or_else(
        || Ok(()),
        |existing| {
            Err(DuplicateError::Conflict(DuplicateConflict {
                label: field.label(),
                existing,
            }))
        },
    )
}
