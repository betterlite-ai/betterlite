use betterlite_auth::admitted_user::{ReadFault, UserReads};
use betterlite_auth::auth_key_lookup::permission::KeyPermissionLookup as _;
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::UserLookupRequest;
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::message::{
    TRANSIENT_MESSAGE, database_unavailable_message,
};
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use super::ServerCallerReads;

impl UserReads for ServerCallerReads {
    fn has_database(&self) -> bool {
        self.teams.database.is_some()
    }

    async fn user_by_id(
        &self,
        user_id: &str,
        fresh: bool,
    ) -> Result<Option<LiteLLMUserTable>, ReadFault> {
        let Some(lookup) = &self.users else {
            return Err(ReadFault::Refused);
        };
        let request = UserLookupRequest {
            user_id: Some(user_id),
            sso_user_id: None,
            user_email: None,
            user_id_upsert: false,
            check_db_only: Some(fresh),
        };
        match lookup.get_user_object(request).await {
            Ok(user) => Ok(user),
            Err(UserLookupError::Unavailable(_)) => Err(ReadFault::DatabaseUnavailable {
                message: TRANSIENT_MESSAGE.to_owned(),
            }),
            Err(
                UserLookupError::NotFound(_)
                | UserLookupError::NoDatabase
                | UserLookupError::PreLookup(_)
                | UserLookupError::UserMissing(_),
            ) => Err(ReadFault::Refused),
        }
    }

    async fn object_permission(
        &self,
        object_permission_id: &str,
        fresh: bool,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, ReadFault> {
        self.permissions
            .as_deref()
            .ok_or(ReadFault::Refused)?
            .permission(object_permission_id, fresh)
            .await
            .map_err(|error| permission_fault(&error))
    }
}

fn permission_fault(error: &PermissionError) -> ReadFault {
    let chain = if let PermissionError::Lookup(
        timeout @ (DbLookupError::Deadline(_) | DbLookupError::Elapsed(_)),
    ) = error
    {
        // A timeout is already an outage, but a permanent cause changes the retry guidance.
        let mut cause = Some(timeout);
        while let Some(DbLookupError::Deadline(deadline)) = cause {
            cause = deadline.cause.as_deref();
        }
        if let Some(DbLookupError::Database(fault)) = cause {
            Chain::from_error(fault)
        } else {
            Chain::default()
        }
    } else {
        let Some(fault) = error.database_fault() else {
            return ReadFault::Refused;
        };
        let database = Chain::from_error(&fault);
        if database.find_outage().is_none() {
            return ReadFault::Refused;
        }
        database
    };
    ReadFault::DatabaseUnavailable {
        message: database_unavailable_message(&chain),
    }
}

mod tests;
