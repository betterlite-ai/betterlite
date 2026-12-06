use std::future::{Future, ready};

use betterlite_server_management::access_group_read::protocols::postgres::PgAccessGroupTables;
use betterlite_server_management::access_group_read::protocols::records::AccessGroupRecord;
use betterlite_server_management::access_group_write::effects::{
    MembershipDirection, PostCommitEffects, TransactionEffects,
};
use betterlite_server_management::access_group_write::error::AccessGroupWriteError;
use deadpool_postgres::GenericClient;

use crate::access_group_member_effects::agents::detach_group_from_agents;
use crate::access_group_member_effects::assignment::{
    MembershipChange, MembershipTarget, change_membership,
};
use crate::access_group_member_effects::error::MemberEffectsError;

// The transaction effects delegate to B2340; the post-commit ones have no cache or registry to reach yet
pub(crate) struct GatewayEffects;

#[cfg_attr(test, mutants::skip)]
fn member_error(error: MemberEffectsError) -> AccessGroupWriteError {
    match error {
        MemberEffectsError::Database(store) => AccessGroupWriteError::Store(store),
        MemberEffectsError::TeamPayload(source) => {
            AccessGroupWriteError::internal(source.to_string())
        }
        MemberEffectsError::KeyAuth(source) => AccessGroupWriteError::internal(source.to_string()),
        MemberEffectsError::KeyJson(source) => AccessGroupWriteError::internal(source.to_string()),
        MemberEffectsError::CacheWrite(source) => {
            AccessGroupWriteError::internal(source.to_string())
        }
    }
}

impl TransactionEffects for GatewayEffects {
    #[cfg_attr(test, mutants::skip)]
    async fn add_teams<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        ids: &[String],
        access_group_id: &str,
    ) -> Result<(), AccessGroupWriteError>
    where
        C: GenericClient + Sync,
    {
        change_membership(
            tx,
            MembershipTarget::Team,
            ids,
            access_group_id,
            MembershipChange::Add,
        )
        .await
        .map_err(member_error)
    }

    #[cfg_attr(test, mutants::skip)]
    async fn remove_teams<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        ids: &[String],
        access_group_id: &str,
    ) -> Result<(), AccessGroupWriteError>
    where
        C: GenericClient + Sync,
    {
        change_membership(
            tx,
            MembershipTarget::Team,
            ids,
            access_group_id,
            MembershipChange::Remove,
        )
        .await
        .map_err(member_error)
    }

    #[cfg_attr(test, mutants::skip)]
    async fn add_keys<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        ids: &[String],
        access_group_id: &str,
    ) -> Result<(), AccessGroupWriteError>
    where
        C: GenericClient + Sync,
    {
        change_membership(
            tx,
            MembershipTarget::Key,
            ids,
            access_group_id,
            MembershipChange::Add,
        )
        .await
        .map_err(member_error)
    }

    #[cfg_attr(test, mutants::skip)]
    async fn remove_keys<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        ids: &[String],
        access_group_id: &str,
    ) -> Result<(), AccessGroupWriteError>
    where
        C: GenericClient + Sync,
    {
        change_membership(
            tx,
            MembershipTarget::Key,
            ids,
            access_group_id,
            MembershipChange::Remove,
        )
        .await
        .map_err(member_error)
    }

    #[cfg_attr(test, mutants::skip)]
    async fn detach_agents<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        access_group_id: &str,
    ) -> Result<Vec<String>, AccessGroupWriteError>
    where
        C: GenericClient + Sync,
    {
        detach_group_from_agents(tx, access_group_id)
            .await
            .map_err(member_error)
    }
}

impl PostCommitEffects for GatewayEffects {
    fn cache_group(
        &self,
        _record: &AccessGroupRecord,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        // the proxy has no shared auth cache yet, so the record cache write has nothing to reach
        ready(Ok(()))
    }

    fn invalidate_group(
        &self,
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        // B819's invalidation needs the same cache, and docs/deviations/B822.yaml records the gap
        ready(Ok(()))
    }

    fn detach_registry(
        &self,
        _agent_ids: &[String],
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        // the proxy has no shared agent registry yet, so B2340's registry detach has nothing to reach
        ready(Ok(()))
    }

    fn patch_team_caches(
        &self,
        _ids: &[String],
        _access_group_id: &str,
        _direction: MembershipDirection,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        // B2340's team cache patch needs the shared auth cache the proxy does not have yet
        ready(Ok(()))
    }

    fn patch_key_caches(
        &self,
        _ids: &[String],
        _access_group_id: &str,
        _direction: MembershipDirection,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        // B2340's key cache patch needs the shared auth cache the proxy does not have yet
        ready(Ok(()))
    }
}
