use std::sync::Arc;

use betterlite_server_base::team_access::access::TeamAccess;

use super::table::MemoryTable;
use crate::memory_records::access::TeamRows;

// LiteLLM's prisma_client for the memory routes, with the team reads the write check makes
pub struct MemoryDatabase {
    pub rows: Arc<dyn MemoryTable>,
    pub teams: Arc<dyn TeamRows>,
    pub access: TeamAccess,
}

// no database means every route answers db_not_connected_error once its input validated
pub struct MemoryRouteState {
    pub database: Option<MemoryDatabase>,
}
