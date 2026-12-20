use std::future::{Future, ready};

use deadpool_postgres::GenericClient;

use crate::access_group_read::protocols::postgres::PgAccessGroupTables;
use crate::access_group_read::protocols::records::AccessGroupRecord;

use super::error::AccessGroupWriteError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MembershipDirection {
    Add,
    Remove,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberTarget {
    Team,
    Key,
}

// The four values one membership write needs, bundled so the effects take a single argument
#[derive(Clone, Copy, Debug)]
pub struct MembershipEdit<'edit> {
    pub target: MemberTarget,
    pub direction: MembershipDirection,
    pub ids: &'edit [String],
    pub access_group_id: &'edit str,
}

// B2340's transaction-scoped effects, run on the caller's transaction through its table view
pub trait TransactionEffects: Send + Sync {
    fn change_membership<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        edit: MembershipEdit<'_>,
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

// The effects after commit, in the handlers' order; an empty cache or registry leaves them as no-ops
pub trait PostCommitEffects: Send + Sync {
    fn cache_group(
        &self,
        _record: &AccessGroupRecord,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        ready(Ok(()))
    }

    fn invalidate_group(
        &self,
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        ready(Ok(()))
    }

    fn detach_registry(
        &self,
        _agent_ids: &[String],
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        ready(Ok(()))
    }

    fn patch_caches(
        &self,
        _target: MemberTarget,
        _ids: &[String],
        _access_group_id: &str,
        _direction: MembershipDirection,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        ready(Ok(()))
    }
}
