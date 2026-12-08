use std::collections::BTreeMap;
use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::retry::{
    FailureEvent as WriteFailureEvent, FailureFuture as WriteFailureFuture,
    FailureSink as WriteFailureSink, SystemWriteClock,
};
use betterlite_db::key_user_writes::{KeyUserWrites, WritePorts};
use betterlite_db::migration_ledger::lock::{JitterSource, SystemJitter};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::{DbSession, PostgresStore};
use betterlite_db::postgres_store::table_client::StoreTableClient;
use betterlite_db::table_ops::access::USER_ATTRIBUTE;
use betterlite_db::table_ops::reads::users::{UserFilter, UserReads as _};
use betterlite_db::table_ops::{
    ConfigParamInvalidator, FailureFuture, FailureSink, InvalidateFuture, TableFailureEvent,
    TableOps, TablePorts, TableSettings,
};
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::tool_spend::TokioPause;

use crate::member_row_write::error::MemberRowWriteError;
use crate::member_row_write::ports::MemberTableWrites;
use crate::member_row_write::rows::{APPEND_SQL, MEMBERSHIP_SQL};
use crate::member_row_write::user_create::user_write;

// add_new_member without a caller transaction: B2362's insert_data and B8397's find_many on their own connections.
pub struct PostgresMemberTables<'store> {
    store: &'store PostgresStore,
    clock: SystemWriteClock,
    jitter: Box<dyn JitterSource>,
    pause: TokioPause,
    sink: SilentWriteSink,
}

impl<'store> PostgresMemberTables<'store> {
    #[must_use]
    pub fn new(store: &'store PostgresStore) -> Self {
        let jitter: Box<dyn JitterSource> = match SystemJitter::try_new() {
            Ok(jitter) => Box::new(jitter),
            Err(error) => {
                tracing::warn!("the member row write retry jitter could not be seeded: {error}");
                Box::new(NoJitter)
            }
        };
        Self {
            store,
            clock: SystemWriteClock,
            jitter,
            pause: TokioPause,
            sink: SilentWriteSink,
        }
    }

    fn ports(&self) -> WritePorts<'_> {
        WritePorts {
            clock: &self.clock,
            jitter: self.jitter.as_ref(),
            pause: &self.pause,
            sink: &self.sink,
        }
    }

    async fn insert_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<LiteLLMUserTable, MemberRowWriteError> {
        let fields = user_write(create)?;
        let client = self.store.session().await?;
        let writes = KeyUserWrites {
            client: &client,
            ports: self.ports(),
        };
        Ok(writes.insert_user(&fields).await?)
    }

    async fn email_users(&self, email: &str) -> Result<Vec<LiteLLMUserTable>, MemberRowWriteError> {
        let client = StoreTableClient {
            store: self.store,
            attributes: &[USER_ATTRIBUTE],
        };
        let operations = TableOps {
            database: Some(WriterPinnedClient::Writer(&client)),
            ports: TablePorts {
                clock: &self.clock,
                jitter: self.jitter.as_ref(),
                pause: &self.pause,
                sink: &NoSink,
                invalidator: &NoInvalidator,
            },
            settings: TableSettings::default(),
        };
        Ok(operations
            .users_matching(UserFilter::UserEmail(email))
            .await?)
    }

    async fn write_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<LiteLLMTeamMembership, MemberRowWriteError> {
        let client = self.store.session().await?;
        let found = client
            .query_opt(MEMBERSHIP_SQL, &[&user_id, &team_id, &budget_id])
            .await
            .map_err(backend::<Infallible>)?;
        let Some(row) = found else {
            return Err(MemberRowWriteError::MissingRow {
                field: "membership",
            });
        };
        let text: String = row.try_get(0).map_err(backend::<Infallible>)?;
        serde_json::from_str(&text).map_err(MemberRowWriteError::Membership)
    }
}

#[async_trait]
impl MemberTableWrites for PostgresMemberTables<'_> {
    fn session<'session>(&'session self) -> Option<&'session DbSession<'session>> {
        None
    }

    async fn upsert_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        self.insert_user(create).await.map(Some)
    }

    // insert_data is itself an upsert, so the email branch's create keeps the same conflict behavior.
    async fn create_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        self.insert_user(create).await.map(Some)
    }

    async fn find_users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberRowWriteError> {
        self.email_users(email).await
    }

    async fn append_team_if_absent(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), MemberRowWriteError> {
        let client = self.store.session().await?;
        client
            .execute(APPEND_SQL, &[&user_id, &team_id])
            .await
            .map_err(backend::<Infallible>)?;
        Ok(())
    }

    async fn upsert_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<LiteLLMTeamMembership, MemberRowWriteError> {
        self.write_membership(user_id, team_id, budget_id).await
    }
}

// a generator that cannot be seeded leaves the insert_data retry pauses unjittered
struct NoJitter;

impl JitterSource for NoJitter {
    #[cfg_attr(test, mutants::skip)]
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        0
    }
}

// delete_data's failure handler never runs on this read-only lookup path
struct NoSink;

impl FailureSink<Infallible> for NoSink {
    #[cfg_attr(test, mutants::skip)]
    fn record(&self, _event: TableFailureEvent<'_, Infallible>) -> FailureFuture<'_> {
        Box::pin(async {})
    }
}

// find_many invalidates no config parameter, so the port stays empty
struct NoInvalidator;

impl ConfigParamInvalidator for NoInvalidator {
    #[cfg_attr(test, mutants::skip)]
    fn invalidate_param<'call>(&'call self, _param_name: &'call str) -> InvalidateFuture<'call> {
        Box::pin(async {})
    }
}

// insert_data reports every failed attempt through the proxy's failure handler; this path keeps the error itself
struct SilentWriteSink;

impl WriteFailureSink for SilentWriteSink {
    #[cfg_attr(test, mutants::skip)]
    fn record(&self, _event: WriteFailureEvent<'_>) -> WriteFailureFuture<'_> {
        Box::pin(async {})
    }
}
