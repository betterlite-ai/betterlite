use betterlite_server_management::access_group_read::protocols::postgres::PgAccessGroupTables;
use betterlite_server_management::access_group_write::effects::{
    MemberTarget, MembershipDirection, PostCommitEffects, TransactionEffects,
};
use betterlite_server_management::access_group_write::error::AccessGroupWriteError;
use deadpool_postgres::GenericClient;

use crate::access_group_member_effects::agents::detach_group_from_agents;
use crate::access_group_member_effects::assignment::{
    MembershipChange, MembershipTarget, change_membership as apply_membership,
};
use crate::access_group_member_effects::error::MemberEffectsError;

// The transaction effects delegate to B2340; the post-commit ones stay no-ops until the proxy has a shared cache and registry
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
    async fn change_membership<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        target: MemberTarget,
        direction: MembershipDirection,
        ids: &[String],
        access_group_id: &str,
    ) -> Result<(), AccessGroupWriteError>
    where
        C: GenericClient + Sync,
    {
        let target = match target {
            MemberTarget::Team => MembershipTarget::Team,
            MemberTarget::Key => MembershipTarget::Key,
        };
        let change = match direction {
            MembershipDirection::Add => MembershipChange::Add,
            MembershipDirection::Remove => MembershipChange::Remove,
        };
        apply_membership(tx, target, ids, access_group_id, change)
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

impl PostCommitEffects for GatewayEffects {}
