use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::retry::{
    FailureEvent, FailureFuture, FailureSink, SystemWriteClock,
};
use betterlite_db::key_user_writes::{KeyUserWriteError, KeyUserWrites, WritePorts};
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_spend::TokioPause;
use betterlite_server_management::proxy_request_contracts::user::NewUserRequest;
use betterlite_server_management::sso_user_sync::identity::SsoUserUpdateData;
use betterlite_server_management::sso_user_sync::writes::SsoUserWrites;
use betterlite_server_management::user_fields::duplicates::{
    DuplicateLookupError, DuplicateQuery, DuplicateUserLookup, PostgresDuplicateLookup,
};
use betterlite_server_management::user_fields::membership::{
    OrganizationAddCall, OrganizationAddError, OrganizationMemberAdder,
};
use betterlite_server_management::user_fields::projections::{
    PostgresUserTeams, TeamIdsError, UserTeamRow,
};
use betterlite_server_management::user_management::CreateEffects;
use betterlite_server_management::user_management::fields::Fields;
use tokio_util::task::TaskTracker;

use crate::routes::user_management::error::RouteError;
use crate::routes::user_management::{Effects, Engine};

// /user/new's effects, owned so the SSO callback's first login creates the user the way the route does
pub(super) struct UserEffects {
    pub(super) engine: Arc<Engine>,
    pub(super) stores: RoutedStores,
    pub(super) tasks: TaskTracker,
}

impl UserEffects {
    const fn effects(&self) -> Effects<'_> {
        Effects {
            engine: &self.engine,
            stores: &self.stores,
            tasks: &self.tasks,
        }
    }
}

#[async_trait]
impl CreateEffects for UserEffects {
    type Error = RouteError;

    async fn object_permission(&self, fields: &mut Fields) -> Result<(), RouteError> {
        self.effects().object_permission(fields).await
    }

    async fn generate_user(&self, fields: &Fields) -> Result<Fields, RouteError> {
        self.effects().generate_user(fields).await
    }

    fn schedule_hook(&self, request: &NewUserRequest, response: &Fields, auth: &UserAPIKeyAuth) {
        self.effects().schedule_hook(request, response, auth);
    }
}

#[async_trait]
impl OrganizationMemberAdder for UserEffects {
    async fn add_member(&self, call: OrganizationAddCall<'_>) -> Result<(), OrganizationAddError> {
        OrganizationMemberAdder::add_member(&self.effects(), call).await
    }
}

// the user table reads and the SSO user update over the startup database
pub(super) struct UserRows {
    pub(super) store: Arc<PostgresStore>,
    pub(super) jitter: SystemJitter,
}

#[async_trait]
impl SsoUserWrites for UserRows {
    async fn write_update(
        &self,
        user_id: &str,
        data: &SsoUserUpdateData,
    ) -> Result<(), KeyUserWriteError> {
        // The sync only logs a failed update, so the pool error is logged here with its cause.
        let session = self.store.session().await.map_err(|error| {
            tracing::error!(%error, "the SSO user update cannot reach the database");
            KeyUserWriteError::Database {
                source: DbError::NoDbConnected,
            }
        })?;
        let writes = KeyUserWrites {
            client: &session,
            ports: WritePorts {
                clock: &SystemWriteClock,
                jitter: &self.jitter,
                pause: &TokioPause,
                sink: self,
            },
        };
        writes.write_update(user_id, data).await
    }
}

impl FailureSink for UserRows {
    fn record(&self, event: FailureEvent<'_>) -> FailureFuture<'_> {
        tracing::error!(call = event.call_type.as_str(), "SSO user write failed");
        Box::pin(async {})
    }
}

#[async_trait]
impl DuplicateUserLookup for UserRows {
    async fn existing_value(
        &self,
        query: &DuplicateQuery<'_>,
    ) -> Result<Option<String>, DuplicateLookupError> {
        let lookup = PostgresDuplicateLookup { store: &self.store };
        lookup.existing_value(query).await
    }
}

#[async_trait]
impl UserTeamRow for UserRows {
    async fn teams_of(&self, user_id: &str) -> Result<Option<Vec<String>>, TeamIdsError> {
        let teams = PostgresUserTeams { store: &self.store };
        teams.teams_of(user_id).await
    }
}
