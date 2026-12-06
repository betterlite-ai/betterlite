use std::future::Future;

use deadpool_postgres::GenericClient;

use crate::access_group_read::protocols::postgres::PgAccessGroupTables;
use crate::access_group_read::protocols::records::AccessGroupRecord;

use super::error::AccessGroupWriteError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MembershipDirection {
    Add,
    Remove,
}

// B2340's five transaction-scoped effects, run on the caller's transaction through its table view
pub trait TransactionEffects: Send + Sync {
    fn add_teams<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        ids: &[String],
        access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send
    where
        C: GenericClient + Sync;

    fn remove_teams<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        ids: &[String],
        access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send
    where
        C: GenericClient + Sync;

    fn add_keys<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        ids: &[String],
        access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send
    where
        C: GenericClient + Sync;

    fn remove_keys<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        ids: &[String],
        access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send
    where
        C: GenericClient + Sync;

    fn detach_agents<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Vec<String>, AccessGroupWriteError>> + Send
    where
        C: GenericClient + Sync;
}

// The effects that run after the transaction committed: the group cache, B819's invalidation,
// B2340's registry detachment and the four team/key cache patches, in the handlers' order
pub trait PostCommitEffects: Send + Sync {
    fn cache_group(
        &self,
        record: &AccessGroupRecord,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn invalidate_group(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn detach_registry(
        &self,
        agent_ids: &[String],
        access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn patch_team_caches(
        &self,
        ids: &[String],
        access_group_id: &str,
        direction: MembershipDirection,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn patch_key_caches(
        &self,
        ids: &[String],
        access_group_id: &str,
        direction: MembershipDirection,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;
}
