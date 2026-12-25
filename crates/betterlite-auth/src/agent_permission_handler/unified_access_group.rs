use std::collections::BTreeSet;

use tracing::debug;

use super::error::GrantError;
use crate::agent_access_groups::reads::AccessGroupReads;

mod tests;

// _get_unified_access_group_agents: _get_agent_ids_from_access_groups awaits get_access_object for every group the key or team names
pub(crate) async fn agent_ids<Unified>(
    lookup: Option<&Unified>,
    access_group_ids: &[String],
    check_db_only: bool,
) -> Result<BTreeSet<String>, GrantError>
where
    Unified: AccessGroupReads,
{
    let mut ids = BTreeSet::new();
    let Some(store) = lookup else {
        return Ok(ids);
    };
    for access_group_id in access_group_ids {
        let group = match store.access_group(access_group_id, check_db_only).await {
            Ok(group) => group,
            // a check_db_only read raises, any other failure only skips the group
            Err(error) if check_db_only => return Err(GrantError::from(error)),
            Err(error) => {
                debug!(
                    "Could not fetch access group {access_group_id} for resource field access_agent_ids: {error}"
                );
                continue;
            }
        };
        ids.extend(group.access_agent_ids);
    }
    Ok(ids)
}
