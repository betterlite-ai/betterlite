use std::sync::Arc;

use async_trait::async_trait;

use super::super::ports::DbObjectReloads;
use crate::db_object_sync::DbObjectSync;

pub struct ObjectReloads {
    sync: Arc<DbObjectSync>,
}

impl ObjectReloads {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10299 builds this port through its fixed constructor
    pub const fn new(sync: Arc<DbObjectSync>) -> Self {
        Self { sync }
    }
}

#[async_trait]
impl DbObjectReloads for ObjectReloads {
    async fn init_mcp_servers(&self) {
        self.sync.init_mcp_servers_from_db().await;
    }

    async fn reload_search_tools(&self) {
        self.sync.reload_search_tools_from_db().await;
    }

    #[cfg_attr(test, mutants::skip)]
    async fn reload_mcp_servers(&self) {
        self.sync.reload_mcp_servers_from_db().await;
    }
}
